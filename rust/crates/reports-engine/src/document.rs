//! What the engine can tell about a document before Chrome sees it.

use reports_core::PdfOptions;

/// What starts an element that runs a script, may load one, or holds a document of its own; and those
/// whose picture depends on when it is taken. Tag names follow `<` at once, so no spelling hides one.
const ELEMENTS: [&[u8]; 14] = [
    b"<script",
    b"<iframe",
    b"<frame", // and <frameset
    b"<fencedframe",
    b"<portal",
    b"<object",
    b"<embed",
    b"<applet",
    b"<link",    // rel=modulepreload, preload, prerender
    b"<animate", // and its relatives; they can also change what a link does
    b"<set",
    b"<marquee",
    b"<video",
    b"<audio",
];

/// The same, for what is not an element. A page without frames shows a CSS animation at another moment, a
/// focused field without its ring, and an optional font not at all.
const WORDS: [&[u8]; 6] = [
    b"javascript:",
    b"http-equiv", // refresh navigates
    b"keyframes",
    b"font-display",
    b"autofocus",
    b"\0", // the parser drops it or replaces it, depending on where it is
];

/// Whether nothing in the document or the header and footer can run a script, and nothing in it moves.
/// Goes by the text alone and says no when in doubt, for example when a paragraph is about `<script>`.
///
/// A script behind an entity (`&#106;avascript:`) passes, but only in a link, and nobody clicks. Should
/// something else pass that runs a script, the page notices: see `IsolatedPage::hold_still`.
pub(crate) fn is_static(html: &str, options: &PdfOptions) -> bool {
    options.wait_for_signal.is_none()
        && [
            Some(html),
            options.header_template.as_deref(),
            options.footer_template.as_deref(),
        ]
        .into_iter()
        .flatten()
        .all(|text| {
            let text = text.as_bytes();
            !ELEMENTS
                .iter()
                .chain(&WORDS)
                .any(|word| contains(text, word))
                && !has_event_handler(text)
        })
}

/// Whether `text` holds `word` in any letter case. HTML and CSS fold only ASCII letters.
fn contains(text: &[u8], word: &[u8]) -> bool {
    let (first, rest) = (word[0], &word[1..]);
    memchr::memchr2_iter(first, first.to_ascii_uppercase(), text).any(|at| {
        text[at + 1..]
            .get(..rest.len())
            .is_some_and(|found| found.eq_ignore_ascii_case(rest))
    })
}

/// Whether anything looks like `on…=`. The names of event handlers are ASCII letters, and between a name
/// and its `=` there can only be whitespace.
fn has_event_handler(text: &[u8]) -> bool {
    memchr::memchr_iter(b'=', text).any(|at| {
        let name = text[..at].trim_ascii_end();
        let start = name
            .iter()
            .rposition(|byte| !byte.is_ascii_alphabetic())
            .map_or(0, |last| last + 1);
        name[start..]
            .get(..2)
            .is_some_and(|on| on.eq_ignore_ascii_case(b"on"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(html: &str) -> bool {
        is_static(html, &PdfOptions::default())
    }

    #[test]
    fn ordinary_documents_are_static() {
        for html in [
            "",
            "<p>x</p>",
            "<!DOCTYPE html><html lang=en><head><meta charset=\"utf-8\"><title>Invoice</title><style>\
             @page { size: A4 } @font-face { font-family: x; src: url(data:font/ttf;base64,AAAA) }\
             td::before { content: 'a=b' }</style></head><body class=\"main\"><table><tr><td style='color:red'>\
             1 &lt; 2 &amp;&amp; on we go</td></tr></table><img alt=\"\" src=\"data:image/png;base64,iVBORw0KGgo=\">\
             <svg viewBox='0 0 1 1'><path d='M0 0'/><use href='#a'/></svg><a href=\"https://example.com/?a=1\">x</a>\
             <form><input value=on><button>b</button></form></body></html>",
            "a < script, <\nscript> and < iframe are text",
            "position = 1, button=2, <section id=on>",
        ] {
            assert!(check(html), "{html}");
        }
    }

    #[test]
    fn whatever_could_run_or_load_a_script_is_not_static() {
        for html in [
            "<script>1</script>",
            "<SCRIPT src=x>",
            "<ScRiPt/x>",
            "<svg><script href='data:,1'/></svg>",
            "<!-- <script> -->",
            "<template><script>1</script></template>",
            "<iframe srcdoc=x>",
            "<IFRAME>",
            "<frameset><frame src=x>",
            "<fencedframe>",
            "<portal>",
            "<object data=x>",
            "<embed src=x>",
            "<applet>",
            "<link rel=modulepreload href='data:text/javascript,1'>",
            "<body onload=1>",
            "<img src=x onerror='1'>",
            "<img src=x ONERROR = 1>",
            "<img/onerror=1>",
            "<img src='x'onerror=1>",
            "<img src=\"x\"onerror\n\t\r\x0c=\n1>",
            "<svg/onload=1>",
            "onload=1",
            "<a href='javascript:1'>",
            "<a href=JavaScript:1>",
            "<meta http-equiv=refresh content='0;url=x'>",
            "<META HTTP-EQUIV = 'refresh'>",
            "<svg><animate attributeName=href to='x'/><set/></svg>",
            "<svg><animateTransform/></svg>",
            "<scr\0ipt>",
        ] {
            assert!(!check(html), "{html:?}");
        }
    }

    #[test]
    fn whatever_moves_is_not_static() {
        for html in [
            "<style>@keyframes a {}</style>",
            "<style>@-webkit-KeyFrames a {}</style>",
            "<style>@font-face { font-display: optional }</style>",
            "<marquee>x</marquee>",
            "<video controls>",
            "<audio controls>",
            "<input autofocus>",
        ] {
            assert!(!check(html), "{html}");
        }
    }

    #[test]
    fn a_signal_and_scripts_in_the_templates_count_too() {
        let script = Some("<b onclick=1>".to_owned());
        for options in [
            PdfOptions {
                wait_for_signal: Some("ready".to_owned()),
                ..PdfOptions::default()
            },
            PdfOptions {
                header_template: script.clone(),
                ..PdfOptions::default()
            },
            PdfOptions {
                footer_template: script,
                ..PdfOptions::default()
            },
        ] {
            assert!(!is_static("<p>x</p>", &options));
        }
        let harmless = PdfOptions {
            header_template: Some("<span class=title></span>".to_owned()),
            ..PdfOptions::default()
        };
        assert!(is_static("<p>x</p>", &harmless));
    }
}
