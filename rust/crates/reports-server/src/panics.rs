//! Logs panics like everything else. Rust writes them to standard error, where neither the console's format
//! nor the exporter of logs applies, and with their whole message.

use std::{
    any::Any,
    panic::{self, PanicHookInfo},
};

/// Logs every panic from now on, in place of what Rust writes. A panic in a request is logged within its span,
/// so its trace leads to it.
pub(crate) fn log() {
    panic::set_hook(Box::new(report));
}

fn report(panic: &PanicHookInfo<'_>) {
    let place = panic
        .location()
        .map_or_else(|| "an unknown place".to_owned(), ToString::to_string);
    tracing::error!(
        target: "Atli.Reports.Server",
        event_id = 23,
        "A defect in the server: it panicked at {place}: {}",
        message(panic.payload())
    );
}

/// The message, if it is the same whatever the server was working on. Others can quote the document, as that of
/// `Result::expect` quotes the error, and no log may contain any of it.
fn message(payload: &(dyn Any + Send)) -> &'static str {
    payload
        .downcast_ref::<&'static str>()
        .copied()
        .unwrap_or("(the message is left out, because it may quote the document)")
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tracing_subscriber::layer::SubscriberExt as _;

    use super::*;
    use crate::logging::tests::Capture;

    fn read(document: &str) -> Result<(), String> {
        Err(document.to_owned())
    }

    #[test]
    fn a_panic_is_logged_with_its_place_and_without_the_document() {
        let text = Arc::new(Mutex::new(String::new()));
        let subscriber = tracing_subscriber::registry().with(Capture(Arc::clone(&text)));
        // The other tests report their own panics the usual way.
        let usual = panic::take_hook();
        log();
        let (quoted, fixed) = tracing::subscriber::with_default(subscriber, || {
            (
                panic::catch_unwind(|| read("secret").expect("Not read")),
                panic::catch_unwind(|| panic!("Never empty.")),
            )
        });
        panic::set_hook(usual);

        let quoted = quoted.unwrap_err().downcast::<String>().unwrap();
        assert!(quoted.contains("secret"), "{quoted}");
        assert!(fixed.is_err());
        let text = text.lock().unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 4, "{text}");
        assert_eq!(lines[0], "fail: Atli.Reports.Server[23]");
        assert!(lines[1].contains("panicked at crates/reports-server/src/panics.rs:"));
        assert!(
            lines[1].ends_with(": (the message is left out, because it may quote the document)")
        );
        assert!(lines[3].ends_with(": Never empty."));
        assert!(!text.contains("secret"), "{text}");
    }
}
