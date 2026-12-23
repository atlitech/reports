//! Layered configuration with .NET's rules: case-insensitive `Section:Key` paths from a JSON file,
//! environment variables (`Section__Key`), and `--Section:Key=value` arguments, last one wins.

use std::{
    any::type_name,
    collections::{BTreeMap, BTreeSet},
    str::FromStr,
    sync::{Arc, Mutex, PoisonError},
};

use serde_json::Value;

use crate::TimeSpan;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("the settings file is not a JSON object: {0}")]
    File(String),
    #[error("Failed to convert configuration value '{value}' at '{key}'.")]
    Value { key: String, value: String },
    #[error("Failed to convert configuration value '{value}' at '{key}'. Expected {expected}.")]
    Unreadable {
        key: String,
        value: String,
        expected: &'static str,
    },
    /// Validation failures, one line each.
    #[error("{}", .0.join("; "))]
    Invalid(Vec<String>),
}

#[derive(Debug, Clone, Default)]
pub struct Config {
    /// Lower-case path to the path as written and its value.
    values: BTreeMap<String, (String, String)>,
    /// The lower-case paths that somebody asked for.
    read: Arc<Mutex<BTreeSet<String>>>,
}

impl Config {
    /// Adds a JSON settings file's contents.
    pub fn add_json(&mut self, text: &str) -> Result<(), ConfigError> {
        let value: Value =
            serde_json::from_str(text).map_err(|error| ConfigError::File(error.to_string()))?;
        if !value.is_object() {
            return Err(ConfigError::File("not an object".into()));
        }
        self.add_value("", &value);
        Ok(())
    }

    fn add_value(&mut self, path: &str, value: &Value) {
        let child = |name: &str| {
            if path.is_empty() {
                name.to_owned()
            } else {
                format!("{path}:{name}")
            }
        };
        match value {
            Value::Object(members) => {
                for (name, value) in members {
                    self.add_value(&child(name), value);
                }
            }
            Value::Array(items) => {
                for (index, value) in items.iter().enumerate() {
                    self.add_value(&child(&index.to_string()), value);
                }
            }
            Value::Null => {}
            Value::String(text) => self.set(path, text),
            Value::Bool(_) | Value::Number(_) => self.set(path, &value.to_string()),
        }
    }

    pub fn add_environment(&mut self, variables: impl IntoIterator<Item = (String, String)>) {
        for (name, value) in variables {
            self.set(&name.replace("__", ":"), &value);
        }
    }

    /// Adds `--key=value`, `--key value`, and `key=value` arguments.
    pub fn add_arguments(&mut self, arguments: impl IntoIterator<Item = String>) {
        let mut arguments = arguments.into_iter();
        while let Some(argument) = arguments.next() {
            let switch = argument
                .strip_prefix("--")
                .or_else(|| argument.strip_prefix('/'));
            let name = switch.unwrap_or(&argument);
            if let Some((key, value)) = name.split_once('=') {
                self.set(key, value);
            } else if switch.is_some()
                && let Some(value) = arguments.next()
            {
                self.set(name, &value);
            }
        }
    }

    pub fn set(&mut self, key: &str, value: &str) {
        self.values
            .insert(key.to_lowercase(), (key.to_owned(), value.to_owned()));
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        let key = key.to_lowercase();
        let value = self.values.get(&key).map(|(_, value)| value.as_str())?;
        let mut read = self.read.lock().unwrap_or_else(PoisonError::into_inner);
        read.insert(key);
        Some(value)
    }

    /// The paths under `section`, as written, that have a value nobody asked for: misspelled, or without
    /// effect together with the other settings.
    pub fn unread(&self, section: &str) -> Vec<&str> {
        let prefix = format!("{}:", section.to_lowercase());
        let read = self.read.lock().unwrap_or_else(PoisonError::into_inner);
        self.values
            .iter()
            .filter(|(path, _)| path.starts_with(&prefix) && !read.contains(*path))
            .map(|(_, (written, _))| written.as_str())
            .collect()
    }

    /// Whether the key or anything under it has a value.
    pub fn exists(&self, key: &str) -> bool {
        self.get(key).is_some() || !self.children(key).is_empty()
    }

    /// The names directly under `key` as written, numbers first in numeric order.
    pub fn children(&self, key: &str) -> Vec<String> {
        let prefix = format!("{}:", key.to_lowercase());
        let mut names: Vec<String> = Vec::new();
        for (path, (written, _)) in self.values.range(prefix.clone()..) {
            if !path.starts_with(&prefix) {
                break;
            }
            // Lower-casing can change a non-ASCII key's length, so split by separator count.
            let depth = prefix.matches(':').count();
            if let Some(name) = written.split(':').nth(depth)
                && !names.iter().any(|known| known.eq_ignore_ascii_case(name))
            {
                names.push(name.to_owned());
            }
        }
        names.sort_by_key(|name| (name.parse::<u64>().unwrap_or(u64::MAX), name.to_lowercase()));
        names
    }

    /// A list setting: the values of `key:0`, `key:1`, and so on.
    pub fn list(&self, key: &str) -> Vec<String> {
        self.children(key)
            .iter()
            .filter_map(|name| self.get(&format!("{key}:{name}")))
            .map(str::to_owned)
            .collect()
    }

    /// The parsed value, or `None` when the key is absent or empty.
    pub fn parse<T: FromStr>(&self, key: &str) -> Result<Option<T>, ConfigError> {
        match self.get(key) {
            None | Some("") => Ok(None),
            Some(value) => value
                .trim()
                .parse()
                .map(Some)
                .map_err(|_| ConfigError::Unreadable {
                    key: key.to_owned(),
                    value: value.to_owned(),
                    expected: expected(type_name::<T>()),
                }),
        }
    }

    pub fn parse_or<T: FromStr>(&self, key: &str, default: T) -> Result<T, ConfigError> {
        Ok(self.parse(key)?.unwrap_or(default))
    }

    /// The time at `key`, which must be one that is `allowed`; `rule` is the sentence that says so.
    pub fn time(
        &self,
        key: &str,
        default: TimeSpan,
        allowed: impl FnOnce(TimeSpan) -> bool,
        rule: &str,
    ) -> Result<TimeSpan, ConfigError> {
        let time = self.parse_or(key, default)?;
        if allowed(time) {
            return Ok(time);
        }
        let value = self.get(key).unwrap_or_default();
        let unit = if value.contains(':') {
            ""
        } else {
            ", which is a number of days. Write hours:minutes:seconds, such as 00:00:30"
        };
        Err(self.refuse(key, rule, unit))
    }

    /// The number at `key`, likewise.
    pub fn number<T: FromStr + Copy>(
        &self,
        key: &str,
        default: T,
        allowed: impl FnOnce(T) -> bool,
        rule: &str,
    ) -> Result<T, ConfigError> {
        let number = self.parse_or(key, default)?;
        if allowed(number) {
            Ok(number)
        } else {
            Err(self.refuse(key, rule, ""))
        }
    }

    /// The error for a value that can be read but not used: the rule it breaks, its key, and the value.
    fn refuse(&self, key: &str, rule: &str, note: &str) -> ConfigError {
        let subject = if rule.contains(key) { "It" } else { key };
        let value = self.get(key).unwrap_or_default();
        ConfigError::Invalid(vec![format!("{rule} {subject} is '{value}'{note}.")])
    }

    /// A Boolean in any letter case.
    pub fn flag(&self, key: &str, default: bool) -> Result<bool, ConfigError> {
        match self.get(key).map(str::trim) {
            None | Some("") => Ok(default),
            Some(value) if value.eq_ignore_ascii_case("true") => Ok(true),
            Some(value) if value.eq_ignore_ascii_case("false") => Ok(false),
            Some(value) => Err(ConfigError::Unreadable {
                key: key.to_owned(),
                value: value.to_owned(),
                expected: "true or false",
            }),
        }
    }
}

/// What a setting of the Rust type with this name looks like.
fn expected(name: &str) -> &'static str {
    if name == type_name::<TimeSpan>() {
        "hours:minutes:seconds, such as 00:00:30"
    } else if name.starts_with('f') {
        "a number without a unit"
    } else if name.starts_with('u') {
        "a whole number without a sign or unit, and not too large"
    } else {
        "a whole number without a unit, and not too large"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn later_sources_win_whatever_the_case() {
        let mut config = Config::default();
        config
            .add_json(
                r#"{"ReportsEngine":{"ConversionTimeout":"00:01:00","Browser":{"Headless":true}}}"#,
            )
            .unwrap();
        config.add_environment([("reportsengine__conversiontimeout".into(), "00:00:45".into())]);
        config.add_arguments(["--ReportsEngine:Browser:Headless=False".into()]);
        assert_eq!(
            config
                .parse_or("ReportsEngine:ConversionTimeout", TimeSpan::ZERO)
                .unwrap(),
            TimeSpan::from_secs(45)
        );
        assert!(!config.flag("ReportsEngine:Browser:Headless", true).unwrap());
    }

    #[test]
    fn values_that_nobody_asks_for_are_known() {
        let mut config = Config::default();
        config.set("App:Size", "1");
        config.set("App:Siez", "2");
        config.set("Other:Size", "3");
        assert_eq!(config.clone().get("app:size"), Some("1"));
        assert_eq!(config.get("App:Colour"), None);
        assert_eq!(config.unread("App"), ["App:Siez"]);
    }

    #[test]
    fn lists_and_children_keep_numeric_order() {
        let mut config = Config::default();
        for index in [10, 2, 0] {
            config.set(&format!("A:Keys:{index}:Id"), &index.to_string());
            config.set(&format!("A:List:{index}"), &index.to_string());
        }
        assert_eq!(config.children("a:keys"), ["0", "2", "10"]);
        assert_eq!(config.list("A:List"), ["0", "2", "10"]);
        assert!(config.exists("A:Keys") && !config.exists("A:Key"));
    }

    #[test]
    fn a_bad_value_names_its_key() {
        let mut config = Config::default();
        config.set("A:B", "nope");
        let start = "Failed to convert configuration value 'nope' at 'A:B'. Expected ";
        for (error, expected) in [
            (
                config.parse::<u32>("A:B").map(drop),
                "a whole number without a sign or unit, and not too large.",
            ),
            (
                config.parse::<i64>("A:B").map(drop),
                "a whole number without a unit, and not too large.",
            ),
            (
                config.parse::<f64>("A:B").map(drop),
                "a number without a unit.",
            ),
            (
                config.parse::<TimeSpan>("A:B").map(drop),
                "hours:minutes:seconds, such as 00:00:30.",
            ),
            (config.flag("A:B", true).map(drop), "true or false."),
        ] {
            assert_eq!(error.unwrap_err().to_string(), format!("{start}{expected}"));
        }
    }

    #[test]
    fn a_value_that_is_not_allowed_is_named_with_the_rule() {
        let mut config = Config::default();
        config.set("A:Wait", "30");
        config.set("A:Count", "0");
        let wait = |rule| {
            let short = |time| time < TimeSpan::from_secs(60);
            config
                .time("A:Wait", TimeSpan::ZERO, short, rule)
                .unwrap_err()
                .to_string()
        };
        let days =
            "is '30', which is a number of days. Write hours:minutes:seconds, such as 00:00:30.";
        assert_eq!(
            wait("A:Wait is short."),
            format!("A:Wait is short. It {days}")
        );
        assert_eq!(
            wait("Waits are short."),
            format!("Waits are short. A:Wait {days}")
        );
        let count = config.number("A:Count", 1, |count| count > 0, "A:Count must be positive.");
        assert_eq!(
            count.unwrap_err().to_string(),
            "A:Count must be positive. It is '0'."
        );
        assert_eq!(config.number("A:Other", 1, |count| count > 0, ""), Ok(1));
    }
}
