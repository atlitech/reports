//! RFC 9457 problem details, in the shape the .NET server writes them.

use bytes::Bytes;
use http::{HeaderName, HeaderValue, Response, StatusCode, header};
use serde_json::{Map, Value};

use crate::{ConversionError, ConversionErrorKind};

pub const CLIENT_CLOSED_REQUEST: u16 = 499;

/// The request's trace ID in W3C `traceparent` form, which every problem repeats as `traceId`.
#[derive(Debug, Clone)]
pub struct TraceId(pub String);

pub const fn status_for(kind: ConversionErrorKind) -> u16 {
    match kind {
        ConversionErrorKind::InvalidRequest => 400,
        ConversionErrorKind::Unauthorized => 401,
        ConversionErrorKind::Forbidden => 403,
        ConversionErrorKind::PolicyDenied | ConversionErrorKind::SignalTimeout => 422,
        ConversionErrorKind::Busy | ConversionErrorKind::BrowserUnavailable => 503,
        ConversionErrorKind::Timeout => 504,
        ConversionErrorKind::Canceled => CLIENT_CLOSED_REQUEST,
        ConversionErrorKind::RenderFailed => 500,
    }
}

/// The kind the .NET client infers from a bare status.
pub const fn kind_for_status(status: u16) -> ConversionErrorKind {
    match status {
        401 => ConversionErrorKind::Unauthorized,
        403 => ConversionErrorKind::Forbidden,
        422 => ConversionErrorKind::SignalTimeout,
        408 | 504 => ConversionErrorKind::Timeout,
        429 => ConversionErrorKind::Busy,
        CLIENT_CLOSED_REQUEST => ConversionErrorKind::Canceled,
        502 | 503 => ConversionErrorKind::BrowserUnavailable,
        400..500 => ConversionErrorKind::InvalidRequest,
        _ => ConversionErrorKind::RenderFailed,
    }
}

pub const fn title_for(kind: ConversionErrorKind) -> &'static str {
    match kind {
        ConversionErrorKind::InvalidRequest => "The conversion request is invalid.",
        ConversionErrorKind::Unauthorized => "Authentication is required.",
        ConversionErrorKind::Forbidden => "The caller is not authorized.",
        ConversionErrorKind::PolicyDenied => "The document violates the rendering policy.",
        ConversionErrorKind::SignalTimeout => "The document did not signal that it was ready.",
        ConversionErrorKind::Busy => "The server is busy. Try again later.",
        ConversionErrorKind::BrowserUnavailable => {
            "The browser that renders documents is unavailable."
        }
        ConversionErrorKind::Timeout => "The conversion did not finish in time.",
        ConversionErrorKind::Canceled | ConversionErrorKind::RenderFailed => {
            "The document could not be converted."
        }
    }
}

const fn retry_after_for(kind: ConversionErrorKind) -> Option<u32> {
    match kind {
        ConversionErrorKind::Busy => Some(1),
        ConversionErrorKind::BrowserUnavailable => Some(5),
        _ => None,
    }
}

const fn type_for(status: u16) -> Option<&'static str> {
    Some(match status {
        400 => "https://tools.ietf.org/html/rfc9110#section-15.5.1",
        401 => "https://tools.ietf.org/html/rfc9110#section-15.5.2",
        403 => "https://tools.ietf.org/html/rfc9110#section-15.5.4",
        404 => "https://tools.ietf.org/html/rfc9110#section-15.5.5",
        405 => "https://tools.ietf.org/html/rfc9110#section-15.5.6",
        406 => "https://tools.ietf.org/html/rfc9110#section-15.5.7",
        408 => "https://tools.ietf.org/html/rfc9110#section-15.5.9",
        409 => "https://tools.ietf.org/html/rfc9110#section-15.5.10",
        412 => "https://tools.ietf.org/html/rfc9110#section-15.5.13",
        413 => "https://tools.ietf.org/html/rfc9110#section-15.5.14",
        415 => "https://tools.ietf.org/html/rfc9110#section-15.5.16",
        422 => "https://tools.ietf.org/html/rfc4918#section-11.2",
        426 => "https://tools.ietf.org/html/rfc9110#section-15.5.22",
        // 429 has none: ASP.NET Core knows no link for it.
        500 => "https://tools.ietf.org/html/rfc9110#section-15.6.1",
        502 => "https://tools.ietf.org/html/rfc9110#section-15.6.3",
        503 => "https://tools.ietf.org/html/rfc9110#section-15.6.4",
        504 => "https://tools.ietf.org/html/rfc9110#section-15.6.5",
        _ => return None,
    })
}

fn default_detail(status: u16) -> Option<&'static str> {
    match status {
        401 => Some("Valid conversion service credentials are required."),
        403 => Some("The caller is not authorized for this operation."),
        400 => Some(
            "The request body is not a conversion request. Send a JSON object with an html string and, optionally, options.",
        ),
        413 => Some("The request body is larger than the server accepts."),
        415 => Some("The request body must be JSON, sent with Content-Type: application/json."),
        _ => None,
    }
}

/// Why a request failed, as the client will read it. Unset members get the values the .NET server's
/// `ConversionProblems.Customize` gives them. The trace ID joins at the HTTP edge.
#[derive(Debug, Clone)]
pub struct Problem {
    pub status: u16,
    title: Option<&'static str>,
    detail: Option<String>,
    kind: Option<ConversionErrorKind>,
    errors: Option<Value>,
    headers: Vec<(HeaderName, HeaderValue)>,
}

impl Problem {
    pub const fn new(status: u16) -> Self {
        Self {
            status,
            title: None,
            detail: None,
            kind: None,
            errors: None,
            headers: Vec::new(),
        }
    }

    #[must_use]
    pub const fn title(mut self, title: &'static str) -> Self {
        self.title = Some(title);
        self
    }

    #[must_use]
    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    #[must_use]
    pub const fn kind(mut self, kind: ConversionErrorKind) -> Self {
        self.kind = Some(kind);
        self
    }

    #[must_use]
    pub fn retry_after(self, seconds: u32) -> Self {
        self.header(header::RETRY_AFTER, seconds.into())
    }

    /// A header of the response.
    #[must_use]
    pub fn header(mut self, name: HeaderName, value: HeaderValue) -> Self {
        self.headers.push((name, value));
        self
    }

    /// The `errors` member of a validation problem.
    #[must_use]
    pub fn errors(mut self, errors: Value) -> Self {
        self.errors = Some(errors);
        self
    }

    /// A canceled request gets no body: its client is gone.
    pub fn into_response(self, trace: &TraceId) -> Response<Bytes> {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        if self.status == CLIENT_CLOSED_REQUEST {
            let mut response = Response::new(Bytes::new());
            *response.status_mut() = status;
            return response;
        }
        let mut body = Map::new();
        if let Some(uri) = type_for(self.status) {
            body.insert("type".into(), uri.into());
        }
        let title = self.title.or_else(|| {
            status
                .canonical_reason()
                .map(|r| reason_phrase(self.status, r))
        });
        if let Some(title) = title {
            body.insert("title".into(), title.into());
        }
        body.insert("status".into(), self.status.into());
        let detail = self
            .detail
            .or_else(|| default_detail(self.status).map(str::to_owned));
        if let Some(detail) = detail {
            body.insert("detail".into(), detail.into());
        }
        if let Some(errors) = self.errors {
            body.insert("errors".into(), errors);
        }
        let kind = self.kind.unwrap_or_else(|| kind_for_status(self.status));
        body.insert("kind".into(), kind.as_str().into());
        body.insert("traceId".into(), trace.0.as_str().into());

        let mut response = Response::new(Bytes::from(Value::Object(body).to_string()));
        *response.status_mut() = status;
        response.headers_mut().extend(self.headers);
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/problem+json"),
        );
        response
    }
}

/// ASP.NET Core's phrase where it differs from the `http` crate's.
fn reason_phrase(status: u16, canonical: &'static str) -> &'static str {
    match status {
        413 => "Content Too Large",
        422 => "Unprocessable Entity",
        _ => canonical,
    }
}

impl From<&ConversionError> for Problem {
    fn from(error: &ConversionError) -> Self {
        let problem = Self::new(status_for(error.kind))
            .title(title_for(error.kind))
            .detail(&*error.message)
            .kind(error.kind);
        match error.retry_after.or(retry_after_for(error.kind)) {
            Some(seconds) => problem.retry_after(seconds),
            None => problem,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn respond(problem: impl Into<Problem>) -> Response<Bytes> {
        problem.into().into_response(&TraceId("00-a-b-00".into()))
    }

    fn json(response: &Response<Bytes>) -> Value {
        serde_json::from_slice(response.body()).unwrap()
    }

    #[test]
    fn a_busy_error_matches_the_dotnet_problem() {
        let error = ConversionError::new(ConversionErrorKind::Busy, "Full.");
        let response = respond(&error);
        assert_eq!(response.status(), 503);
        assert_eq!(response.headers()["retry-after"], "1");
        assert_eq!(
            response.headers()["content-type"],
            "application/problem+json"
        );
        assert_eq!(
            json(&response),
            serde_json::json!({
                "type": "https://tools.ietf.org/html/rfc9110#section-15.6.4",
                "title": "The server is busy. Try again later.",
                "status": 503, "detail": "Full.", "kind": "Busy", "traceId": "00-a-b-00"
            })
        );
    }

    #[test]
    fn a_bare_status_gets_the_kind_the_client_infers() {
        let body = json(&respond(Problem::new(404)));
        assert_eq!(body["kind"], "InvalidRequest");
        assert_eq!(body["title"], "Not Found");
        assert!(body.get("detail").is_none());
        let body = json(&respond(Problem::new(413)));
        assert_eq!(body["title"], "Content Too Large");
    }

    #[test]
    fn a_canceled_conversion_has_no_body() {
        let error = ConversionError::new(ConversionErrorKind::Canceled, "gone");
        let response = respond(&error);
        assert_eq!(response.status().as_u16(), 499);
        assert!(response.body().is_empty());
    }
}
