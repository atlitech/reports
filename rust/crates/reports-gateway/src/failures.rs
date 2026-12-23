use reports_core::ConversionErrorKind;
use reports_hosting::{
    http_client::HttpResponse,
    untrusted::{self, JsonObject, MAX_BODY_BYTES},
};

/// The longest renderer detail passed on to the caller, in UTF-16 units.
const MAX_DETAIL_LENGTH: usize = 512;

/// A renderer's error response, as far as the gateway reads it. It may come from a compromised
/// renderer, so a body that is too long, not a JSON object, or invalid text counts as missing.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RendererFailure {
    pub(crate) status: u16,
    /// Whether the body was declared `application/problem+json`.
    pub(crate) is_problem: bool,
    /// The kind a problem names, other than `Canceled`, which only the caller's own cancellation
    /// produces.
    pub(crate) kind: Option<ConversionErrorKind>,
    /// The problem's `detail`, sanitized.
    pub(crate) detail: Option<String>,
    pub(crate) proxy: Option<ProxyAnswer>,
}

/// The Azure Container Apps Sandboxes proxy's own answers. They are plain JSON, and the renderer's
/// own errors are problem details, so the two cannot be confused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProxyAnswer {
    /// `403 {"error":"Sandbox is not running"}`: suspended, or disabled by the operator. The gateway
    /// fails at once and never replaces it, which preserves the operator's kill switch.
    SandboxNotRunning,
    /// `404 {"error":"Not found"}`: no sandbox or port at the record's URL.
    SandboxNotFound,
    /// `403` with the `errorCode` `IpAccessDenied`: the port's allow-list does not admit the
    /// gateway's address.
    AddressDenied,
}

impl RendererFailure {
    pub(crate) async fn read(mut response: HttpResponse) -> Self {
        let status = response.status().as_u16();
        let is_problem = untrusted::is_media_type(response.headers(), "application/problem+json");
        // A body that breaks off is as good as none: the status then decides alone.
        let body = untrusted::read_capped(&mut response, MAX_BODY_BYTES).await;
        Self::parse(status, is_problem, body.ok().flatten().as_deref())
    }

    fn parse(status: u16, is_problem: bool, body: Option<&[u8]>) -> Self {
        let body = body.and_then(JsonObject::parse);
        let member = |name| body.as_ref()?.string(name).ok().flatten();
        let mut failure = Self {
            status,
            is_problem,
            kind: None,
            detail: None,
            proxy: None,
        };
        if is_problem {
            failure.kind = member("kind")
                .and_then(|name| ConversionErrorKind::from_name(&name))
                .filter(|&kind| kind != ConversionErrorKind::Canceled);
            failure.detail =
                member("detail").and_then(|detail| untrusted::sanitize(&detail, MAX_DETAIL_LENGTH));
        } else {
            let is = |name, expected: &str| member(name).as_deref() == Some(expected);
            failure.proxy = match status {
                403 if is("error", "Sandbox is not running") => {
                    Some(ProxyAnswer::SandboxNotRunning)
                }
                403 if is("errorCode", "IpAccessDenied") => Some(ProxyAnswer::AddressDenied),
                404 if is("error", "Not found") => Some(ProxyAnswer::SandboxNotFound),
                _ => None,
            };
        }
        failure
    }

    /// The renderer had no room for the conversion: its per-caller limit (`429`) or its own capacity
    /// (`503` with the kind `Busy`).
    pub(crate) fn is_busy(&self) -> bool {
        self.status == 429 || (self.status == 503 && self.kind == Some(ConversionErrorKind::Busy))
    }
}
