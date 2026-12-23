//! Printing: the `Page.printToPDF` command and streaming its result out of the browser.

use std::path::Path;

use bytes::Bytes;
use reports_core::{PageOrientation, PdfOptions, PdfSink};

use crate::{
    devtools::{
        Message, Reply, Session,
        json::{members, string_contents},
    },
    error::EngineError,
    options::MEBIBYTE,
};

/// JSON-RPC's code for a failure that is not the caller's.
const SERVER_ERROR: i64 = -32000;

/// Maps `options` onto a command that returns the PDF as a stream handle.
pub(crate) fn print_message(message: Message, options: &PdfOptions) -> Message {
    let mut message = message
        .bool(
            "landscape",
            options.orientation == PageOrientation::Landscape,
        )
        .number("paperHeight", options.paper_size.height)
        .number("paperWidth", options.paper_size.width)
        .number("marginTop", options.margins.top)
        .number("marginBottom", options.margins.bottom)
        .number("marginLeft", options.margins.left)
        .number("marginRight", options.margins.right)
        .bool("printBackground", options.print_background)
        .number("scale", options.scale)
        .string("transferMode", "ReturnAsStream");
    let given = |text: &Option<String>| text.clone().filter(|text| !text.is_empty());
    if let Some(header) = given(&options.header_template) {
        message = message.string("headerTemplate", &header);
    }
    if let Some(footer) = given(&options.footer_template) {
        message = message.string("footerTemplate", &footer);
    }
    if options.display_header_footer {
        message = message.bool("displayHeaderFooter", true);
    }
    if let Some(ranges) = given(&options.page_ranges) {
        message = message.string("pageRanges", &ranges);
    }
    if options.prefer_css_page_size {
        message = message.bool("preferCSSPageSize", true);
    }
    message.bool("generateTaggedPDF", options.generate_tagged_pdf)
}

/// Streams the PDF into `sink` and returns its size. Sends nothing before `cleared` has been answered, and
/// nothing at all if the session has failed by then.
///
/// The next chunk is requested before the current one is written, so the browser reads while the
/// client receives.
pub(crate) async fn stream_to(
    stream: PdfStream<'_>,
    cleared: Reply,
    sink: &PdfSink,
    chunk_size: i32,
    directory: &Path,
) -> Result<u64, EngineError> {
    let read = || {
        let read = stream
            .session
            .message("IO.read")
            .string("handle", &stream.handle)
            .int("size", chunk_size);
        stream.session.start(read)
    };

    let mut written = 0;
    let mut pending = Some(read()?);
    match cleared.wait().await {
        // The page may have gone on to another document. That is an answer, too.
        Ok(_) | Err(EngineError::Protocol { .. }) => {}
        Err(error) => return Err(error),
    }
    while let Some(reply) = pending.take() {
        let chunk = match reply.wait().await {
            // The browser keeps the PDF in a temporary file, and only reading tells that it could not
            // write it.
            Err(EngineError::Protocol {
                code: SERVER_ERROR, ..
            }) if written == 0 => return Err(not_stored(directory)),
            reply => decode_chunk(&reply?)?,
        };
        if !chunk.eof {
            pending = Some(read()?);
        }
        if !chunk.data.is_empty() {
            written += chunk.data.len() as u64;
            sink.send(chunk.data)
                .await
                .map_err(|_| EngineError::SinkClosed)?;
        }
    }
    Ok(written)
}

/// Why the browser could not store a PDF in `directory`.
fn not_stored(directory: &Path) -> EngineError {
    let (free, all) = rustix::fs::statvfs(directory).map_or((0, 0), |space| {
        let bytes = |blocks: u64| blocks.saturating_mul(space.f_frsize);
        (bytes(space.f_bavail), bytes(space.f_blocks))
    });
    no_room(free, all)
}

/// The browser has deleted what it had written, so what is free now is what this PDF had. If that is most of
/// the directory, no other browser has room for the PDF either: it is the document's fault, and another try
/// would be in vain.
fn no_room(free: u64, all: u64) -> EngineError {
    if all > 0 && free >= all / 2 {
        EngineError::PdfTooLarge(free / MEBIBYTE)
    } else {
        EngineError::unavailable(
            "The browser could not store the PDF. Its temporary directory is full.",
        )
    }
}

/// A PDF the browser holds until this is dropped.
pub(crate) struct PdfStream<'a> {
    session: &'a Session,
    handle: String,
}

impl<'a> PdfStream<'a> {
    pub(crate) const fn new(session: &'a Session, handle: String) -> Self {
        Self { session, handle }
    }
}

impl Drop for PdfStream<'_> {
    fn drop(&mut self) {
        let close = self
            .session
            .message("IO.close")
            .string("handle", &self.handle);
        self.session.post(close);
    }
}

#[derive(Debug)]
struct Chunk {
    data: Bytes,
    eof: bool,
}

/// Reads the result of an `IO.read`, decoding base64 straight from the received frame into the
/// buffer that goes to the client.
fn decode_chunk(result: &Bytes) -> Result<Chunk, EngineError> {
    let mut eof = false;
    let mut encoded = false;
    let mut data = Bytes::new();
    for member in members(result) {
        let (name, value) = member.map_err(|_| unexpected("IO.read returned no result object."))?;
        match name {
            b"eof" => eof = &result[value] == b"true",
            b"base64Encoded" => encoded = &result[value] == b"true",
            b"data" => {
                let text = string_contents(&result[value.clone()])
                    .ok_or_else(|| unexpected("IO.read returned data that is not a string."))?;
                data = if memchr::memchr(b'\\', text).is_some() {
                    let text: String = serde_json::from_slice(&result[value])
                        .map_err(|error| EngineError::Unexpected(error.to_string()))?;
                    text.into()
                } else {
                    result.slice_ref(text)
                };
            }
            _ => {}
        }
    }
    if encoded {
        data = decode_base64(&data)
            .ok_or_else(|| unexpected("IO.read returned malformed base64 data."))?;
    }
    Ok(Chunk { data, eof })
}

fn decode_base64(text: &[u8]) -> Option<Bytes> {
    let decode = |text: &[u8]| base64_simd::STANDARD.decode_to_vec(text).ok();
    decode(text)
        .or_else(|| {
            // Whitespace is legal in base64, although Chromium writes none.
            let is_space = |byte: &u8| matches!(byte, b' ' | b'\t' | b'\r' | b'\n');
            let text: Vec<u8> = text
                .iter()
                .copied()
                .filter(|byte| !is_space(byte))
                .collect();
            decode(&text)
        })
        .map(Bytes::from)
}

fn unexpected(message: &str) -> EngineError {
    EngineError::Unexpected(message.to_owned())
}

#[cfg(test)]
mod tests {
    use reports_core::{Margins, PaperSize};
    use serde_json::json;

    use super::*;
    use crate::tests::support::message;

    fn decode(json: &str) -> Result<Chunk, EngineError> {
        decode_chunk(&Bytes::copy_from_slice(json.as_bytes()))
    }

    fn encoded(data: &str) -> Result<Chunk, EngineError> {
        decode(&format!(
            r#"{{"base64Encoded":true,"data":"{data}","eof":true}}"#
        ))
    }

    #[test]
    fn default_options_map_to_a_portrait_letter_page_streamed_back() {
        let printed = print_message(message("Page.printToPDF"), &PdfOptions::default()).json();
        assert_eq!(printed["method"], "Page.printToPDF");
        assert_eq!(
            printed["params"],
            json!({
                "landscape": false, "paperHeight": 11, "paperWidth": 8.5,
                "marginTop": 0.4, "marginBottom": 0.4, "marginLeft": 0.4, "marginRight": 0.4,
                "printBackground": true, "scale": 1, "transferMode": "ReturnAsStream",
                "generateTaggedPDF": true
            })
        );
    }

    #[test]
    fn every_option_maps_to_its_parameter() {
        let options = PdfOptions {
            orientation: PageOrientation::Landscape,
            paper_size: PaperSize::A4,
            margins: Margins {
                top: 1.0,
                bottom: 0.0,
                left: 0.0,
                right: 0.0,
            },
            print_background: false,
            scale: 0.5,
            header_template: Some("<span class=\"title\"></span>".into()),
            footer_template: Some("<span class=\"pageNumber\"></span>".into()),
            display_header_footer: true,
            page_ranges: Some("1-2".into()),
            prefer_css_page_size: true,
            generate_tagged_pdf: false,
            ..PdfOptions::default()
        };
        assert_eq!(
            print_message(message("Page.printToPDF"), &options).json()["params"],
            json!({
                "landscape": true, "paperHeight": 11.69, "paperWidth": 8.27,
                "marginTop": 1, "marginBottom": 0, "marginLeft": 0, "marginRight": 0,
                "printBackground": false, "scale": 0.5, "transferMode": "ReturnAsStream",
                "headerTemplate": "<span class=\"title\"></span>",
                "footerTemplate": "<span class=\"pageNumber\"></span>",
                "displayHeaderFooter": true, "pageRanges": "1-2", "preferCSSPageSize": true,
                "generateTaggedPDF": false
            })
        );
    }

    #[test]
    fn a_pdf_that_has_no_room_is_too_large_unless_others_fill_the_directory() {
        const MIB: u64 = 1024 * 1024;
        for (free, all, too_large) in [
            (128 * MIB, 128 * MIB, true),
            (64 * MIB, 128 * MIB, true),
            (63 * MIB, 128 * MIB, false),
            (0, 128 * MIB, false),
            // The operating system does not say.
            (0, 0, false),
        ] {
            let error = no_room(free, all);
            assert_eq!(matches!(error, EngineError::PdfTooLarge(_)), too_large);
            assert_eq!(error.is_browser_unavailable(), !too_large);
        }
        assert!(matches!(
            not_stored(Path::new("/does/not/exist")),
            EngineError::BrowserUnavailable(_)
        ));
    }

    #[test]
    fn a_chunk_is_decoded_with_its_end_of_file_flag() {
        let chunk = decode(r#"{"base64Encoded":true,"data":"JVBERi0xLjQ=","eof":false}"#).unwrap();
        assert_eq!((chunk.data.as_ref(), chunk.eof), (&b"%PDF-1.4"[..], false));
        // The last read can carry data; dropping it would truncate the PDF.
        let chunk = decode(r#"{"eof":true,"data":"JSVFT0Y=","base64Encoded":true}"#).unwrap();
        assert_eq!((chunk.data.as_ref(), chunk.eof), (&b"%%EOF"[..], true));
        let chunk = encoded("").unwrap();
        assert!(chunk.data.is_empty() && chunk.eof);
        let chunk = decode(r#"{"base64Encoded":false,"data":"plain","eof":true}"#).unwrap();
        assert_eq!(chunk.data, "plain");
    }

    #[test]
    fn a_chunk_of_any_size_round_trips() {
        for size in [32, 1024 * 1024] {
            let bytes: Vec<u8> = (0..=250).cycle().take(size).collect();
            let chunk = encoded(&base64_simd::STANDARD.encode_to_string(&bytes)).unwrap();
            assert_eq!(chunk.data, bytes);
        }
    }

    #[test]
    fn escapes_and_whitespace_are_accepted() {
        assert_eq!(encoded(r"JVBERi0xLjQ\/").unwrap().data.len(), 9);
        for (data, expected) in [
            ("QUJD", "ABC"),
            (r" Q\tU\rI=\n ", "AB"),
            (r"Q Q=\n= ", "A"),
            (r" \t\r\n ", ""),
        ] {
            assert_eq!(encoded(data).unwrap().data, expected);
        }
    }

    #[test]
    fn malformed_data_is_rejected() {
        for data in ["not base64!", "=", "Q===", "QQ==AA=="] {
            assert!(encoded(data).is_err(), "{data}");
        }
        assert!(decode("[]").is_err());
        assert!(decode(r#"{"data":5,"eof":true}"#).is_err());
    }
}
