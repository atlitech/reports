//! Logs in the .NET console's format, at the levels `Logging:LogLevel` sets.
//!
//! An event's target is its .NET category, `event_id` its ID, and `exception` what .NET prints on
//! the lines below the message.

use std::{
    fmt::{self, Write as _},
    io::Write as _,
};

use reports_core::config::Config;
use tracing::{
    Event, Level, Metadata, Subscriber,
    field::{Field, Visit},
    level_filters::LevelFilter,
};
use tracing_appender::non_blocking::NonBlocking;
use tracing_subscriber::{Layer, layer::Context};

use crate::settings::StartupError;

/// Events with this exact target belong to a span: they go to the trace, not the logs.
pub(crate) const SPAN_EVENTS: &str = reports_engine::TELEMETRY_NAME;

/// The least severe level each category logs at.
#[derive(Debug, Clone)]
pub(crate) struct Levels(Vec<(String, LevelFilter)>);

impl Levels {
    /// Reads `Logging:<provider>:LogLevel` and `Logging:LogLevel`. As in .NET, any rule of the
    /// provider's own that matches wins over the shared ones, then the longest prefix does.
    pub(crate) fn from_config(config: &Config, provider: &str) -> Result<Self, StartupError> {
        let mut rules = Vec::new();
        for section in [
            format!("Logging:{provider}:LogLevel"),
            "Logging:LogLevel".into(),
        ] {
            let mut section_rules = Vec::new();
            for category in config.children(&section) {
                let key = format!("{section}:{category}");
                let Some(value) = config.get(&key).filter(|value| !value.is_empty()) else {
                    continue;
                };
                let level = parse_level(value).ok_or_else(|| {
                    StartupError::invalid(format!(
                        "Configuration value '{value}' for '{key}' is not supported. Use Trace, Debug, Information, Warning, Error, Critical, or None."
                    ))
                })?;
                let prefix = if category.eq_ignore_ascii_case("Default") {
                    String::new()
                } else {
                    category
                };
                section_rules.push((prefix, level));
            }
            section_rules.sort_by_key(|(prefix, _)| std::cmp::Reverse(prefix.len()));
            rules.extend(section_rules);
        }
        rules.push((String::new(), LevelFilter::INFO));
        Ok(Self(rules))
    }

    pub(crate) fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.is_event()
            && metadata.target() != SPAN_EVENTS
            && *metadata.level() <= self.level(metadata.target())
    }

    fn level(&self, category: &str) -> LevelFilter {
        let (prefix, level) = self
            .0
            .iter()
            .find(|(prefix, _)| {
                category
                    .get(..prefix.len())
                    .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
            })
            .map_or(("", LevelFilter::INFO), |(prefix, level)| {
                (prefix.as_str(), *level)
            });
        // Rust libraries log under their crate's name, and have more to say at `Information` than
        // the .NET ones. They get to say it only where a rule names them.
        let library = category.starts_with(|first: char| first.is_ascii_lowercase());
        if library && prefix.is_empty() {
            level.min(LevelFilter::WARN)
        } else {
            level
        }
    }
}

fn parse_level(value: &str) -> Option<LevelFilter> {
    Some(match value.to_ascii_lowercase().as_str() {
        "trace" => LevelFilter::TRACE,
        "debug" => LevelFilter::DEBUG,
        "information" => LevelFilter::INFO,
        "warning" => LevelFilter::WARN,
        // `tracing` has nothing above an error.
        "error" | "critical" => LevelFilter::ERROR,
        "none" => LevelFilter::OFF,
        _ => return None,
    })
}

/// Writes events as .NET's simple console formatter does. The writer has a thread of its own, so
/// a slow reader of the output does not hold up requests until its queue is full.
pub(crate) struct ConsoleLayer(NonBlocking);

impl ConsoleLayer {
    pub(crate) const fn new(writer: NonBlocking) -> Self {
        Self(writer)
    }
}

impl<S: Subscriber> Layer<S> for ConsoleLayer {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let line = format(event);
        // There is nowhere to report a console that does not take logs.
        let _ = self.0.clone().write_all(line.as_bytes());
    }
}

fn format(event: &Event<'_>) -> String {
    let mut fields = Fields::default();
    event.record(&mut fields);
    let level = match *event.metadata().level() {
        Level::ERROR => "fail",
        Level::WARN => "warn",
        Level::INFO => "info",
        Level::DEBUG => "dbug",
        Level::TRACE => "trce",
    };
    let mut line = format!(
        "{level}: {}[{}]\n",
        event.metadata().target(),
        fields.event_id
    );
    for text in [&fields.message, &fields.exception] {
        for part in text.lines() {
            line.push_str("      ");
            line.push_str(part);
            line.push('\n');
        }
    }
    line
}

#[derive(Default)]
struct Fields {
    event_id: u64,
    message: String,
    exception: String,
}

impl Visit for Fields {
    fn record_u64(&mut self, field: &Field, value: u64) {
        if field.name() == "event_id" {
            self.event_id = value;
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        if let Ok(value) = u64::try_from(value) {
            self.record_u64(field, value);
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let text = match field.name() {
            "message" => &mut self.message,
            "exception" => &mut self.exception,
            _ => return,
        };
        // Writing to a String cannot fail.
        let _ = write!(text, "{value:?}");
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::{Arc, Mutex};

    use tracing_subscriber::layer::SubscriberExt as _;

    use super::*;

    pub(crate) struct Capture(pub(crate) Arc<Mutex<String>>);

    impl<S: Subscriber> Layer<S> for Capture {
        fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
            self.0.lock().unwrap().push_str(&format(event));
        }
    }

    #[test]
    fn events_look_like_dotnet_console_logs() {
        let text = Arc::new(Mutex::new(String::new()));
        let subscriber = tracing_subscriber::registry().with(Capture(Arc::clone(&text)));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: "Atli.Reports.Server", event_id = 20, other = 1, "Caller {}.", "x");
            tracing::error!(target: "A.B", event_id = 301, exception = %"Bad:\nworse", "Failed");
        });
        assert_eq!(
            *text.lock().unwrap(),
            "info: Atli.Reports.Server[20]\n      Caller x.\nfail: A.B[301]\n      Failed\n      Bad:\n      worse\n"
        );
    }

    #[test]
    fn the_longest_category_of_the_providers_own_rules_wins() {
        let mut config = Config::default();
        config.set("Logging:LogLevel:Default", "Warning");
        config.set("Logging:LogLevel:Atli.Reports", "Debug");
        config.set("Logging:LogLevel:Atli.Reports.Engine", "None");
        let console = Levels::from_config(&config, "Console").unwrap();
        assert_eq!(console.level("Other"), LevelFilter::WARN);
        assert_eq!(console.level("ATLI.reports.Server"), LevelFilter::DEBUG);
        assert_eq!(console.level("Atli.Reports.Engine.X"), LevelFilter::OFF);
        config.set("Logging:LogLevel:Default", "Debug");
        config.set("Logging:LogLevel:hyper", "Trace");
        let console = Levels::from_config(&config, "Console").unwrap();
        assert_eq!(console.level("Other"), LevelFilter::DEBUG);
        assert_eq!(console.level("azure_core::http"), LevelFilter::WARN);
        assert_eq!(console.level("hyper::proto"), LevelFilter::TRACE);
        config.set("Logging:Console:LogLevel:Default", "Error");
        let console = Levels::from_config(&config, "Console").unwrap();
        assert_eq!(console.level("Atli.Reports.Server"), LevelFilter::ERROR);
        config.set("Logging:LogLevel:Default", "Loud");
        assert!(Levels::from_config(&config, "Console").is_err());
    }
}
