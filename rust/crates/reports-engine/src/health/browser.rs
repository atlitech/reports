use std::sync::{Arc, LazyLock};

use regex_lite::Regex;
use reports_core::{BoxFuture, HealthCheck, HealthReport};

use crate::{
    EngineOptions,
    browser::{BrowserManager, FailureKind, find},
    error::SANDBOX_REMEDY,
};

/// The longest failure reason the check reports, in UTF-16 units like .NET's.
const MAX_REASON_LENGTH: usize = 500;
const ELISION: &str = " ... ";

/// Reports whether the engine has a browser that works: unhealthy while it shuts down, and from the moment
/// a launch or a page failed until a page opens. Otherwise healthy while a browser runs or its executable
/// exists.
pub(crate) struct BrowserHealthCheck {
    browsers: Arc<BrowserManager>,
    options: Arc<EngineOptions>,
}

impl BrowserHealthCheck {
    pub(crate) const fn new(browsers: Arc<BrowserManager>, options: Arc<EngineOptions>) -> Self {
        Self { browsers, options }
    }

    fn report(&self) -> HealthReport {
        let status = self.browsers.status();
        if status.shutting_down {
            return HealthReport::unhealthy("The reports engine is shutting down.");
        }
        if let Some(failure) = status.failure {
            let retrying = if status.retrying {
                "; retrying in the background"
            } else {
                ""
            };
            // The remedy is the engine's own text, so it is neither masked nor shortened.
            let remedy = if failure.kind == FailureKind::Sandbox {
                format!("{SANDBOX_REMEDY} ")
            } else {
                String::new()
            };
            let (what, attempts) = match failure.kind {
                FailureKind::Launch | FailureKind::Sandbox => ("failed to start", "launch(es)"),
                FailureKind::Page => ("does not open a page", "attempt(s)"),
            };
            return HealthReport::unhealthy(format!(
                "The browser {what} ({} failed {attempts} in a row){retrying}. {remedy}{}",
                status.failed_attempts,
                sanitize_reason(&failure.reason)
            ));
        }
        if let Some((generation, process_id)) = status.running {
            return HealthReport::healthy(format!(
                "Browser {generation} is running (process {process_id})."
            ));
        }

        let browser = &self.options.browser;
        match browser
            .executable_path
            .clone()
            .or_else(|| find(browser.kind))
        {
            Some(path) if path.is_file() => HealthReport::healthy(format!(
                "Not running; the next conversion starts {}.",
                path.display()
            )),
            Some(path) => HealthReport::unhealthy(format!(
                "The browser executable '{}' does not exist.",
                path.display()
            )),
            None => HealthReport::unhealthy(format!(
                "No {} executable was found. Install it or set ReportsEngine:Browser:ExecutablePath.",
                browser.kind.as_str()
            )),
        }
    }
}

impl HealthCheck for BrowserHealthCheck {
    fn name(&self) -> &'static str {
        "browser"
    }

    fn check(&self) -> BoxFuture<'_, HealthReport> {
        Box::pin(async { self.report() })
    }
}

/// Reduces a launch failure, which quotes the browser's output, to one bounded line with URL
/// credentials, `DevTools` target IDs, and secret-looking parameters masked. A long reason keeps its
/// start (what failed) and its end (the browser's last words).
fn sanitize_reason(reason: &str) -> String {
    static MASKS: LazyLock<[(Regex, &str); 3]> = LazyLock::new(|| {
        [
            // user:password@ in scheme://user:password@host
            (r"(://)[^\s/?#@]+@", "${1}***@"),
            // The ID in /devtools/browser/<id>, which addresses a target.
            (r#"(/devtools/[A-Za-z]+/)[^\s/?#'"|]+"#, "${1}***"),
            (
                r#"(?i)\b(password|passwd|pwd|secret|token|api[-_]?key|access[-_]?key|client[-_]?secret|signature|sig)=[^\s&;,'"|]+"#,
                "${1}=***",
            ),
        ]
        .map(|(pattern, mask)| {
            let pattern = Regex::new(pattern).expect("the pattern is a valid constant");
            (pattern, mask)
        })
    });

    let masked = MASKS
        .iter()
        .fold(reason.to_owned(), |text, (pattern, mask)| {
            pattern.replace_all(&text, *mask).into_owned()
        });
    let line = masked
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");

    let units: Vec<u16> = line.encode_utf16().collect();
    if units.len() <= MAX_REASON_LENGTH {
        return line;
    }
    // Never split a surrogate pair.
    let keep = (MAX_REASON_LENGTH - ELISION.len()) / 2;
    let head = keep - usize::from((0xD800..0xDC00).contains(&units[keep - 1]));
    let tail = units.len() - keep;
    let tail = tail + usize::from((0xDC00..0xE000).contains(&units[tail]));
    format!(
        "{}{ELISION}{}",
        String::from_utf16_lossy(&units[..head]),
        String::from_utf16_lossy(&units[tail..])
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_launch_failure_is_reported_on_one_line() {
        assert_eq!(
            sanitize_reason(
                "The browser exited with code 1.\nBrowser output: first\r\n\tsecond \u{1b}[0mthird  "
            ),
            "The browser exited with code 1. Browser output: first second [0mthird"
        );
    }

    #[test]
    fn credentials_devtools_ids_and_secret_parameters_are_masked() {
        assert_eq!(
            sanitize_reason(
                "Proxy http://alice:s3cret@proxy.example:8080 refused; ws://127.0.0.1:9222/devtools/browser/0b5e2c1a-41 closed; --api-key=abc123 token=xyz&page=2 Password=hunter2"
            ),
            "Proxy http://***@proxy.example:8080 refused; ws://127.0.0.1:9222/devtools/browser/*** closed; --api-key=*** token=***&page=2 Password=***"
        );
    }

    #[test]
    fn a_long_reason_keeps_its_start_and_its_end() {
        let reason = sanitize_reason(&format!(
            "The browser exited with code 1. Browser output: {}the last words",
            "noise ".repeat(500)
        ));
        assert!(reason.len() <= MAX_REASON_LENGTH);
        assert!(reason.starts_with("The browser exited with code 1. Browser output: noise"));
        assert!(reason.contains(ELISION));
        assert!(reason.ends_with("the last words"));
    }

    #[test]
    fn shortening_never_splits_a_character() {
        for offset in 0..2 {
            let reason = sanitize_reason(&format!(
                "{}{}",
                "x".repeat(offset),
                "\u{1F680}".repeat(400)
            ));
            assert!(!reason.contains('\u{FFFD}'));
            assert!(reason.encode_utf16().count() <= MAX_REASON_LENGTH);
        }
    }
}
