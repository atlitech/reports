//! The JSON body of `POST /convert`, as `Atli.Reports.Client` writes it.

use std::{
    convert::Infallible,
    fmt::Write as _,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use bytes::Bytes;
use http_body::Frame;
use reports_core::{ConvertRequest, Margins, PageOrientation, PaperSize, PdfOptions};

pub const CONTENT_TYPE: &str = "application/json; charset=utf-8";

/// How much of the body is written at a time.
const CHUNK: usize = 16 * 1024;

const HTML_START: &[u8] = br#"{"html":""#;

/// One conversion, ready to be sent any number of times. The HTML is escaped as it is sent, so it is
/// held once whatever its size.
pub struct ConvertBody {
    html: String,
    /// Everything after the HTML.
    rest: Vec<u8>,
}

impl ConvertBody {
    pub fn new(request: ConvertRequest) -> Arc<Self> {
        let mut rest = br#"","options":"#.to_vec();
        write_options(&mut rest, &request.options);
        rest.push(b'}');
        Arc::new(Self {
            html: request.html,
            rest,
        })
    }

    /// The body from its start.
    pub fn stream(self: &Arc<Self>) -> ConvertBodyStream {
        ConvertBodyStream {
            body: self.clone(),
            next: Next::Start,
        }
    }
}

enum Next {
    Start,
    /// The HTML from this byte on.
    Html(usize),
    End,
}

/// A [`ConvertBody`] being sent. Its length is unknown until the HTML is escaped, so it travels
/// chunked.
pub struct ConvertBodyStream {
    body: Arc<ConvertBody>,
    next: Next,
}

impl http_body::Body for ConvertBodyStream {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        let mut chunk = Vec::with_capacity(CHUNK + 16);
        let from = match self.next {
            Next::Start => {
                chunk.extend_from_slice(HTML_START);
                0
            }
            Next::Html(from) => from,
            Next::End => return Poll::Ready(None),
        };
        let to = escape(&mut chunk, &self.body.html, from, CHUNK);
        if to < self.body.html.len() {
            self.next = Next::Html(to);
        } else {
            chunk.extend_from_slice(&self.body.rest);
            self.next = Next::End;
        }
        Poll::Ready(Some(Ok(Frame::data(chunk.into()))))
    }

    fn is_end_stream(&self) -> bool {
        matches!(self.next, Next::End)
    }
}

/// Spells out every option, so the server's own defaults never decide the outcome; options without
/// a value are left out.
fn write_options(out: &mut Vec<u8>, options: &PdfOptions) {
    // Without `..`, so that a new option cannot be forgotten here.
    let PdfOptions {
        orientation,
        margins:
            Margins {
                top,
                bottom,
                left,
                right,
            },
        paper_size,
        print_background,
        scale,
        header_template,
        footer_template,
        display_header_footer,
        page_ranges,
        prefer_css_page_size,
        generate_tagged_pdf,
        wait_for_signal,
        wait_timeout,
    } = options;
    let mut json = Object::start(out);
    json.optional("orientation", name(&PageOrientation::NAMED, orientation));
    if let Some(name) = name(&PaperSize::NAMED, paper_size) {
        json.text("paperSize", name);
    } else {
        json.number("paperWidth", paper_size.width);
        json.number("paperHeight", paper_size.height);
    }
    json.name("margins");
    let mut margins = Object::start(json.out);
    margins.number("top", *top);
    margins.number("bottom", *bottom);
    margins.number("left", *left);
    margins.number("right", *right);
    margins.end();
    json.flag("printBackground", *print_background);
    json.number("scale", *scale);
    json.optional("headerTemplate", header_template.as_deref());
    json.optional("footerTemplate", footer_template.as_deref());
    json.flag("displayHeaderFooter", *display_header_footer);
    json.optional("pageRanges", page_ranges.as_deref());
    json.flag("preferCSSPageSize", *prefer_css_page_size);
    json.flag("generateTaggedPdf", *generate_tagged_pdf);
    json.optional("waitForSignal", wait_for_signal.as_deref());
    // An infinite wait is -1 ms, so it travels as -0.001 and the server reads it back as such.
    json.number("waitTimeoutSeconds", wait_timeout.as_secs_f64());
    json.end();
}

fn name<T: PartialEq>(named: &[(&'static str, T)], value: &T) -> Option<&'static str> {
    named
        .iter()
        .find_map(|(name, known)| (known == value).then_some(*name))
}

/// Writes a JSON object with this wire format's escaping.
struct Object<'a> {
    out: &'a mut Vec<u8>,
    empty: bool,
}

impl<'a> Object<'a> {
    fn start(out: &'a mut Vec<u8>) -> Self {
        out.push(b'{');
        Self { out, empty: true }
    }

    fn name(&mut self, name: &str) {
        if !std::mem::take(&mut self.empty) {
            self.out.push(b',');
        }
        self.out.push(b'"');
        self.out.extend_from_slice(name.as_bytes());
        self.out.extend_from_slice(b"\":");
    }

    fn text(&mut self, name: &str, value: &str) {
        self.name(name);
        self.out.push(b'"');
        escape(self.out, value, 0, usize::MAX);
        self.out.push(b'"');
    }

    fn optional(&mut self, name: &str, value: Option<&str>) {
        if let Some(value) = value {
            self.text(name, value);
        }
    }

    fn number(&mut self, name: &str, value: f64) {
        self.name(name);
        self.out.extend_from_slice(value.to_string().as_bytes());
    }

    fn flag(&mut self, name: &str, value: bool) {
        self.name(name);
        self.out.extend_from_slice(value.to_string().as_bytes());
    }

    fn end(self) {
        self.out.push(b'}');
    }
}

/// Appends `text` from byte `from`, escaped, until `out` holds `limit` bytes or a few more. Returns
/// the byte to go on from.
fn escape(out: &mut Vec<u8>, text: &str, from: usize, limit: usize) -> usize {
    let bytes = text.as_bytes();
    // Where the characters that need no escaping, and are not copied yet, start.
    let mut run = from;
    for (offset, c) in text[from..].char_indices() {
        let at = from + offset;
        if out.len() + (at - run) >= limit {
            out.extend_from_slice(&bytes[run..at]);
            return at;
        }
        if !needs_escape(c) {
            continue;
        }
        out.extend_from_slice(&bytes[run..at]);
        run = at + c.len_utf8();
        let short = match c {
            '"' => b'"',
            '\\' => b'\\',
            '\u{8}' => b'b',
            '\u{c}' => b'f',
            '\n' => b'n',
            '\r' => b'r',
            '\t' => b't',
            _ => {
                let mut escaped = String::with_capacity(12);
                for unit in c.encode_utf16(&mut [0; 2]) {
                    // Writing to a String cannot fail.
                    let _ = write!(escaped, "\\u{unit:04X}");
                }
                out.extend_from_slice(escaped.as_bytes());
                continue;
            }
        };
        out.extend_from_slice(&[b'\\', short]);
    }
    out.extend_from_slice(&bytes[run..]);
    text.len()
}

/// The characters `JavaScriptEncoder.UnsafeRelaxedJsonEscaping` escapes. JSON needs only the first
/// few; the rest are kept because they decide how large a document is for the renderer, whose body
/// limit the caller hears about. .NET also escapes the BMP's unassigned code points.
const fn needs_escape(c: char) -> bool {
    match c {
        '"' | '\\' | '\0'..='\u{1f}' => true,
        ' '..='~' => false,
        _ => matches!(
            c,
            '\u{7f}'..='\u{a0}'
                | '\u{1680}'
                | '\u{2000}'..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{e000}'..='\u{f8ff}'
                | '\u{feff}'
                | '\u{10000}'..
        ),
    }
}

#[cfg(test)]
mod tests {
    use http_body_util::BodyExt;
    use reports_core::{Margins, TimeSpan};
    use serde_json::{Value, json};

    use super::*;

    async fn write(html: &str, options: PdfOptions) -> (String, usize) {
        let body = ConvertBody::new(ConvertRequest {
            html: html.into(),
            options,
            caller: "caller".into(),
        });
        let mut stream = body.stream();
        let (mut written, mut frames) = (Vec::new(), 0);
        while let Some(frame) = stream.frame().await {
            let data = frame.unwrap().into_data().unwrap();
            assert!(data.len() <= CHUNK + body.rest.len() + 16);
            written.extend_from_slice(&data);
            frames += 1;
        }
        (String::from_utf8(written).unwrap(), frames)
    }

    async fn post(html: &str, options: PdfOptions) -> Value {
        serde_json::from_str(&write(html, options).await.0).unwrap()
    }

    #[tokio::test]
    async fn every_option_is_spelled_out_in_the_servers_request_shape() {
        let options = PdfOptions {
            orientation: PageOrientation::Landscape,
            margins: Margins {
                top: 1.0,
                bottom: 0.5,
                left: 0.25,
                right: 0.0,
            },
            paper_size: PaperSize::A4,
            print_background: false,
            scale: 1.5,
            header_template: Some("<span class=\"title\"></span>".into()),
            footer_template: Some("<span class=\"pageNumber\"></span>".into()),
            display_header_footer: true,
            page_ranges: Some("1-2, 4".into()),
            prefer_css_page_size: true,
            generate_tagged_pdf: true,
            wait_for_signal: Some("pdfReady".into()),
            wait_timeout: TimeSpan::from_millis(2500),
        };
        assert_eq!(
            write("<p>Hello</p>", options).await.0,
            r#"{"html":"<p>Hello</p>","options":{"orientation":"landscape","paperSize":"a4","margins":{"top":1,"bottom":0.5,"left":0.25,"right":0},"printBackground":false,"scale":1.5,"headerTemplate":"<span class=\"title\"></span>","footerTemplate":"<span class=\"pageNumber\"></span>","displayHeaderFooter":true,"pageRanges":"1-2, 4","preferCSSPageSize":true,"generateTaggedPdf":true,"waitForSignal":"pdfReady","waitTimeoutSeconds":2.5}}"#
        );
    }

    #[tokio::test]
    async fn default_options_are_explicit_and_unset_ones_are_omitted() {
        assert_eq!(
            post("<p>x</p>", PdfOptions::default()).await,
            json!({
                "html": "<p>x</p>",
                "options": {
                    "orientation": "portrait",
                    "paperSize": "letter",
                    "margins": { "top": 0.4, "bottom": 0.4, "left": 0.4, "right": 0.4 },
                    "printBackground": true,
                    "scale": 1,
                    "displayHeaderFooter": false,
                    "preferCSSPageSize": false,
                    "generateTaggedPdf": true,
                    "waitTimeoutSeconds": 30
                }
            })
        );
    }

    #[tokio::test]
    async fn named_paper_sizes_travel_by_name_and_others_in_inches() {
        for (width, height, name) in [
            (8.5, 11.0, "letter"),
            (8.5, 14.0, "legal"),
            (8.27, 11.69, "a4"),
            (11.69, 16.54, "a3"),
        ] {
            let options = PdfOptions {
                paper_size: PaperSize { width, height },
                ..PdfOptions::default()
            };
            let body = post("x", options).await;
            assert_eq!(body["options"]["paperSize"], name);
            assert!(body["options"].get("paperWidth").is_none());
        }
        let options = PdfOptions {
            paper_size: PaperSize {
                width: 5.5,
                height: 8.5,
            },
            ..PdfOptions::default()
        };
        let body = post("x", options).await;
        assert!(body["options"].get("paperSize").is_none());
        assert_eq!(body["options"]["paperWidth"], 5.5);
        assert_eq!(body["options"]["paperHeight"], 8.5);
    }

    #[tokio::test]
    async fn an_infinite_wait_travels_as_minus_one_millisecond() {
        let options = PdfOptions {
            wait_timeout: TimeSpan::INFINITE,
            ..PdfOptions::default()
        };
        assert_eq!(
            post("x", options).await["options"]["waitTimeoutSeconds"],
            -0.001
        );
    }

    #[tokio::test]
    async fn html_is_escaped_as_the_dotnet_client_escapes_it() {
        let html = "<a href='&'>\"\\\u{8}\u{c}\n\r\t\u{0}\u{7f}\u{85}\u{a0}\u{e9}\u{2028}\u{3000}\u{feff}\u{e000}\u{1f600}</a>";
        let (written, _) = write(html, PdfOptions::default()).await;
        assert!(written.starts_with(
            "{\"html\":\"<a href='&'>\\\"\\\\\\b\\f\\n\\r\\t\\u0000\\u007F\\u0085\\u00A0\u{e9}\\u2028\\u3000\\uFEFF\\uE000\\uD83D\\uDE00</a>\","
        ));
        let read: Value = serde_json::from_str(&written).unwrap();
        assert_eq!(read["html"], html);
    }

    #[tokio::test]
    async fn a_long_document_is_written_in_chunks_and_can_be_sent_again() {
        let html = "<p>\u{e9}\u{1f600}\"x</p>".repeat(20_000);
        let (written, frames) = write(&html, PdfOptions::default()).await;
        assert!(frames > written.len() / (CHUNK + 16));
        let read: Value = serde_json::from_str(&written).unwrap();
        assert_eq!(read["html"], html);
        assert_eq!(write(&html, PdfOptions::default()).await.0, written);
        assert_eq!(post("", PdfOptions::default()).await["html"], "");
    }
}
