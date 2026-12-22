//! The script that lets a page signal completion by calling `window.<name>()`.
//!
//! Bindings accept exactly one string argument, so the engine exposes one under its own name and
//! defines the page-facing function as a zero-argument wrapper. The wrapper looks the binding up when
//! it is called, so it does not matter which of the two the browser installs first. The script is
//! registered with `Page.addScriptToEvaluateOnNewDocument`, never written into the HTML, where a
//! `<script>` before the doctype would switch the document to quirks mode.

use std::fmt::Write;

/// The `DevTools` binding behind every signal.
pub(crate) const BINDING_NAME: &str = "__atliReportsSignal";

pub(crate) fn script(signal_name: &str) -> String {
    let name = escape(signal_name);
    format!(
        "(function(){{var n=\"{name}\";window[n]=function(){{\
         var b=window[\"{BINDING_NAME}\"];if(typeof b==='function'){{b('ready')}}}}}})();"
    )
}

/// Escapes everything but ASCII letters, digits, and a few harmless marks, so that no name can break
/// out of the string literal.
fn escape(name: &str) -> String {
    let mut escaped = String::with_capacity(name.len());
    for character in name.chars() {
        if character.is_ascii_alphanumeric() || matches!(character, '_' | '$' | '-' | '.' | ' ') {
            escaped.push(character);
        } else {
            for unit in character.encode_utf16(&mut [0; 2]) {
                // Writing to a String cannot fail.
                let _ = write!(escaped, "\\u{unit:04X}");
            }
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defines_a_zero_argument_function_that_calls_the_binding() {
        assert_eq!(
            script("pdfReady"),
            "(function(){var n=\"pdfReady\";window[n]=function(){\
             var b=window[\"__atliReportsSignal\"];if(typeof b==='function'){b('ready')}}})();"
        );
    }

    #[test]
    fn names_cannot_break_out_of_the_string() {
        let script = script("a\"b'c\\d\n</script>\u{1F680}");
        for forbidden in ["a\"b", "\n", "</script>", "<script"] {
            assert!(!script.contains(forbidden), "{script}");
        }
        assert!(script.contains("\\uD83D\\uDE80"));
    }
}
