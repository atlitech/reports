use std::{sync::Arc, time::Duration};

use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Method, Version, header};
use reports_core::{
    ConversionContext, ConversionError, ConversionErrorKind, ConvertRequest, PdfSink,
};
use reports_hosting::{
    RendererRecord, StoreError, address,
    http_client::{HttpClients, HttpError, HttpResponse},
    untrusted,
    wire::{self, ConvertBody},
};
use tokio_util::sync::CancellationToken;

use crate::{
    directory::{Lookup, RendererDirectory},
    failures::{ProxyAnswer, RendererFailure},
    options::GatewayOptions,
    provisioning::TenantProvisioning,
    shared::or_null,
};

const LOG: &str = "Atli.Reports.Server.Gateway.RendererGateway";

/// The header the renderer authenticates the gateway with: its own API key.
const API_KEY_HEADER: HeaderName = HeaderName::from_static("x-reports-api-key");

const PDF_PREFIX: &[u8] = b"%PDF-";

/// How many times one conversion is resent to a busy renderer.
const MAX_BUSY_RETRIES: u32 = 8;

/// The random pause before each resend, in milliseconds, so that a burst spreads out.
const BUSY_BACKOFF: std::ops::RangeInclusive<u64> = 100..=500;

/// The caller's message for a renderer's `413`: the gateway accepted the caller's body, but encodes
/// it again for the renderer, which can make it larger.
const TOO_LARGE_FOR_RENDERER: &str = "The document is larger than the tenant's renderer accepts once encoded for it. Emoji and other characters outside the Basic Multilingual Plane count up to three times their size; send a smaller document.";

/// The request's verified tenant, which admission leaves in the request's extensions with the
/// record it read for the tenant's limit.
#[derive(Debug, Clone)]
pub(crate) struct GatewayTenant {
    pub(crate) tenant_id: Arc<str>,
    /// When that read failed, the conversion reads the record again and reports the failure.
    pub(crate) record: Lookup,
    /// Whether the provisioning service may create the tenant's renderer.
    pub(crate) via_prefix: bool,
}

/// Forwards conversions to renderers and relays their PDFs.
///
/// The renderer request is built from scratch: the renderer's own credential, the conversion in the
/// client's wire format, and nothing of the caller's request. The renderer may be compromised, so its
/// answer is untrusted: a `200` counts only as a PDF of framed length, checked before anything reaches
/// the caller, and a failure after that is an error, on which the server aborts the response.
pub(crate) struct Relay {
    pub(crate) options: Arc<GatewayOptions>,
    pub(crate) directory: Arc<RendererDirectory>,
    pub(crate) provisioning: Option<Arc<TenantProvisioning>>,
    pub(crate) clients: HttpClients,
}

/// One conversion's inputs, shared by its attempts. Without `Debug`, so the HTML cannot reach a log.
struct Attempt {
    tenant_id: Arc<str>,
    body: Arc<ConvertBody>,
    sink: PdfSink,
}

/// A failed attempt.
struct Failed {
    error: ConversionError,
    /// The platform found no renderer at the record's URL.
    renderer_not_found: bool,
}

impl From<ConversionError> for Failed {
    fn from(error: ConversionError) -> Self {
        Self {
            error,
            renderer_not_found: false,
        }
    }
}

fn unavailable(message: &str) -> ConversionError {
    ConversionError::new(ConversionErrorKind::BrowserUnavailable, message)
}

fn not_a_pdf() -> ConversionError {
    ConversionError::new(
        ConversionErrorKind::RenderFailed,
        "The tenant's renderer did not answer with a PDF.",
    )
}

fn canceled() -> ConversionError {
    ConversionError::new(
        ConversionErrorKind::Canceled,
        "The conversion was canceled.",
    )
}

impl Relay {
    pub(crate) async fn convert(
        self: Arc<Self>,
        request: ConvertRequest,
        context: ConversionContext,
        sink: PdfSink,
        cancel: CancellationToken,
    ) -> Result<u64, ConversionError> {
        let Some(tenant) = context.get::<GatewayTenant>().cloned() else {
            tracing::error!(target: LOG, "A conversion reached the gateway without a tenant.");
            return Err(ConversionError::new(
                ConversionErrorKind::RenderFailed,
                "The document could not be converted.",
            ));
        };
        let timeout = self.options.renderer_timeout;
        let deadline = tokio::time::sleep(timeout.limit().unwrap_or(Duration::MAX));
        let attempt = Attempt {
            tenant_id: tenant.tenant_id.clone(),
            body: ConvertBody::new(request),
            sink: sink.clone(),
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(canceled()),
            () = sink.closed() => Err(canceled()),
            result = self.run(&attempt, tenant) => result,
            () = deadline => {
                let (tenant_id, seconds) = (&*attempt.tenant_id, timeout.as_secs_f64());
                tracing::warn!(
                    target: LOG, event_id = 49, TenantId = tenant_id,
                    RendererTimeoutSeconds = seconds,
                    "The renderer of tenant {tenant_id} did not finish within {seconds} s."
                );
                Err(ConversionError::new(
                    ConversionErrorKind::Timeout,
                    fixed_message(ConversionErrorKind::Timeout),
                ))
            }
        }
    }

    async fn run(&self, attempt: &Attempt, tenant: GatewayTenant) -> Result<u64, ConversionError> {
        // Only a tenant under one of its caller's prefixes is the provisioning service's to create.
        let mut provisioning = self.provisioning.as_ref().filter(|_| tenant.via_prefix);
        let mut record = match tenant.record {
            Ok(record) => record,
            Err(_) => self.look_up(&attempt.tenant_id).await?,
        };
        if record.is_none()
            && let Some(service) = provisioning.take()
        {
            record = self.ensure(service, &attempt.tenant_id).await?;
        }
        match self.forward(attempt, record).await {
            // The renderer was deleted, or replaced since the record was read. The service creates
            // one, or finds the replacement, and the conversion goes there; at most once.
            Err(Failed {
                renderer_not_found: true,
                error,
            }) => {
                let Some(service) = provisioning.take() else {
                    return Err(error);
                };
                let record = self.ensure(service, &attempt.tenant_id).await?;
                self.forward(attempt, record).await
            }
            result => result,
        }
        .map_err(|failed| failed.error)
    }

    async fn look_up(
        &self,
        tenant_id: &Arc<str>,
    ) -> Result<Option<Arc<RendererRecord>>, ConversionError> {
        self.directory.get(tenant_id).await.map_err(|error| {
            log_directory_failed(tenant_id, &error);
            unavailable("The renderer directory is unavailable.")
        })
    }

    async fn ensure(
        &self,
        service: &Arc<TenantProvisioning>,
        tenant_id: &Arc<str>,
    ) -> Result<Option<Arc<RendererRecord>>, ConversionError> {
        service
            .ensure(tenant_id)
            .await
            .map_err(|failure| failure.error)?;
        self.look_up(tenant_id).await
    }

    /// Checks the record, sends the conversion, resending it only while the renderer is busy, and
    /// relays the answer.
    async fn forward(
        &self,
        attempt: &Attempt,
        record: Option<Arc<RendererRecord>>,
    ) -> Result<u64, Failed> {
        let tenant_id = &*attempt.tenant_id;
        let Some(record) = record else {
            tracing::warn!(
                target: LOG, event_id = 40, TenantId = tenant_id,
                "Tenant {tenant_id} has no renderer record."
            );
            return Err(unavailable("The tenant has no renderer.").into());
        };
        let api_key = HeaderValue::from_str(record.api_key.expose())
            .ok()
            .filter(|_| record.api_key.is_header_safe());
        let trusted = record.tenant_id == tenant_id
            && address::is_service_base(&record.url, self.options.allow_http_renderers);
        let Some(mut api_key) = api_key.filter(|_| trusted) else {
            tracing::error!(
                target: LOG, event_id = 42, TenantId = tenant_id,
                "The renderer record of tenant {tenant_id} is invalid: a different tenant, a URL that is not allowed, or an unusable API key."
            );
            return Err(unavailable("The tenant's renderer is unavailable.").into());
        };
        api_key.set_sensitive(true);
        let content_type = HeaderValue::from_static(wire::CONTENT_TYPE);
        let headers = HeaderMap::from_iter([
            (API_KEY_HEADER, api_key),
            (header::CONTENT_TYPE, content_type),
        ]);
        let url = address::join(&record.url, "/convert");
        let sandbox = or_null(record.sandbox_id.as_deref());

        let mut busy_retries = 0;
        loop {
            let sent = self
                .clients
                .send(Method::POST, &url, headers.clone(), attempt.body.stream())
                .await;
            let response = match sent {
                Ok(response) => response,
                Err(error) => {
                    let reason = error.reason();
                    tracing::warn!(
                        target: LOG, event_id = 43, TenantId = tenant_id,
                        SandboxId = record.sandbox_id, Reason = reason,
                        "The renderer of tenant {tenant_id} (sandbox {sandbox}) could not be reached ({reason})."
                    );
                    // The record may be stale (a renderer recreated elsewhere).
                    self.directory.evict_record(tenant_id, &record);
                    return Err(unavailable("The tenant's renderer could not be reached.").into());
                }
            };
            if response.status() == 200 {
                return self
                    .relay(attempt, &record, response)
                    .await
                    .map_err(Into::into);
            }

            let failure = RendererFailure::read(response).await;
            if failure.is_busy() && busy_retries < MAX_BUSY_RETRIES {
                busy_retries += 1;
                let delay = fastrand::u64(BUSY_BACKOFF);
                tracing::debug!(
                    target: LOG, event_id = 56, TenantId = tenant_id,
                    SandboxId = record.sandbox_id, Retry = busy_retries,
                    DelayMilliseconds = delay,
                    "The renderer of tenant {tenant_id} (sandbox {sandbox}) was busy; resend {busy_retries} in {delay} ms."
                );
                tokio::time::sleep(Duration::from_millis(delay)).await;
                continue;
            }
            return Err(Failed {
                renderer_not_found: failure.proxy == Some(ProxyAnswer::SandboxNotFound),
                error: self.map(tenant_id, &record, failure),
            });
        }
    }

    /// Relays a `200`: checks its type, framing, and `%PDF-` prefix before anything reaches the
    /// caller, then streams it while counting.
    async fn relay(
        &self,
        attempt: &Attempt,
        record: &RendererRecord,
        mut response: HttpResponse,
    ) -> Result<u64, ConversionError> {
        let tenant_id = &*attempt.tenant_id;
        let sandbox = or_null(record.sandbox_id.as_deref());
        let no_pdf = |reason: &str| {
            tracing::warn!(
                target: LOG, event_id = 46, TenantId = tenant_id,
                SandboxId = record.sandbox_id, Reason = reason,
                "The renderer of tenant {tenant_id} (sandbox {sandbox}) answered 200 with no PDF: {reason}."
            );
            not_a_pdf()
        };
        let max = self.options.max_pdf_bytes;
        let too_large = || {
            tracing::warn!(
                target: LOG, event_id = 47, TenantId = tenant_id,
                SandboxId = record.sandbox_id, MaxPdfBytes = max,
                "The renderer of tenant {tenant_id} (sandbox {sandbox}) sent a PDF over the {max}-byte limit."
            );
            ConversionError::new(
                ConversionErrorKind::RenderFailed,
                "The PDF is larger than the gateway relays.",
            )
        };
        let broken_off = |error: HttpError| {
            let reason = error.reason();
            tracing::warn!(
                target: LOG, event_id = 48, TenantId = tenant_id,
                SandboxId = record.sandbox_id, ErrorType = reason,
                "The renderer of tenant {tenant_id} (sandbox {sandbox}) broke off the PDF ({reason})."
            );
            unavailable("The tenant's renderer broke off the PDF.")
        };

        if !untrusted::is_media_type(response.headers(), "application/pdf") {
            return Err(no_pdf("its content type is not application/pdf"));
        }
        if !is_framed(&response) {
            return Err(no_pdf("its length is not framed"));
        }
        if response.content_length().is_some_and(|length| length > max) {
            return Err(too_large());
        }

        // Hold what arrives until the prefix is complete.
        let mut held: Vec<Bytes> = Vec::new();
        let mut prefix = Vec::with_capacity(PDF_PREFIX.len());
        while prefix.len() < PDF_PREFIX.len() {
            let Some(chunk) = response.chunk().await.map_err(broken_off)? else {
                break;
            };
            let missing = PDF_PREFIX.len() - prefix.len();
            prefix.extend_from_slice(&chunk[..missing.min(chunk.len())]);
            held.push(chunk);
        }
        if prefix != PDF_PREFIX {
            return Err(no_pdf("it does not start with %PDF-"));
        }

        let mut total = 0;
        let mut held = held.into_iter();
        loop {
            let next = match held.next() {
                Some(chunk) => Some(chunk),
                None => response.chunk().await.map_err(broken_off)?,
            };
            let Some(chunk) = next else {
                return Ok(total);
            };
            total += chunk.len() as u64;
            if total > max {
                return Err(too_large());
            }
            attempt.sink.send(chunk).await.map_err(|_| canceled())?;
        }
    }

    /// Maps a renderer's error response onto the caller's error.
    fn map(
        &self,
        tenant_id: &str,
        record: &Arc<RendererRecord>,
        failure: RendererFailure,
    ) -> ConversionError {
        use ConversionErrorKind as Kind;
        let status = failure.status;
        let sandbox = or_null(record.sandbox_id.as_deref());

        // The renderer refusing the gateway is the gateway's credential problem, never the caller's:
        // telling the caller so would send it after its own valid credentials.
        if status == 401
            || (failure.is_problem && status == 403)
            || matches!(failure.kind, Some(Kind::Unauthorized | Kind::Forbidden))
        {
            tracing::error!(
                target: LOG, event_id = 44, TenantId = tenant_id,
                SandboxId = record.sandbox_id, StatusCode = status,
                "The renderer of tenant {tenant_id} (sandbox {sandbox}) rejected the gateway's credential with {status}. Check the tenant's renderer record."
            );
            // A rotated credential or a replaced renderer reaches the store first.
            self.directory.evict_record(tenant_id, record);
            return unavailable("The tenant's renderer is unavailable.");
        }
        match failure.proxy {
            Some(ProxyAnswer::SandboxNotRunning) => {
                tracing::warn!(
                    target: LOG, event_id = 50, TenantId = tenant_id,
                    SandboxId = record.sandbox_id,
                    "The renderer of tenant {tenant_id} (sandbox {sandbox}) is not running; its port must activate OnDemand, and disabled renderers remain stopped."
                );
                return unavailable("The tenant's renderer is not running.");
            }
            Some(ProxyAnswer::SandboxNotFound) => {
                tracing::warn!(
                    target: LOG, event_id = 57, TenantId = tenant_id,
                    SandboxId = record.sandbox_id,
                    "The platform found no renderer at the record of tenant {tenant_id} (sandbox {sandbox}): it was deleted or replaced. The record is read again."
                );
                self.directory.evict_record(tenant_id, record);
                return unavailable("The tenant's renderer is unavailable.");
            }
            // The gateway's configuration problem, never the caller's or the document's.
            Some(ProxyAnswer::AddressDenied) => {
                tracing::error!(
                    target: LOG, event_id = 58, TenantId = tenant_id,
                    SandboxId = record.sandbox_id,
                    "The port of tenant {tenant_id}'s renderer (sandbox {sandbox}) refused the gateway's address (IpAccessDenied). Its allowed source ranges must include the gateway's outbound addresses."
                );
                return unavailable("The tenant's renderer is unavailable.");
            }
            None => {}
        }

        let kind = match (status, failure.kind) {
            (413, _) => Kind::InvalidRequest,
            (_, Some(kind)) => kind,
            (429, None) => Kind::Busy,
            (500.., None) => Kind::BrowserUnavailable,
            (_, None) => Kind::RenderFailed,
        };
        tracing::info!(
            target: LOG, event_id = 45, TenantId = tenant_id,
            SandboxId = record.sandbox_id, StatusCode = status, Kind = kind.as_str(),
            "The renderer of tenant {tenant_id} (sandbox {sandbox}) answered {status} ({kind})."
        );
        // Only the request's own problems carry the renderer's words to the caller. Its words about
        // the size of a body the caller did not send would only confuse.
        let detail = match kind {
            _ if status == 413 => Some(TOO_LARGE_FOR_RENDERER.to_owned()),
            Kind::InvalidRequest | Kind::SignalTimeout | Kind::PolicyDenied => failure.detail,
            _ => None,
        };
        ConversionError::new(
            kind,
            detail.unwrap_or_else(|| fixed_message(kind).to_owned()),
        )
    }
}

/// Whether the end of the body is marked. Without a length or chunked framing, a body cut short
/// would look complete.
fn is_framed(response: &HttpResponse) -> bool {
    let headers = response.headers();
    let chunked = || {
        headers
            .get_all(header::TRANSFER_ENCODING)
            .iter()
            .next_back()
            .and_then(|value| value.to_str().ok()?.rsplit(',').next())
            .is_some_and(|coding| coding.trim().eq_ignore_ascii_case("chunked"))
    };
    response.version() > Version::HTTP_11
        || headers.contains_key(header::CONTENT_LENGTH)
        || chunked()
}

const fn fixed_message(kind: ConversionErrorKind) -> &'static str {
    use ConversionErrorKind as Kind;
    match kind {
        Kind::InvalidRequest => "The tenant's renderer rejected the request.",
        Kind::SignalTimeout => "The document did not signal that it was ready.",
        Kind::PolicyDenied => "The document violates the rendering policy.",
        Kind::Busy => "The tenant's renderer is busy. Retry later.",
        Kind::BrowserUnavailable => "The tenant's renderer is unavailable.",
        Kind::Timeout => "The tenant's renderer did not finish the conversion in time.",
        _ => "The tenant's renderer could not convert the document.",
    }
}

fn log_directory_failed(tenant_id: &str, error: &StoreError) {
    tracing::error!(
        target: LOG, event_id = 41, TenantId = tenant_id,
        exception = %format_args!("{}: {error}", error.type_name()),
        "The renderer record store failed for tenant {tenant_id}."
    );
}
