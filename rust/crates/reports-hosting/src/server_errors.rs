//! What a reports server's error response means, as `Atli.Reports.Client` reads it. The gateway
//! itself trusts a renderer less than this; see its `failures` module.

use reports_core::{ConversionError, ConversionErrorKind, problem::kind_for_status};

use crate::untrusted::JsonObject;

/// The most of an error body worth reading to find its problem details.
pub const MAX_PROBLEM_BYTES: usize = 64 * 1024;

/// Maps an error response. The problem's `kind` names the error exactly (which tells `Busy` from
/// `BrowserUnavailable`, both `503`); without it, as from a proxy, the status decides. `body` is
/// `None` when it could not be read or was over [`MAX_PROBLEM_BYTES`].
pub fn from_response(
    status: u16,
    reason: Option<&str>,
    media_type: Option<&str>,
    body: Option<&[u8]>,
) -> ConversionError {
    let is_json = media_type.is_some_and(|m| m.to_ascii_lowercase().ends_with("json"));
    let problem = body.filter(|_| is_json).and_then(JsonObject::parse);
    let member = |name| problem.as_ref()?.string(name).ok().flatten();
    // Only the caller's own cancellation cancels, so no server sends that kind.
    let kind = member("kind")
        .and_then(|name| ConversionErrorKind::from_name(&name))
        .filter(|&kind| kind != ConversionErrorKind::Canceled)
        .unwrap_or_else(|| kind_for_status(status));
    let detail = member("detail")
        .or_else(|| member("title"))
        .or_else(|| reason.map(str::to_owned))
        .filter(|detail| !detail.trim().is_empty());
    ConversionError::new(
        kind,
        match detail {
            Some(detail) => format!("The reports server answered {status}: {detail}"),
            None => format!("The reports server answered {status}."),
        },
    )
}

/// A `200` that is not a PDF, so the endpoint is probably not a reports server.
pub fn not_a_pdf(status: u16, media_type: Option<&str>) -> ConversionError {
    ConversionError::new(
        ConversionErrorKind::RenderFailed,
        format!(
            "The reports server answered {status} with '{}' instead of a PDF. Check that the endpoint is a reports server.",
            media_type.unwrap_or("no content type")
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ConversionErrorKind as Kind;

    fn problem(status: u16, body: &str) -> ConversionError {
        from_response(
            status,
            Some("Reason"),
            Some("application/problem+json"),
            Some(body.as_bytes()),
        )
    }

    #[test]
    fn server_problems_map_to_the_kind_they_name() {
        for (status, kind) in [
            (400, Kind::InvalidRequest),
            (401, Kind::Unauthorized),
            (403, Kind::Forbidden),
            (422, Kind::PolicyDenied),
            (422, Kind::SignalTimeout),
            (503, Kind::Busy),
            (503, Kind::BrowserUnavailable),
            (504, Kind::Timeout),
            (500, Kind::RenderFailed),
        ] {
            let error = problem(
                status,
                &format!(r#"{{"kind":"{kind}","detail":"It failed."}}"#),
            );
            assert_eq!(error.kind, kind);
            assert_eq!(
                error.message,
                format!("The reports server answered {status}: It failed.")
            );
        }
    }

    #[test]
    fn without_a_problem_kind_the_status_decides() {
        for (status, kind) in [
            (400, Kind::InvalidRequest),
            (401, Kind::Unauthorized),
            (403, Kind::Forbidden),
            (404, Kind::InvalidRequest),
            (408, Kind::Timeout),
            (413, Kind::InvalidRequest),
            (422, Kind::SignalTimeout),
            (429, Kind::Busy),
            (499, Kind::Canceled),
            (500, Kind::RenderFailed),
            (502, Kind::BrowserUnavailable),
            (503, Kind::BrowserUnavailable),
            (504, Kind::Timeout),
            (204, Kind::RenderFailed),
        ] {
            let error = from_response(status, None, Some("text/html"), Some(b"<html>"));
            assert_eq!(error.kind, kind, "{status}");
            assert_eq!(
                error.message,
                format!("The reports server answered {status}.")
            );
        }
    }

    #[test]
    fn a_kind_the_server_never_sends_leaves_the_status_to_decide() {
        for kind in ["Canceled", "42", "NotAKind", "Busy, Timeout", "\\uD800"] {
            let error = problem(500, &format!(r#"{{"kind":"{kind}","title":"T"}}"#));
            assert_eq!(error.kind, Kind::RenderFailed);
            assert_eq!(error.message, "The reports server answered 500: T");
        }
        assert_eq!(
            problem(500, "not json").message,
            "The reports server answered 500: Reason"
        );
    }

    #[test]
    fn a_200_that_is_not_a_pdf_names_its_type() {
        let error = not_a_pdf(200, Some("text/html"));
        assert_eq!(error.kind, Kind::RenderFailed);
        assert!(error.message.contains("'text/html'"));
        assert!(not_a_pdf(200, None).message.contains("'no content type'"));
    }
}
