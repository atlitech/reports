//! The gateway's client of the provisioning service (`atli-reports-provisioner serve`):
//! `PUT /tenants/{tenantId}/renderer` ensures a tenant has a renderer and a record, and `DELETE`
//! deletes them. Failures are problem details whose `kind` is a [`ProvisioningProblemKind`].

use std::{
    fmt,
    time::{Duration, SystemTime},
};

use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use http_body_util::Empty;
use reports_core::BoxFuture;
use serde::Deserialize;
use url::Url;

use crate::{
    Secret, address,
    http_client::{HttpClients, HttpResponse, HttpSettings},
    tenant_id,
    untrusted::{self, JsonObject, MAX_BODY_BYTES},
};

/// The header of the gateway's credential, `<id>.<secret>`, as the server's API keys.
pub const API_KEY_HEADER: HeaderName = HeaderName::from_static("x-reports-api-key");

/// How much of the service's `detail` an error message carries, in UTF-16 units.
const MAX_DETAIL_LENGTH: usize = 300;

const REDACTED: &str = "[redacted]";

/// The `kind` of the service's problem details.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProvisioningProblemKind {
    /// A tenant ID that is not one, or a route the service does not have.
    InvalidRequest,
    /// No credential, or not one of the gateway's.
    Unauthorized,
    /// The tenant is under none of the prefixes the service manages.
    NotAllowed,
    /// The tenant's prefix already has its most renderers.
    QuotaExceeded,
    /// The service creates no more renderers per minute.
    RateLimited,
    /// The operator disabled the tenant's renderer, so the service neither deletes nor replaces it.
    Disabled,
    /// The renderer could not be created now.
    Failed,
}

impl ProvisioningProblemKind {
    const ALL: [Self; 7] = [
        Self::InvalidRequest,
        Self::Unauthorized,
        Self::NotAllowed,
        Self::QuotaExceeded,
        Self::RateLimited,
        Self::Disabled,
        Self::Failed,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "InvalidRequest",
            Self::Unauthorized => "Unauthorized",
            Self::NotAllowed => "NotAllowed",
            Self::QuotaExceeded => "QuotaExceeded",
            Self::RateLimited => "RateLimited",
            Self::Disabled => "Disabled",
            Self::Failed => "Failed",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == name)
    }
}

impl fmt::Display for ProvisioningProblemKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A refusal or failure of the service, or of reaching it. The message never holds the credential.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ProvisioningError {
    pub message: String,
    /// `None` when there was no problem details answer.
    pub kind: Option<ProvisioningProblemKind>,
    /// `None` when there was no answer.
    pub status: Option<u16>,
    pub retry_after: Option<Duration>,
}

impl ProvisioningError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: None,
            status: None,
            retry_after: None,
        }
    }
}

pub trait ProvisioningClient: Send + Sync + 'static {
    /// Ensures the tenant has a ready renderer and record; whether this call created them.
    fn ensure_renderer<'a>(
        &'a self,
        tenant_id: &'a str,
    ) -> BoxFuture<'a, Result<bool, ProvisioningError>>;

    /// Deletes the tenant's renderer and record; succeeds when there are none.
    fn delete_renderer<'a>(
        &'a self,
        tenant_id: &'a str,
    ) -> BoxFuture<'a, Result<(), ProvisioningError>>;
}

/// The service over HTTP. Each request carries the gateway's credential and nothing else of the
/// gateway's; nothing is retried or logged, and the caller bounds each call.
pub struct HttpProvisioningClient {
    clients: HttpClients,
    base: Url,
    api_key: Secret,
    headers: HeaderMap,
}

impl fmt::Debug for HttpProvisioningClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpProvisioningClient")
            .field("base", &self.base.as_str())
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EnsureResponse {
    tenant_id: String,
    #[serde(default)]
    created: bool,
}

impl HttpProvisioningClient {
    pub fn new(base: Url, api_key: Secret) -> Result<Self, ProvisioningError> {
        if !address::is_service_base(&base, true) {
            return Err(ProvisioningError::new(
                "The provisioning service's address must be absolute http or https, without credentials, query, or fragment.",
            ));
        }
        let key_header = HeaderValue::from_str(api_key.expose())
            .ok()
            .filter(|_| api_key.is_header_safe());
        let Some(mut key_header) = key_header else {
            return Err(ProvisioningError::new(
                "The provisioning service's API key must be printable ASCII without spaces, at most 1024 characters.",
            ));
        };
        key_header.set_sensitive(true);
        let clients = HttpClients::new(HttpSettings::default()).map_err(|error| {
            ProvisioningError::new(format!("The HTTP client could not be created: {error}"))
        })?;
        Ok(Self {
            clients,
            base,
            api_key,
            headers: HeaderMap::from_iter([(API_KEY_HEADER, key_header)]),
        })
    }

    async fn send(
        &self,
        method: Method,
        tenant_id: &str,
    ) -> Result<(String, HttpResponse), ProvisioningError> {
        if !tenant_id::is_valid(tenant_id) {
            return Err(ProvisioningError::new(tenant_id::RULE));
        }
        let path = format!("/tenants/{tenant_id}/renderer");
        let call = format!("{method} {path}");
        let response = self
            .clients
            .send(
                method,
                &address::join(&self.base, &path),
                self.headers.clone(),
                Empty::new(),
            )
            .await
            .map_err(|error| {
                ProvisioningError::new(format!(
                    "{call} could not reach the provisioning service: {error}"
                ))
            })?;
        if response.status().is_success() {
            Ok((call, response))
        } else {
            Err(self.refusal(&call, response).await)
        }
    }

    async fn refusal(&self, call: &str, mut response: HttpResponse) -> ProvisioningError {
        let status = response.status();
        let (kind, detail) =
            if untrusted::is_media_type(response.headers(), "application/problem+json") {
                // Without a readable body, the status alone decides.
                let body = untrusted::read_capped(&mut response, MAX_BODY_BYTES).await;
                body.ok()
                    .flatten()
                    .map_or((None, None), |b| read_problem(&b))
            } else {
                (None, None)
            };
        // Scrubbed before it is cut short, so no cut leaves part of the credential behind.
        let detail = detail
            .map(|detail| detail.replace(self.api_key.expose(), REDACTED))
            .and_then(|detail| untrusted::sanitize(&detail, MAX_DETAIL_LENGTH));
        let kind_part = kind.map_or_else(String::new, |kind| format!(", kind {kind}"));
        let detail_part = detail.map_or_else(|| ".".to_owned(), |detail| format!(": {detail}"));
        ProvisioningError {
            message: format!(
                "{call} failed with {} ({}){kind_part}{detail_part}",
                status.as_u16(),
                status_name(status)
            ),
            kind,
            status: Some(status.as_u16()),
            retry_after: retry_after(response.headers(), SystemTime::now()),
        }
    }
}

impl ProvisioningClient for HttpProvisioningClient {
    fn ensure_renderer<'a>(
        &'a self,
        tenant_id: &'a str,
    ) -> BoxFuture<'a, Result<bool, ProvisioningError>> {
        Box::pin(async move {
            let (call, mut response) = self.send(Method::PUT, tenant_id).await?;
            let status = response.status().as_u16();
            let body = untrusted::read_capped(&mut response, MAX_BODY_BYTES)
                .await
                .map_err(|_| {
                    ProvisioningError::new(format!(
                        "{call}: the provisioning service's answer broke off."
                    ))
                })?;
            body.and_then(|body| serde_json::from_slice::<EnsureResponse>(&body).ok())
                .filter(|answer| answer.tenant_id == tenant_id)
                .map(|answer| answer.created)
                .ok_or_else(|| ProvisioningError {
                    status: Some(status),
                    ..ProvisioningError::new(format!(
                        "{call} answered {status} without the tenant's ensure response."
                    ))
                })
        })
    }

    fn delete_renderer<'a>(
        &'a self,
        tenant_id: &'a str,
    ) -> BoxFuture<'a, Result<(), ProvisioningError>> {
        Box::pin(async move { self.send(Method::DELETE, tenant_id).await.map(|_| ()) })
    }
}

/// The problem's kind, when it is one the service sends, and its detail. Invalid text in either
/// makes both count as missing.
fn read_problem(body: &[u8]) -> (Option<ProvisioningProblemKind>, Option<String>) {
    JsonObject::parse(body)
        .and_then(|problem| {
            let kind = problem.string("kind").ok()?;
            let detail = problem.string("detail").ok()?;
            let kind = kind.and_then(|name| ProvisioningProblemKind::from_name(&name));
            Some((kind, detail))
        })
        .unwrap_or_default()
}

/// `Retry-After` as a wait, from seconds or a date; a date in the past is no wait.
fn retry_after(headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    let value = headers.get(header::RETRY_AFTER)?.to_str().ok()?.trim();
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        let seconds: i32 = value.parse().ok()?;
        return Some(Duration::from_secs(u64::from(seconds.unsigned_abs())));
    }
    let date = httpdate::parse_http_date(value).ok()?;
    Some(date.duration_since(now).unwrap_or_default())
}

/// The status as .NET's `HttpStatusCode` names it, or its number.
fn status_name(status: StatusCode) -> String {
    match status.as_u16() {
        413 => "RequestEntityTooLarge".to_owned(),
        code => status.canonical_reason().map_or_else(
            || code.to_string(),
            |reason| reason.replace([' ', '-', '\''], ""),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{FakeServer, closed_url};

    const TENANT: &str = "app-3f2504e0";
    const KEY: &str = "gateway.0123456789abcdefghijklmnopqrstuvwxyzABCDEFG";

    fn client(url: &str) -> HttpProvisioningClient {
        HttpProvisioningClient::new(address::parse_http(url).unwrap(), Secret::new(KEY)).unwrap()
    }

    async fn ensure_error(status: &str, headers: &[(&str, &str)], body: &str) -> ProvisioningError {
        let server = FakeServer::answering(status, headers, body.as_bytes()).await;
        client(&server.url())
            .ensure_renderer(TENANT)
            .await
            .unwrap_err()
    }

    const PROBLEM: (&str, &str) = ("Content-Type", "application/problem+json");

    #[tokio::test]
    async fn ensure_puts_to_the_tenants_renderer_and_says_whether_it_created_one() {
        for created in [true, false] {
            let body = format!(r#"{{"tenantId":"{TENANT}","created":{created}}}"#);
            let server = FakeServer::answering("200 OK", &[], body.as_bytes()).await;
            let client = client(&format!("{}/api/", server.url()));
            assert_eq!(client.ensure_renderer(TENANT).await, Ok(created));

            let requests = server.requests();
            let [request] = &requests[..] else {
                panic!("one request")
            };
            assert_eq!(request.method, "PUT");
            // The base address's path is kept.
            assert_eq!(request.path, format!("/api/tenants/{TENANT}/renderer"));
            assert_eq!(request.header(API_KEY_HEADER.as_str()), Some(KEY));
            assert_eq!(request.body, b"");
        }
    }

    #[tokio::test]
    async fn delete_sends_only_the_key() {
        let server = FakeServer::answering("204 No Content", &[], b"").await;
        client(&server.url()).delete_renderer(TENANT).await.unwrap();
        let requests = server.requests();
        assert_eq!(requests[0].method, "DELETE");
        assert_eq!(requests[0].path, format!("/tenants/{TENANT}/renderer"));
        for (name, _) in &requests[0].headers {
            let allowed = ["host", "x-reports-api-key", "content-length"];
            assert!(allowed.contains(&&*name.to_ascii_lowercase()), "{name}");
        }
    }

    #[tokio::test]
    async fn each_problem_kind_is_carried_with_its_status() {
        use ProvisioningProblemKind as Kind;
        for (status, name, kind) in [
            ("403 Forbidden", "Forbidden", Kind::NotAllowed),
            ("409 Conflict", "Conflict", Kind::Disabled),
            (
                "429 Too Many Requests",
                "TooManyRequests",
                Kind::QuotaExceeded,
            ),
            (
                "429 Too Many Requests",
                "TooManyRequests",
                Kind::RateLimited,
            ),
            (
                "503 Service Unavailable",
                "ServiceUnavailable",
                Kind::Failed,
            ),
        ] {
            let body = format!(r#"{{"kind":"{kind}","detail":"The service says why."}}"#);
            let error = ensure_error(status, &[PROBLEM], &body).await;
            let code = &status[..3];
            assert_eq!(error.kind, Some(kind));
            assert_eq!(error.status, code.parse().ok());
            assert_eq!(error.retry_after, None);
            assert_eq!(
                error.message,
                format!(
                    "PUT /tenants/{TENANT}/renderer failed with {code} ({name}), kind {kind}: The service says why."
                )
            );
        }
    }

    #[test]
    fn retry_after_is_read_in_seconds_or_as_a_date() {
        let now = httpdate::parse_http_date("Sun, 04 Oct 2026 12:00:00 GMT").unwrap();
        for (value, seconds) in [
            ("30", Some(30)),
            ("Sun, 04 Oct 2026 12:00:45 GMT", Some(45)),
            ("Sun, 04 Oct 2026 11:00:45 GMT", Some(0)),
            ("-1", None),
            ("1.5", None),
            ("99999999999", None),
            ("junk", None),
        ] {
            let headers =
                HeaderMap::from_iter([(header::RETRY_AFTER, HeaderValue::from_static(value))]);
            assert_eq!(
                retry_after(&headers, now),
                seconds.map(Duration::from_secs),
                "{value}"
            );
        }
        assert_eq!(retry_after(&HeaderMap::new(), now), None);
    }

    #[tokio::test]
    async fn an_answer_that_is_not_a_known_problem_has_a_status_but_no_kind() {
        for (content_type, body) in [
            ("text/html", "<html>502 Bad Gateway</html>"),
            ("application/problem+json", "not json"),
            ("application/problem+json", r#"["NotAllowed"]"#),
            ("application/problem+json", r#"{"kind":"SomethingElse"}"#),
            ("application/problem+json", r#"{"kind":7}"#),
            (
                "application/problem+json",
                r#"{"kind":"NotAllowed","detail":"\uD800"}"#,
            ),
            // Problem details that are not declared as such.
            ("application/json", r#"{"kind":"NotAllowed"}"#),
        ] {
            let error =
                ensure_error("502 Bad Gateway", &[("Content-Type", content_type)], body).await;
            assert_eq!((error.status, error.kind), (Some(502), None));
            assert_eq!(
                error.message,
                format!("PUT /tenants/{TENANT}/renderer failed with 502 (BadGateway).")
            );
        }
    }

    #[tokio::test]
    async fn an_error_body_is_read_only_up_to_its_limit() {
        let body = format!(
            r#"{{"kind":"NotAllowed",{}"x":1}}"#,
            " ".repeat(MAX_BODY_BYTES)
        );
        let error = ensure_error("403 Forbidden", &[PROBLEM], &body).await;
        assert_eq!((error.status, error.kind), (Some(403), None));
    }

    #[tokio::test]
    async fn the_services_detail_is_cut_short_and_never_carries_the_key() {
        let body = format!(
            r#"{{"kind":"Failed","detail":"\u001b[31mEchoed {KEY} {}"}}"#,
            "x".repeat(600)
        );
        let error = ensure_error("503 Service Unavailable", &[PROBLEM], &body).await;
        assert!(error.message.contains("Echoed [redacted] xxx"));
        assert!(!error.message.contains(KEY) && !error.message.contains('\u{1b}'));
        assert!(error.message.len() < MAX_DETAIL_LENGTH + 100);
        assert!(!format!("{:?}", client("https://h/")).contains(KEY));
    }

    #[tokio::test]
    async fn a_success_without_the_tenants_answer_fails() {
        for body in [
            "not json",
            r#"{"created":true}"#,
            r#"{"tenantId":"app-other","created":true}"#,
        ] {
            let error = ensure_error("200 OK", &[], body).await;
            assert_eq!((error.status, error.kind), (Some(200), None));
        }
    }

    #[tokio::test]
    async fn a_service_that_cannot_be_reached_has_no_status() {
        let error = client(&closed_url())
            .ensure_renderer(TENANT)
            .await
            .unwrap_err();
        assert_eq!((error.status, error.kind), (None, None));
        assert!(error.message.ends_with("ConnectionError"));
    }

    #[tokio::test]
    async fn invalid_settings_and_tenants_are_refused_without_the_key() {
        let base = |url| address::parse_http(url).unwrap();
        let bad_key = Secret::new(format!("two words {KEY}"));
        let error = HttpProvisioningClient::new(base("https://h/"), bad_key).unwrap_err();
        assert!(!error.message.contains(KEY));
        assert!(HttpProvisioningClient::new(base("https://h/?key=1"), Secret::new(KEY)).is_err());

        let server = FakeServer::answering("204 No Content", &[], b"").await;
        let client = client(&server.url());
        assert!(client.delete_renderer("../acme").await.is_err());
        assert!(server.requests().is_empty());
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed() {
        let elsewhere = FakeServer::answering("200 OK", &[], b"{}").await;
        let location = elsewhere.url();
        let headers = [("Location", location.as_str())];
        let error = ensure_error("307 Temporary Redirect", &headers, "").await;
        assert_eq!(error.status, Some(307));
        assert!(elsewhere.requests().is_empty());
    }
}
