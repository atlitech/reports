//! Reading answers that a compromised renderer, or anything in between, may have written.

use std::fmt;

use bytes::{Bytes, BytesMut};
use http::{HeaderMap, header};
use serde::{Deserialize, Deserializer, de};
use serde_json::value::RawValue;

use crate::http_client::{HttpError, HttpResponse};

/// The most of an error or control answer that is read.
pub const MAX_BODY_BYTES: usize = 16 * 1024;

/// The body, or `None` when it is longer than `max` bytes.
pub async fn read_capped(
    response: &mut HttpResponse,
    max: usize,
) -> Result<Option<Bytes>, HttpError> {
    if response
        .content_length()
        .is_some_and(|length| length > max as u64)
    {
        return Ok(None);
    }
    let mut body = BytesMut::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > max {
            return Ok(None);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Some(body.freeze()))
}

/// Whether the one `Content-Type` header names `expected`, whatever its parameters.
pub fn is_media_type(headers: &HeaderMap, expected: &str) -> bool {
    media_type(headers).is_some_and(|found| found.eq_ignore_ascii_case(expected))
}

/// The media type, or `None` when it is missing, repeated, or malformed.
pub fn media_type(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(header::CONTENT_TYPE).iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    let essence = value.split(';').next()?.trim();
    let valid = essence.contains('/') && !essence.contains([' ', '\t', ',']);
    valid.then_some(essence)
}

/// A member whose text is not valid: a lone surrogate escape or invalid UTF-8.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidText;

/// A JSON object whose member names and strings are decoded only when asked for, so that one with
/// invalid text does not hide the others.
#[derive(Debug)]
pub struct JsonObject {
    members: Vec<(Box<RawValue>, Box<RawValue>)>,
    /// Whether invalid UTF-8 was replaced with U+FFFD, which then marks text as invalid.
    repaired: bool,
}

impl JsonObject {
    /// The object, or `None` when the body is anything else.
    pub fn parse(body: &[u8]) -> Option<Self> {
        struct Members(Vec<(Box<RawValue>, Box<RawValue>)>);
        impl<'de> Deserialize<'de> for Members {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct Visitor;
                impl<'de> de::Visitor<'de> for Visitor {
                    type Value = Members;

                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                        f.write_str("a JSON object")
                    }

                    fn visit_map<A: de::MapAccess<'de>>(
                        self,
                        mut map: A,
                    ) -> Result<Members, A::Error> {
                        let mut members = Vec::new();
                        while let Some(member) = map.next_entry()? {
                            members.push(member);
                        }
                        Ok(Members(members))
                    }
                }
                deserializer.deserialize_map(Visitor)
            }
        }

        let text = String::from_utf8_lossy(body);
        let Members(members) = serde_json::from_str(&text).ok()?;
        Some(Self {
            members,
            repaired: matches!(text, std::borrow::Cow::Owned(_)),
        })
    }

    /// The string member `name`; `None` when it is missing or not a string.
    ///
    /// The last of a repeated member counts. An escaped name that could be `name` but is not valid
    /// text makes the whole lookup invalid, as `JsonElement.TryGetProperty` does.
    pub fn string(&self, name: &str) -> Result<Option<String>, InvalidText> {
        for (key, value) in self.members.iter().rev() {
            let raw = &key.get()[1..key.get().len() - 1];
            let found = match raw.find('\\') {
                None => raw == name,
                Some(escape) if name.as_bytes().starts_with(&raw.as_bytes()[..escape]) => {
                    self.decode(key)? == name
                }
                Some(_) => false,
            };
            if found {
                return if value.get().starts_with('"') {
                    self.decode(value).map(Some)
                } else {
                    Ok(None)
                };
            }
        }
        Ok(None)
    }

    fn decode(&self, raw: &RawValue) -> Result<String, InvalidText> {
        let text: String = serde_json::from_str(raw.get()).map_err(|_| InvalidText)?;
        if self.repaired && text.contains(char::REPLACEMENT_CHARACTER) {
            return Err(InvalidText);
        }
        Ok(text)
    }
}

/// `text` without control or formatting characters (which could rewrite a terminal or reorder text
/// in a log viewer), trimmed and cut to `max` UTF-16 units, or `None` when nothing is left.
pub fn sanitize(text: &str, max: usize) -> Option<String> {
    let mut sanitized = String::new();
    let mut units = 0;
    for c in text.chars() {
        if c.is_control() || is_format(c) || (sanitized.is_empty() && c.is_whitespace()) {
            continue;
        }
        units += c.len_utf16();
        if units > max {
            break;
        }
        sanitized.push(c);
    }
    sanitized.truncate(sanitized.trim_end().len());
    (!sanitized.is_empty()).then_some(sanitized)
}

/// Unicode's general category Cf.
const fn is_format(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{600}'..='\u{605}'
            | '\u{61c}'
            | '\u{6dd}'
            | '\u{70f}'
            | '\u{890}'..='\u{891}'
            | '\u{8e2}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{110bd}'
            | '\u{110cd}'
            | '\u{13430}'..='\u{1343f}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0001}'
            | '\u{e0020}'..='\u{e007f}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn string(json: &[u8], name: &str) -> Result<Option<String>, InvalidText> {
        JsonObject::parse(json).unwrap().string(name)
    }

    #[test]
    fn only_a_complete_json_object_parses() {
        assert!(JsonObject::parse(br#" {"a":[{"b":1}],"c":null} "#).is_some());
        for body in [
            &b""[..],
            b"not json",
            b"[1]",
            b"\"kind\"",
            b"{",
            b"{} {}",
            b"{\"a\":\"line\nbreak\"}",
            b"\xff{}",
        ] {
            assert!(JsonObject::parse(body).is_none(), "{body:?}");
        }
    }

    #[test]
    fn members_decode_one_by_one() {
        let json = br#"{"kind":"Policy\u0044enied","detail":"bad \uD800 here","n":7}"#;
        assert_eq!(string(json, "kind"), Ok(Some("PolicyDenied".into())));
        assert_eq!(string(json, "detail"), Err(InvalidText));
        assert_eq!(string(json, "n"), Ok(None));
        assert_eq!(string(json, "other"), Ok(None));
        assert_eq!(
            string(br#"{"a":"1","\u0061":"2"}"#, "a"),
            Ok(Some("2".into()))
        );
    }

    #[test]
    fn invalid_utf8_spoils_only_its_own_member() {
        let json = b"{\"kind\":\"Busy\",\"detail\":\"bad \xff\xed\xa0\x80 here\"}";
        assert_eq!(string(json, "kind"), Ok(Some("Busy".into())));
        assert_eq!(string(json, "detail"), Err(InvalidText));
        let valid = "{\"detail\":\"\u{fffd}\"}";
        assert_eq!(
            string(valid.as_bytes(), "detail"),
            Ok(Some("\u{fffd}".into()))
        );
    }

    #[test]
    fn an_undecodable_name_matters_only_where_the_lookup_passes_it() {
        let before = br#"{"\uD800":1,"kind":"Busy"}"#;
        assert_eq!(string(before, "kind"), Ok(Some("Busy".into())));
        let after = br#"{"kind":"Busy","\uD800":1}"#;
        assert_eq!(string(after, "kind"), Err(InvalidText));
        // It cannot be the name looked for.
        let other = br#"{"kind":"Busy","x\uD800":1}"#;
        assert_eq!(string(other, "kind"), Ok(Some("Busy".into())));
    }

    #[test]
    fn text_is_stripped_trimmed_and_cut() {
        assert_eq!(
            sanitize("  Bad\0 option\u{1b}[31m\u{202e}evil\r\n", 512).unwrap(),
            "Bad option[31mevil"
        );
        assert_eq!(sanitize(" \u{200b}\u{e0041}\n ", 512), None);
        assert_eq!(sanitize(&"x".repeat(600), 512).unwrap().len(), 512);
        // Never half a surrogate pair.
        let pair = format!("{}\u{1f600}", "x".repeat(511));
        assert_eq!(sanitize(&pair, 512).unwrap(), "x".repeat(511));
        assert_eq!(sanitize("a   b", 3).unwrap(), "a");
    }

    #[test]
    fn a_media_type_is_single_and_well_formed() {
        let check = |values: &[&str]| {
            let mut headers = HeaderMap::new();
            for value in values {
                headers.append(header::CONTENT_TYPE, value.parse().unwrap());
            }
            is_media_type(&headers, "application/pdf")
        };
        assert!(check(&["application/pdf"]));
        assert!(check(&["APPLICATION/PDF ; a=b"]));
        for values in [
            &[][..],
            &["text/html"],
            &["application/pdf junk"],
            &["application/pdf, application/pdf"],
            &["application/pdf", "application/pdf"],
        ] {
            assert!(!check(values), "{values:?}");
        }
    }
}
