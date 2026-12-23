//! Error responses, and the trace ID each one carries.

use std::fmt::Write as _;

use axum::{body::Body, response::Response};
use http::{Extensions, HeaderMap, HeaderValue, header, request::Parts};
use reports_core::{
    ConversionError, ConversionErrorKind,
    problem::{Problem, TraceId},
};

/// The request's trace ID in `traceparent` form: the tracer's span when traces are exported, else
/// a new span in the caller's trace, or in a trace of its own.
pub(crate) fn trace_id(extensions: &Extensions, headers: &HeaderMap) -> TraceId {
    if let Some(trace) = extensions.get::<TraceId>() {
        return trace.clone();
    }
    let mut random = [0_u8; 24];
    // The IDs only correlate logs. Without entropy they are zeros, which is no reason to fail.
    let _ = getrandom::fill(&mut random);
    let mut id = String::with_capacity(55);
    id.push_str("00-");
    let parent = headers
        .get("traceparent")
        .and_then(|value| value.to_str().ok())
        .and_then(parse_traceparent);
    if let Some((trace, _)) = parent {
        id.push_str(trace);
    } else {
        push_hex(&mut id, &random[..16]);
    }
    id.push('-');
    push_hex(&mut id, &random[16..]);
    id.push('-');
    // 02 marks a random trace ID, and that nothing recorded the trace.
    id.push_str(parent.map_or("02", |(_, flags)| flags));
    TraceId(id)
}

fn push_hex(text: &mut String, bytes: &[u8]) {
    for byte in bytes {
        // Writing to a String cannot fail.
        let _ = write!(text, "{byte:02x}");
    }
}

/// The trace ID and flags of a valid W3C `traceparent`.
fn parse_traceparent(value: &str) -> Option<(&str, &str)> {
    let hex = |text: &str| {
        text.bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    };
    let mut parts = value.splitn(5, '-');
    let (version, trace, span, flags) =
        (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    let valid = version.len() == 2
        && trace.len() == 32
        && span.len() == 16
        && flags.len() == 2
        && [version, trace, span, flags].into_iter().all(hex)
        && version != "ff"
        && (version != "00" || parts.next().is_none())
        && trace.bytes().any(|byte| byte != b'0')
        && span.bytes().any(|byte| byte != b'0');
    valid.then_some((trace, flags))
}

/// The response to the request with this head. Only here does a problem get its trace ID.
pub(crate) fn respond(problem: Problem, request: &Parts) -> Response {
    let trace = trace_id(&request.extensions, &request.headers);
    problem.into_response(&trace).map(Body::from)
}

pub(crate) fn method_not_allowed(allowed: &'static str) -> Problem {
    Problem::new(405).header(header::ALLOW, HeaderValue::from_static(allowed))
}

/// The request's deadline passed.
pub(crate) fn late() -> Problem {
    Problem::from(&ConversionError::new(
        ConversionErrorKind::Timeout,
        "The request exceeded the caller's time limit.",
    ))
}

/// A bug: no details, and nothing a cache may keep.
pub(crate) fn internal_error() -> Problem {
    Problem::new(500)
        .header(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-cache,no-store"),
        )
        .header(header::EXPIRES, HeaderValue::from_static("-1"))
        .header(header::PRAGMA, HeaderValue::from_static("no-cache"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn traced(parent: Option<&'static str>) -> String {
        let mut headers = HeaderMap::new();
        if let Some(parent) = parent {
            headers.insert("traceparent", HeaderValue::from_static(parent));
        }
        trace_id(&Extensions::new(), &headers).0
    }

    /// Checked against the .NET server.
    #[test]
    fn a_valid_traceparent_is_continued_and_any_other_replaced() {
        const TRACE: &str = "0af7651916cd43dd8448eb211c80319c";
        for (parent, flags) in [
            (
                "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
                "01",
            ),
            (
                "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-00",
                "00",
            ),
            (
                "01-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01-ext",
                "01",
            ),
        ] {
            let id = traced(Some(parent));
            assert!(
                id.starts_with(&format!("00-{TRACE}-")) && id.ends_with(flags),
                "{id}"
            );
            assert!(!id.contains("b7ad6b7169203331"), "the span is new: {id}");
        }
        for parent in [
            None,
            Some("zz"),
            Some("00-00000000000000000000000000000000-b7ad6b7169203331-01"),
            Some("00-0AF7651916CD43DD8448EB211C80319C-b7ad6b7169203331-01"),
            Some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01-ext"),
        ] {
            let id = traced(parent);
            assert!(
                !id.contains(TRACE) && id.ends_with("-02") && id.len() == 55,
                "{id}"
            );
        }
    }
}
