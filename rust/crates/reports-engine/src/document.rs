//! What the engine can tell about a document before Chrome sees it.

use reports_core::PdfOptions;

/// What can happen in a document by itself, from the least to the most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Life {
    /// It is static: nothing can run a script, and nothing moves.
    None,
    /// Style sheets may animate it. Nothing notices when that ends.
    Styles,
    /// Anything.
    Scripts,
}

/// What starts an element that runs a script, may load one, or holds a document of its own; and those
/// whose picture depends on when it is taken. Tag names follow `<` at once, so no spelling hides one.
const ELEMENTS: [&[u8]; 14] = [
    b"script",
    b"iframe",
    b"frame", // and <frameset
    b"fencedframe",
    b"portal",
    b"object",
    b"embed",
    b"applet",
    b"link",    // rel=modulepreload, preload, prerender
    b"animate", // and its relatives; they can also change what a link does
    b"set",
    b"marquee",
    b"video",
    b"audio",
];

/// The letters those names start with, one bit each. Most tags of a document start with another.
const FIRST_LETTERS: u32 = {
    let (mut letters, mut index) = (0, 0);
    while index < ELEMENTS.len() {
        letters |= 1 << (ELEMENTS[index][0] - b'a');
        index += 1;
    }
    letters
};

/// The same, for what is not an element: the word, and where in it the letter is that is looked for.
const WITH_V: [(&[u8], usize); 2] = [
    (b"javascript:", 2),
    (b"http-equiv", 9), // refresh navigates
];

/// What starts with F, and what has one: with these, a page without frames shows a focused field without its
/// ring, a CSS animation at another moment, and an optional font not at all.
const WITH_F: [(&[u8], usize, Life); 3] = [
    (b"autofocus", 4, Life::Scripts),
    (b"keyframes", 3, Life::Styles),
    (b"font-display", 0, Life::Styles),
];

/// What can happen in the document, or in the header and footer. Goes by the text alone and says too much
/// when in doubt, for example when a paragraph is about `<script>`.
///
/// A script behind an entity (`&#106;avascript:`) passes, but only in a link, and nobody clicks. Should
/// something else pass that runs a script, the page notices: see `IsolatedPage::hold_still`.
pub(crate) fn life(html: &str, options: &PdfOptions) -> Life {
    if options.wait_for_signal.is_some() {
        return Life::Scripts;
    }
    [
        Some(html),
        options.header_template.as_deref(),
        options.footer_template.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(|text| life_of(text.as_bytes()))
    .max()
    .unwrap_or(Life::None)
}

/// Whether the document may have text in a script that Liberation, the image's first font, does not have. Says yes too
/// often: Vietnamese has letters that start like Georgian ones, and any numeric character reference may be one.
pub(crate) fn has_other_scripts(html: &str) -> bool {
    let text = html.as_bytes();
    // Lead bytes of UTF-8: Armenian; Arabic to Thaana; and the rest of Unicode but for U+2000 to U+2FFF, which are
    // punctuation and symbols. Whole blocks, without a look at the result in between, take a fraction of the instructions.
    let in_block = |block: &[u8]| {
        block.iter().fold(false, |found, byte| {
            found | matches!(byte, 0xd4..=0xd6 | 0xd8..=0xe1 | 0xe3..=0xef)
        })
    };
    !html.is_ascii()
        && (text.chunks(256).any(in_block)
            // Chinese beyond U+FFFF. Emoji start with the same byte.
            || memchr::memchr_iter(0xf0, text).any(|at| text[at + 1] >= 0xa0))
        || memchr::memmem::find(text, b"&#").is_some()
}

/// Three passes, each from one rare byte to the next: a document can have tens of megabytes. HTML and CSS
/// fold only ASCII letters.
fn life_of(text: &[u8]) -> Life {
    let holds = |word: &[u8], at: usize, found: usize| {
        found
            .checked_sub(at)
            .is_some_and(|start| starts_with(&text[start..], word))
    };
    let mut marks = memchr::memchr3_iter(b'<', b'=', b'\0', text);
    let mut with_v = memchr::memchr2_iter(b'v', b'V', text);
    if marks.any(|at| match text[at] {
        b'<' => {
            let tag = &text[at + 1..];
            tag.first().is_some_and(|first| {
                first.is_ascii_alphabetic()
                    && FIRST_LETTERS >> (first.to_ascii_lowercase() - b'a') & 1 == 1
            }) && ELEMENTS.iter().any(|name| starts_with(tag, name))
        }
        b'=' => ends_with_handler(&text[..at]),
        // The parser drops it or replaces it, depending on where it is.
        _ => true,
    }) || with_v.any(|found| WITH_V.iter().any(|(word, at)| holds(word, *at, found)))
    {
        return Life::Scripts;
    }
    memchr::memchr2_iter(b'f', b'F', text)
        .flat_map(|found| WITH_F.iter().map(move |word| (found, word)))
        .filter(|(found, (word, at, _))| holds(word, *at, *found))
        .map(|(_, (_, _, life))| *life)
        .max()
        .unwrap_or(Life::None)
}

/// Whether `text` starts with `word`, which is in lower case, in any letter case.
fn starts_with(text: &[u8], word: &[u8]) -> bool {
    text.first().is_some_and(|first| first | 0x20 == word[0])
        && text
            .get(..word.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(word))
}

/// Whether what precedes an `=` looks like the name of an event handler, `on…`. Those are ASCII letters, and
/// between a name and its `=` there can only be whitespace.
fn ends_with_handler(text: &[u8]) -> bool {
    let name = text.trim_ascii_end();
    let start = name
        .iter()
        .rposition(|byte| !byte.is_ascii_alphabetic())
        .map_or(0, |last| last + 1);
    name[start..]
        .get(..2)
        .is_some_and(|on| on.eq_ignore_ascii_case(b"on"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(html: &str) -> bool {
        life(html, &PdfOptions::default()) == Life::None
    }

    #[test]
    fn scripts_that_liberation_lacks_are_noticed() {
        for text in [
            "Անի",
            "ليلى",
            "އަހުމަދު",
            "प्रिया",
            "สมชาย",
            "ნინო",
            "ሰላም",
            "សុខា",
            "山田",
            "さくら",
            "김민수",
            "𠮷野",
            "&#24352;",
            "&#x5F20;",
        ] {
            assert!(has_other_scripts(&format!("<b>{text}</b>")), "{text}");
        }
        for text in [
            "",
            "Anna",
            "Óskarsdóttir",
            "Иван",
            "Μαρία",
            "“€ 5” – …",
            "→ ☎",
            "😀",
            "&amp; # &eacute;",
        ] {
            assert!(!has_other_scripts(&format!("<b>{text}</b>")), "{text}");
        }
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
            assert_eq!(life("<p>x</p>", &options), Life::Scripts);
        }
        let harmless = PdfOptions {
            header_template: Some("<span class=title></span>".to_owned()),
            ..PdfOptions::default()
        };
        assert_eq!(life("<p>x</p>", &harmless), Life::None);
    }

    /// The check as it was first written: one search of the whole text for each word.
    fn life_by_word(text: &[u8]) -> Life {
        let scripts = [
            "<script",
            "<iframe",
            "<frame",
            "<fencedframe",
            "<portal",
            "<object",
            "<embed",
            "<applet",
            "<link",
            "<animate",
            "<set",
            "<marquee",
            "<video",
            "<audio",
            "javascript:",
            "http-equiv",
            "autofocus",
            "\0",
        ];
        let contains = |word: &str| {
            text.windows(word.len())
                .any(|part| part.eq_ignore_ascii_case(word.as_bytes()))
        };
        let has_handler = (0..text.len()).filter(|at| text[*at] == b'=').any(|at| {
            let name = text[..at].trim_ascii_end();
            let start = name
                .iter()
                .rposition(|byte| !byte.is_ascii_alphabetic())
                .map_or(0, |last| last + 1);
            name[start..].len() >= 2 && name[start..][..2].eq_ignore_ascii_case(b"on")
        });
        if scripts.into_iter().any(contains) || has_handler {
            Life::Scripts
        } else if ["keyframes", "font-display"].into_iter().any(contains) {
            Life::Styles
        } else {
            Life::None
        }
    }

    #[test]
    fn a_few_passes_find_what_a_search_for_every_word_finds() {
        const PARTS: [&str; 40] = [
            "<",
            "=",
            "\0",
            "f",
            "F",
            "v",
            "V",
            "on",
            "ON",
            "oN",
            "o",
            "n",
            " ",
            "\n",
            "\u{b}",
            "-",
            ":",
            "/",
            "\"",
            "\u{17f}",
            "\u{212a}",
            "<script",
            "<iframe",
            "<frame",
            "<fencedframe",
            "<portal",
            "<object",
            "<embed",
            "<applet",
            "<link",
            "<animate",
            "<set",
            "<marquee",
            "<video",
            "<audio",
            "javascript:",
            "http-equiv",
            "keyframes",
            "font-display",
            "autofocus",
        ];
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut random = move |below: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state >> 33).unwrap() % below
        };
        let mut lives = [0; 3];
        let documents = 200_000;
        for _ in 0..documents {
            let mut text = Vec::new();
            for _ in 0..random(7) {
                let mut part = PARTS[random(PARTS.len())].as_bytes().to_vec();
                // Most words are damaged a little, or cut off, so that they are almost found.
                match random(5) {
                    0 => part.truncate(random(part.len() + 1)),
                    1 => drop(part.drain(..random(part.len() + 1))),
                    2 => {
                        let at = random(part.len());
                        part[at] ^= [0x20, 0x01, 0x80, 0x40][random(4)];
                    }
                    3 => part.insert(random(part.len() + 1), b" <=-\0sx\xff"[random(8)]),
                    _ => part.iter_mut().for_each(|byte| {
                        if random(2) == 0 {
                            byte.make_ascii_uppercase();
                        }
                    }),
                }
                text.extend(part);
            }
            let expected = life_by_word(&text);
            lives[expected as usize] += 1;
            assert_eq!(
                life_of(&text),
                expected,
                "{:?}",
                String::from_utf8_lossy(&text)
            );
        }
        // No answer is rare.
        assert!(
            lives.iter().all(|count| *count > documents / 50),
            "{lives:?}"
        );
    }

    #[test]
    fn words_are_found_at_both_ends_of_a_document() {
        for word in [
            "<script",
            "<set",
            "keyframes",
            "font-display",
            "autofocus",
            "javascript:",
            "http-equiv",
            "\0",
            "on=",
        ] {
            for document in [
                word.to_owned(),
                format!("{word} x"),
                format!("x {word}"),
                format!("{}{word}{}", "x ".repeat(999), " y".repeat(999)),
            ] {
                assert!(!check(&document), "{document}");
                assert_eq!(
                    life_of(document.as_bytes()),
                    life_by_word(document.as_bytes()),
                    "{document}"
                );
            }
        }
    }
}
