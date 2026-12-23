//! How a document arrives: from a request's head and body to a [`Document`].
//!
//! An intake runs within the request's deadline and its places in the limits, and dropping it undoes
//! it. It knows nothing of callers, conversion, or responses.

use std::borrow::Cow;

use http::{HeaderMap, header};
use reports_core::{ConversionError, ConversionErrorKind, PdfOptions, problem::Problem};
use serde_json::json;

use crate::{
    body::Upload,
    options,
    request::{self, ConvertBody, OptionsBody},
};

/// What to print and how, however it arrived.
#[derive(Debug)]
pub(crate) struct Document {
    pub(crate) html: String,
    pub(crate) options: PdfOptions,
}

/// The ways to send a document. The request's head picks one, before authentication.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Intake {
    /// No content type: refused, but only once the caller is known.
    Undeclared,
    /// `{"html": ..., "options": ...}`.
    Json(Charset),
}

impl Intake {
    /// `None` for a type the server does not take. `application/json` and `application/*+json` are JSON,
    /// in any letter case.
    pub(crate) fn of(headers: &HeaderMap) -> Option<Self> {
        let mut values = headers.get_all(header::CONTENT_TYPE).iter();
        let Some(first) = values.next() else {
            return Some(Self::Undeclared);
        };
        if values.next().is_some() {
            return None;
        }
        match first.as_bytes() {
            // What nearly every client sends.
            b"application/json" => return Some(Self::Json(Charset::Utf8)),
            b"" => return Some(Self::Undeclared),
            _ => {}
        }
        let text = first.to_str().ok()?;
        let mut parts = text.split(';').map(str::trim);
        let media_type = parts.next().unwrap_or_default().to_ascii_lowercase();
        let token = |byte: u8| byte.is_ascii_graphic() && !b"/,*".contains(&byte);
        let json = media_type
            .strip_prefix("application/")
            .is_some_and(|subtype| {
                subtype == "json" || (subtype.ends_with("+json") && subtype.bytes().all(token))
            });
        if !json {
            return None;
        }
        let charset = parts
            .filter_map(|parameter| parameter.split_once('='))
            .find(|(name, _)| name.trim().eq_ignore_ascii_case("charset"))
            .map_or("utf-8", |(_, value)| value.trim().trim_matches('"'));
        let charset = match charset.to_ascii_lowercase().as_str() {
            "utf-8" | "utf8" => Charset::Utf8,
            "utf-16" | "utf-16le" | "unicode" => Charset::Utf16Le,
            "utf-16be" => Charset::Utf16Be,
            "iso-8859-1" | "latin1" => Charset::Latin1,
            "us-ascii" | "ascii" => Charset::Ascii,
            _ => Charset::Unknown,
        };
        Some(Self::Json(charset))
    }

    pub(crate) async fn read(self, upload: Upload) -> Result<Document, Problem> {
        if upload.is_empty() {
            return Err(Problem::new(400));
        }
        match self {
            Self::Undeclared => Err(Problem::new(415)),
            Self::Json(charset) => {
                let bytes = upload.whole().await?;
                let json = charset.to_utf8(&bytes).ok_or(Problem::new(415))?;
                json_document(&json)
            }
        }
    }
}

fn json_document(json: &[u8]) -> Result<Document, Problem> {
    let request = request::parse(json).map_err(|error| {
        Problem::new(400)
            .title("One or more validation errors occurred.")
            .errors(json!({ (error.path): [error.message] }))
    })?;
    let ConvertBody { html, options } = request.ok_or(Problem::new(400))?;
    checked(html.unwrap_or_default(), options)
}

/// What every intake ends with: the rules that hold however the document arrived.
fn checked(html: String, options: Option<OptionsBody>) -> Result<Document, Problem> {
    let invalid = |message: String| {
        Problem::from(&ConversionError::new(
            ConversionErrorKind::InvalidRequest,
            message,
        ))
    };
    if html.trim_start().is_empty() {
        return Err(invalid("HTML content is required.".into()));
    }
    let options = options::map(options).map_err(invalid)?;
    Ok(Document { html, options })
}

/// The charsets .NET knows without extra code pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Charset {
    Utf8,
    Utf16Le,
    Utf16Be,
    Latin1,
    Ascii,
    Unknown,
}

impl Charset {
    /// The text as UTF-8, or `None` for an unknown charset.
    pub(crate) fn to_utf8(self, bytes: &[u8]) -> Option<Cow<'_, [u8]>> {
        let units = |read: fn([u8; 2]) -> u16| {
            let (pairs, rest) = bytes.as_chunks::<2>();
            let mut text: String = char::decode_utf16(pairs.iter().map(|&pair| read(pair)))
                .map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER))
                .collect();
            if !rest.is_empty() {
                text.push(char::REPLACEMENT_CHARACTER);
            }
            text
        };
        let text: String = match self {
            Self::Utf8 => return Some(Cow::Borrowed(bytes)),
            Self::Utf16Le => units(u16::from_le_bytes),
            Self::Utf16Be => units(u16::from_be_bytes),
            Self::Latin1 => bytes.iter().map(|&byte| char::from(byte)).collect(),
            Self::Ascii => bytes
                .iter()
                .map(|&byte| {
                    if byte.is_ascii() {
                        char::from(byte)
                    } else {
                        '?'
                    }
                })
                .collect(),
            Self::Unknown => return None,
        };
        Some(Cow::Owned(text.into_bytes()))
    }
}

#[cfg(test)]
mod tests {
    use http::HeaderValue;

    use super::*;

    /// Checked against the .NET server.
    #[test]
    fn content_types_are_judged_as_routing_and_binding_do() {
        let of = |value| {
            Intake::of(&HeaderMap::from_iter([(
                header::CONTENT_TYPE,
                HeaderValue::from_static(value),
            )]))
        };
        for value in [
            "application/json",
            "Application/JSON",
            "application/json;",
            "application/json; x",
            "application/problem+json",
            "application/vnd.a.b+json",
            "application/json;charset=\"utf-8\"",
        ] {
            assert_eq!(of(value), Some(Intake::Json(Charset::Utf8)), "{value}");
        }
        assert_eq!(
            of("application/json; charset=UTF-16"),
            Some(Intake::Json(Charset::Utf16Le))
        );
        assert_eq!(
            of("application/json; charset=bogus"),
            Some(Intake::Json(Charset::Unknown))
        );
        for value in [
            "text/plain",
            "text/json",
            "text/x+json",
            "application/jsonx",
            "application/*",
            "*/*",
            "application/json , text/plain",
            "text/plain;application/json",
            "garbage",
        ] {
            assert_eq!(of(value), None, "{value}");
        }
        assert_eq!(of(""), Some(Intake::Undeclared));
        assert_eq!(Intake::of(&HeaderMap::new()), Some(Intake::Undeclared));
    }

    #[test]
    fn known_charsets_become_utf8() {
        let utf16: Vec<u8> = "é😀".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let to = |charset: Charset, bytes| charset.to_utf8(bytes).map(Cow::into_owned);
        assert_eq!(to(Charset::Utf16Le, &utf16), Some("é😀".into()));
        assert_eq!(to(Charset::Latin1, b"\xe9"), Some("é".into()));
        assert_eq!(to(Charset::Ascii, b"a\xe9"), Some("a?".into()));
        assert_eq!(to(Charset::Unknown, b""), None);
    }
}
