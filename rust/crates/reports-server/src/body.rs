//! Request bodies: their content type, their size, and their pace.

use std::borrow::Cow;

use axum::body::Body;
use bytes::Bytes;
use futures_util::future::poll_fn;
use http::{HeaderMap, header};
use http_body::Body as _;
use tokio::time::Instant;

use crate::settings::DataRate;

/// The largest buffer set aside for a body before it arrives.
const MAX_INITIAL_CAPACITY: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContentType {
    Missing,
    Json(Charset),
    Other,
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

impl ContentType {
    /// `application/json` and `application/*+json` are JSON, in any letter case.
    pub(crate) fn of(headers: &HeaderMap) -> Self {
        let mut values = headers.get_all(header::CONTENT_TYPE).iter();
        let Some(first) = values.next() else {
            return Self::Missing;
        };
        if values.next().is_some() {
            return Self::Other;
        }
        match first.as_bytes() {
            // What nearly every client sends.
            b"application/json" => return Self::Json(Charset::Utf8),
            b"" => return Self::Missing,
            _ => {}
        }
        let Ok(text) = first.to_str() else {
            return Self::Other;
        };
        let mut parts = text.split(';').map(str::trim);
        let media_type = parts.next().unwrap_or_default().to_ascii_lowercase();
        let token = |byte: u8| byte.is_ascii_graphic() && !b"/,*".contains(&byte);
        let json = media_type
            .strip_prefix("application/")
            .is_some_and(|subtype| {
                subtype == "json" || (subtype.ends_with("+json") && subtype.bytes().all(token))
            });
        if !json {
            return Self::Other;
        }
        let charset = parts
            .filter_map(|parameter| parameter.split_once('='))
            .find(|(name, _)| name.trim().eq_ignore_ascii_case("charset"))
            .map_or("utf-8", |(_, value)| value.trim().trim_matches('"'));
        Self::Json(match charset.to_ascii_lowercase().as_str() {
            "utf-8" | "utf8" => Charset::Utf8,
            "utf-16" | "utf-16le" | "unicode" => Charset::Utf16Le,
            "utf-16be" => Charset::Utf16Be,
            "iso-8859-1" | "latin1" => Charset::Latin1,
            "us-ascii" | "ascii" => Charset::Ascii,
            _ => Charset::Unknown,
        })
    }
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

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReadError {
    TooLarge,
    TooSlow,
    /// The transfer encoding is broken.
    Malformed,
    Disconnected,
}

/// Reads a whole body of at most `limit` bytes.
pub(crate) async fn read(
    mut body: Body,
    limit: u64,
    rate: Option<DataRate>,
) -> Result<Bytes, ReadError> {
    let started = Instant::now();
    let mut pace = rate.map(|rate| (rate, started + rate.grace_period));
    let hint = body.size_hint().lower().min(MAX_INITIAL_CAPACITY);
    let mut whole = Vec::new();
    let mut length = 0_u64;
    loop {
        let next = poll_fn(|cx| std::pin::Pin::new(&mut body).poll_frame(cx));
        let frame = match pace {
            None => next.await,
            Some((_, deadline)) => tokio::time::timeout_at(deadline, next)
                .await
                .map_err(|_| ReadError::TooSlow)?,
        };
        let Some(frame) = frame else {
            return Ok(whole.into());
        };
        let frame = frame.map_err(|error| classify(&error))?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        length += data.len() as u64;
        if length > limit {
            return Err(ReadError::TooLarge);
        }
        // Most bodies arrive in one piece, which needs no copy.
        if whole.is_empty() && body.is_end_stream() {
            return Ok(data);
        }
        if whole.is_empty() {
            whole.reserve(usize::try_from(hint).unwrap_or(0).max(data.len()));
        }
        whole.extend_from_slice(&data);
        if let Some((rate, deadline)) = &mut pace {
            #[allow(clippy::cast_precision_loss)] // A pace, not an account.
            let allowed = length as f64 / rate.bytes_per_second;
            let allowed = std::time::Duration::from_secs_f64(allowed.min(1e9));
            *deadline = started + allowed.max(rate.grace_period);
        }
    }
}

fn classify(error: &axum::Error) -> ReadError {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(error) = source {
        if let Some(error) = error.downcast_ref::<hyper::Error>()
            && (error.is_incomplete_message() || error.is_closed() || error.is_canceled())
        {
            return ReadError::Disconnected;
        }
        if let Some(error) = error.downcast_ref::<std::io::Error>() {
            use std::io::ErrorKind::{
                BrokenPipe, ConnectionAborted, ConnectionReset, UnexpectedEof,
            };
            return match error.kind() {
                BrokenPipe | ConnectionAborted | ConnectionReset | UnexpectedEof => {
                    ReadError::Disconnected
                }
                _ => ReadError::Malformed,
            };
        }
        source = error.source();
    }
    ReadError::Malformed
}

#[cfg(test)]
mod tests {
    use http::HeaderValue;

    use super::*;

    /// Checked against the .NET server.
    #[test]
    fn content_types_are_judged_as_routing_and_binding_do() {
        let of = |value| {
            ContentType::of(&HeaderMap::from_iter([(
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
            assert_eq!(of(value), ContentType::Json(Charset::Utf8), "{value}");
        }
        assert_eq!(
            of("application/json; charset=UTF-16"),
            ContentType::Json(Charset::Utf16Le)
        );
        assert_eq!(
            of("application/json; charset=bogus"),
            ContentType::Json(Charset::Unknown)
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
            assert_eq!(of(value), ContentType::Other, "{value}");
        }
        assert_eq!(of(""), ContentType::Missing);
        assert_eq!(ContentType::of(&HeaderMap::new()), ContentType::Missing);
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

    #[tokio::test]
    async fn bodies_in_pieces_are_joined_up_to_the_limit() {
        let body = |sizes: &[usize]| {
            let chunks: Vec<_> = sizes
                .iter()
                .map(|&size| Ok::<_, std::convert::Infallible>(Bytes::from(vec![b'x'; size])))
                .collect();
            Body::from_stream(futures_util::stream::iter(chunks))
        };
        assert_eq!(read(body(&[3, 4]), 7, None).await.unwrap().len(), 7);
        assert_eq!(read(body(&[3, 5]), 7, None).await, Err(ReadError::TooLarge));
        assert_eq!(read(Body::from("abc"), 3, None).await.unwrap(), "abc");
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_that_stalls_is_too_slow() {
        let body =
            Body::from_stream(futures_util::stream::pending::<Result<Bytes, std::io::Error>>());
        let rate = DataRate {
            bytes_per_second: 240.0,
            grace_period: std::time::Duration::from_secs(5),
        };
        let started = Instant::now();
        assert_eq!(read(body, 10, Some(rate)).await, Err(ReadError::TooSlow));
        assert_eq!(started.elapsed().as_secs(), 5);
    }
}
