//! Gateway mode, the port of `Atli.Reports.Server/Gateway`: `/convert` keeps its contract, but each
//! conversion goes to the caller's product tenant's own renderer instead of a local engine.
//!
//! The tenant comes only from the authenticated caller's configured membership, nothing of the
//! caller's request reaches a renderer, and a renderer's answer is untrusted.

mod directory;
mod failures;
mod health;
mod membership;
mod options;
mod provisioning;
mod relay;
mod shared;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use bytes::Bytes;
use http::{Response, StatusCode, request::Parts};
use reports_core::{
    BoxFuture, Caller, ConversionContext, ConversionError, ConversionErrorKind, ConvertRequest,
    Converter, HealthCheck, PdfSink,
    config::Config,
    problem::{Problem, TraceId, conversion_problem, status_for},
};
use reports_hosting::{
    RendererRecordStore,
    http_client::{HttpClients, HttpSettings},
    provisioning::{HttpProvisioningClient, ProvisioningClient},
    tenant_id,
};
use tokio_util::sync::CancellationToken;
use tracing::Span;

pub use options::{GatewayError, ServerMode, TENANT_HEADER};

use directory::{ConfigurationStore, RendererDirectory};
use health::RendererRecordsCheck;
use membership::{InFlightAdmission, Lease, NewTenantLookups, TenantMembership, TenantRejection};
use options::{GatewayOptions, RecordsStore};
use provisioning::TenantProvisioning;
use relay::{GatewayTenant, Relay};
use shared::{Clock, SystemClock};

const LOG: &str = "Atli.Reports.Server.Gateway";

const DELETION_FAILED: &str = "The tenant's renderer could not be deleted.";

/// The request span's field that names the conversion's tenant. The span must declare it.
pub const TENANT_TAG: &str = "atli.reports.tenant";

/// The shared API in front of each tenant's renderer.
pub struct Gateway {
    options: Arc<GatewayOptions>,
    membership: TenantMembership,
    /// Conversions in flight per tenant.
    admission: Arc<InFlightAdmission>,
    lookups: NewTenantLookups,
    directory: Arc<RendererDirectory>,
    provisioning: Option<Arc<TenantProvisioning>>,
    records_check: Arc<RendererRecordsCheck>,
    relay: Arc<Relay>,
}

/// A conversion's slot in its tenant's limit, given back when dropped: keep it until the response
/// body ends.
pub struct TenantLease {
    _lease: Lease,
}

/// What tests put in place of the real thing.
struct Overrides {
    store: Option<Arc<dyn RendererRecordStore>>,
    clock: Arc<dyn Clock>,
    renderer_http: HttpSettings,
}

impl Gateway {
    /// Reads and validates `ReportsServer:Gateway` and creates the record store and the clients. No
    /// request is sent yet.
    #[allow(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "the server's seam is async"
    )]
    pub async fn from_config(config: &Config) -> Result<Arc<Self>, GatewayError> {
        Self::create(
            config,
            Overrides {
                store: None,
                clock: Arc::new(SystemClock::default()),
                renderer_http: HttpSettings::default(),
            },
        )
    }

    fn create(config: &Config, parts: Overrides) -> Result<Arc<Self>, GatewayError> {
        let options = Arc::new(GatewayOptions::from_config(config)?);
        let clock = parts.clock;
        let mut always_ready = false;
        let store: Arc<dyn RendererRecordStore> = match (parts.store, &options.records.store) {
            (Some(store), _) => store,
            (None, RecordsStore::Configuration(records)) => {
                always_ready = true;
                Arc::new(ConfigurationStore(records.clone()))
            }
            (None, RecordsStore::External(store)) => store
                .create()
                .map_err(|error| GatewayError::Invalid(error.to_string()))?,
        };
        let directory = RendererDirectory::new(
            store.clone(),
            options.records.cache_duration.limit().unwrap_or_default(),
            clock.clone(),
        );
        let provisioning = match &options.provisioning {
            None => None,
            Some(settings) => {
                let client: Arc<dyn ProvisioningClient> = Arc::new(
                    HttpProvisioningClient::new(settings.url.clone(), settings.api_key.clone())
                        .map_err(|error| GatewayError::Invalid(error.message))?,
                );
                Some(TenantProvisioning::new(
                    client,
                    directory.clone(),
                    settings.timeout.limit().unwrap_or_default(),
                    settings.max_concurrent_deletes_per_caller,
                ))
            }
        };
        let clients = HttpClients::new(parts.renderer_http).map_err(|error| {
            GatewayError::Invalid(format!("The HTTP client could not be created: {error}"))
        })?;
        Ok(Arc::new(Self {
            membership: TenantMembership::new(&options.tenants),
            admission: Arc::default(),
            lookups: NewTenantLookups::new(
                options.max_new_tenant_lookups_per_caller_per_second,
                clock.clone(),
            ),
            records_check: RendererRecordsCheck::new((!always_ready).then_some(store), clock),
            relay: Arc::new(Relay {
                options: options.clone(),
                directory: directory.clone(),
                provisioning: provisioning.clone(),
                clients,
            }),
            options,
            directory,
            provisioning,
        }))
    }

    pub fn health_checks(self: &Arc<Self>) -> Vec<Arc<dyn HealthCheck>> {
        vec![self.records_check.clone()]
    }

    /// Resolves the conversion's tenant from the authenticated caller, keeps the caller's lookups of
    /// tenants new to the gateway within its budget, and takes one of the tenant's slots.
    ///
    /// Runs on `/convert` after caller admission and before the body is read. `Err` is the finished
    /// response.
    pub async fn admit(&self, parts: &mut Parts) -> Result<TenantLease, Response<Bytes>> {
        let trace = parts.extensions.get::<TraceId>();
        let caller = caller_id(parts);
        let tenant = self
            .membership
            .resolve_headers(&caller, &parts.headers)
            .map_err(|rejection| {
                tracing::info!(
                    target: LOG, event_id = 52, CallerId = &*caller, Rejection = %rejection,
                    "Caller {caller} was refused a tenant ({rejection})."
                );
                refuse_tenant(rejection, trace)
            })?;
        let tenant_id = tenant.tenant_id;

        // Checked before the store is read: only then is the read worth refusing.
        if tenant.via_prefix
            && !self.directory.is_known(&tenant_id)
            && !self.lookups.try_take(&caller)
        {
            let per_second = self.lookups.per_second();
            tracing::info!(
                target: LOG, event_id = 70, CallerId = &*caller, PerSecond = per_second,
                "Caller {caller} spent its budget of {per_second} lookups of new tenants per second."
            );
            return Err(busy(
                "The caller named more new tenants than the gateway looks up per second. Retry later.",
                trace,
            ));
        }

        // The renderer's own limit caps the tenant's, so a burst is refused here rather than piling
        // onto a renderer that would refuse it. When the record cannot be read, the gateway's limit
        // applies and the conversion reports the failure.
        let record = self.directory.get(&tenant_id).await;
        let admitted = record
            .as_ref()
            .ok()
            .and_then(|record| record.as_ref()?.max_concurrent_requests);
        let limit = self.options.tenant_limit(admitted);
        let Some(lease) = self.admission.try_acquire(&tenant_id, limit) else {
            tracing::info!(
                target: LOG, event_id = 53, TenantId = &*tenant_id, Limit = limit,
                "Tenant {tenant_id} reached its limit of {limit} conversions in flight."
            );
            return Err(busy(
                "The tenant's in-flight conversion limit was reached. Retry later.",
                trace,
            ));
        };
        Span::current().record(TENANT_TAG, &*tenant_id);
        parts.extensions.insert(GatewayTenant {
            tenant_id,
            record,
            via_prefix: tenant.via_prefix,
        });
        Ok(TenantLease { _lease: lease })
    }

    /// Whether `DELETE /tenants/{tenantId}` exists: with `Provisioning:Mode=OnDemand`.
    pub fn has_tenant_endpoints(&self) -> bool {
        self.provisioning.is_some()
    }

    /// `DELETE /tenants/{tenantId}`: deletes the renderer of a tenant under one of the caller's
    /// prefixes, with its record and memory snapshot. Runs after authentication and the permission
    /// check; the tenant header and conversion admission take no part.
    pub async fn delete_tenant(&self, tenant_id: &str, parts: &Parts) -> Response<Bytes> {
        let trace = parts.extensions.get::<TraceId>();
        let Some(provisioning) = &self.provisioning else {
            return Problem::new(404).into_response(trace);
        };
        if !tenant_id::is_valid(tenant_id) {
            let error = ConversionError::new(ConversionErrorKind::InvalidRequest, tenant_id::RULE);
            return deletion_problem("The tenant ID is invalid.", &error, None, trace);
        }
        let caller = caller_id(parts);
        let denied = |reason: &str| {
            tracing::info!(
                target: LOG, event_id = 69, CallerId = &*caller, TenantId = tenant_id,
                Reason = reason,
                "Caller {caller} was refused the deletion of tenant {tenant_id} ({reason})."
            );
        };
        // The route names the tenant as the header names a conversion's: only a selector among the
        // caller's own tenants.
        let tenant = match self.membership.resolve(&caller, Some(tenant_id)) {
            Ok(tenant) if tenant.via_prefix => tenant.tenant_id,
            Ok(_) => {
                denied("Listed");
                return forbidden(
                    "The tenant is listed in the gateway's configuration, so the operator manages its renderer. Only tenants under the caller's tenant prefixes can be deleted.",
                    trace,
                );
            }
            Err(rejection) => {
                denied(&rejection.to_string());
                return forbidden(
                    "The tenant is not under one of the caller's tenant prefixes.",
                    trace,
                );
            }
        };
        // Caller admission takes no part, so the caller's deletions are bounded here: each holds a
        // call to the service open.
        let Some(_lease) = provisioning.try_start_delete(&caller) else {
            denied("Busy");
            let error = ConversionError::new(
                ConversionErrorKind::Busy,
                "The caller's in-flight deletion limit was reached. Retry later.",
            );
            return deletion_problem(DELETION_FAILED, &error, None, trace);
        };
        if let Err(failure) = provisioning.delete(&tenant).await {
            return deletion_problem(DELETION_FAILED, &failure.error, failure.status, trace);
        }
        tracing::info!(
            target: LOG, event_id = 68, CallerId = &*caller, TenantId = tenant_id,
            "Caller {caller} deleted the renderer of tenant {tenant_id}."
        );
        let mut response = Response::new(Bytes::new());
        *response.status_mut() = StatusCode::NO_CONTENT;
        response
    }
}

impl Converter for Gateway {
    fn convert(
        &self,
        request: ConvertRequest,
        context: ConversionContext,
        sink: PdfSink,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<u64, ConversionError>> {
        Box::pin(self.relay.clone().convert(request, context, sink, cancel))
    }
}

/// The caller the server authenticated; `anonymous` only when authentication is explicitly `None`,
/// which startup refuses unless `AllowAnonymousCallers` admits it.
fn caller_id(parts: &Parts) -> Arc<str> {
    parts
        .extensions
        .get::<Caller>()
        .map_or_else(|| "anonymous".into(), |caller| caller.id.clone())
}

fn refuse_tenant(rejection: TenantRejection, trace: Option<&TraceId>) -> Response<Bytes> {
    let invalid = |message: String| {
        let error = ConversionError::new(ConversionErrorKind::InvalidRequest, message);
        conversion_problem(&error, trace)
    };
    match rejection {
        TenantRejection::NoTenants => {
            forbidden("The caller does not belong to any product tenant.", trace)
        }
        TenantRejection::NotMember => forbidden(
            "The caller does not belong to the requested product tenant.",
            trace,
        ),
        TenantRejection::HeaderRequired => invalid(format!(
            "Name the product tenant in the {TENANT_HEADER} header."
        )),
        TenantRejection::HeaderRepeated => {
            invalid(format!("Send the {TENANT_HEADER} header once."))
        }
    }
}

/// The shape of the authorization 403.
fn forbidden(detail: &str, trace: Option<&TraceId>) -> Response<Bytes> {
    Problem::new(403)
        .detail(detail)
        .kind(ConversionErrorKind::Forbidden)
        .into_response(trace)
}

fn busy(message: &str, trace: Option<&TraceId>) -> Response<Bytes> {
    conversion_problem(
        &ConversionError::new(ConversionErrorKind::Busy, message),
        trace,
    )
}

/// A conversion's problem, but titled for a deletion and with `status` in place of the kind's own.
fn deletion_problem(
    title: &str,
    error: &ConversionError,
    status: Option<u16>,
    trace: Option<&TraceId>,
) -> Response<Bytes> {
    let mut problem = Problem::new(status.unwrap_or(status_for(error.kind)))
        .title(title)
        .detail(&*error.message)
        .kind(error.kind);
    let retry_after = error.retry_after.or(match error.kind {
        ConversionErrorKind::Busy => Some(1),
        ConversionErrorKind::BrowserUnavailable => Some(5),
        _ => None,
    });
    if let Some(seconds) = retry_after {
        problem = problem.retry_after(seconds);
    }
    problem.into_response(trace)
}
