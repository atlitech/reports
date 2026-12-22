use std::{env, ffi::OsString};

use crate::BrowserOptions;

/// What the browser inherits. Deliberately without `HOME`, proxies, cloud identities, dynamic-loader
/// settings, and the application's configuration, which a compromised browser could read.
const INHERITED: [&str; 17] = [
    "PATH",
    "TEMP",
    "TMP",
    "TMPDIR",
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    "LC_NUMERIC",
    "LC_TIME",
    "TZ",
    "FONTCONFIG_PATH",
    "FONTCONFIG_FILE",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XDG_RUNTIME_DIR",
];

/// The browser's whole environment.
pub(super) fn variables(options: &BrowserOptions) -> Vec<(OsString, OsString)> {
    INHERITED
        .into_iter()
        .filter_map(|name| Some((name.into(), env::var_os(name)?)))
        .chain(
            options
                .environment_variables
                .iter()
                .map(|(name, value)| (name.into(), value.into())),
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_allowlist_and_configured_variables_reach_the_browser() {
        let mut options = BrowserOptions::default();
        options
            .environment_variables
            .insert("ATLI_TEST_FONT_DIRECTORY".into(), "/fonts".into());
        let variables = variables(&options);

        // Cargo sets this one for every test, so it stands in for the application's secrets.
        assert!(env::var_os("CARGO_MANIFEST_DIR").is_some());
        assert!(variables.iter().all(|(name, _)| {
            name == "ATLI_TEST_FONT_DIRECTORY"
                || INHERITED.iter().any(|inherited| name == inherited)
        }));
        assert!(variables.contains(&("PATH".into(), env::var_os("PATH").unwrap())));
        assert!(variables.contains(&("ATLI_TEST_FONT_DIRECTORY".into(), "/fonts".into())));
    }
}
