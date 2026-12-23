use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use reports_core::{ConversionError, ConversionErrorKind};
use reports_hosting::provisioning::{
    ProvisioningClient, ProvisioningError, ProvisioningProblemKind as Kind,
};
use tokio::time;

use crate::{
    directory::RendererDirectory,
    membership::{InFlightAdmission, Lease},
    shared::{Defer, Shared, lock, or_null},
};

const LOG: &str = "Atli.Reports.Server.Gateway.TenantProvisioning";

/// The bounds, in seconds, of a `Retry-After` passed on from the service.
const RETRY_AFTER_SECONDS: (u64, u64) = (1, 60);

/// The caller's error for a refusal or failure of the service, never in the service's words.
#[derive(Debug, Clone)]
pub(crate) struct ProvisioningFailure {
    pub(crate) error: ConversionError,
    /// The status of a deletion's answer in place of the kind's own.
    pub(crate) status: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operation {
    Create,
    Delete,
}

impl Operation {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Delete => "delete",
        }
    }
}

type Ensured = Result<(), ProvisioningFailure>;

/// The gateway's side of the provisioning service, for tenants under its callers' prefixes: has it
/// create a tenant's renderer when the tenant has none, and delete one for the tenant's caller.
pub(crate) struct TenantProvisioning {
    client: Arc<dyn ProvisioningClient>,
    directory: Arc<RendererDirectory>,
    /// Bounds each call to the service.
    timeout: Duration,
    max_deletes_per_caller: u32,
    ensures: Mutex<HashMap<Arc<str>, Shared<Ensured>>>,
    /// Deletions in flight per caller.
    deletes: Arc<InFlightAdmission>,
}

impl TenantProvisioning {
    pub(crate) fn new(
        client: Arc<dyn ProvisioningClient>,
        directory: Arc<RendererDirectory>,
        timeout: Duration,
        max_deletes_per_caller: u32,
    ) -> Arc<Self> {
        Arc::new(Self {
            client,
            directory,
            timeout,
            max_deletes_per_caller,
            ensures: Mutex::default(),
            deletes: Arc::default(),
        })
    }

    /// Has the service ensure that the tenant has a renderer and a record, or joins the call already
    /// doing so. Afterwards the record is in the directory. Dropping the future stops only this
    /// request's wait.
    pub(crate) async fn ensure(self: &Arc<Self>, tenant_id: &Arc<str>) -> Ensured {
        let ensure = lock(&self.ensures)
            .entry(tenant_id.clone())
            .or_insert_with(|| Shared::start(self.clone().ensure_shared(tenant_id.clone())))
            .clone();
        ensure.wait().await.unwrap_or_else(|| {
            Err(ProvisioningFailure {
                error: unavailable("The tenant's renderer could not be created."),
                status: None,
            })
        })
    }

    async fn ensure_shared(self: Arc<Self>, tenant_id: Arc<str>) -> Ensured {
        let _finished = Defer(|| {
            lock(&self.ensures).remove(&tenant_id);
        });
        tracing::info!(
            target: LOG, event_id = 64, TenantId = &*tenant_id,
            "Asking the provisioning service for the renderer of tenant {tenant_id}."
        );
        let started = Instant::now();
        let deadline = time::Instant::now() + self.timeout;
        let created = time::timeout_at(deadline, self.client.ensure_renderer(&tenant_id))
            .await
            .unwrap_or_else(|_| Err(timed_out()))
            .map_err(|error| fail(&tenant_id, Operation::Create, &error))?;

        let outcome = if created { "created" } else { "found" };
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        tracing::info!(
            target: LOG, event_id = 65, Outcome = outcome, TenantId = &*tenant_id,
            ElapsedMilliseconds = elapsed,
            "The provisioning service {outcome} the renderer of tenant {tenant_id} in {elapsed} ms."
        );
        // On a failure the waiting requests read the store themselves, and report it.
        let _ = time::timeout_at(deadline, self.directory.reload(&tenant_id)).await;
        Ok(())
    }

    /// Takes one of the caller's deletions in this replica, or `None` when all are in flight.
    pub(crate) fn try_start_delete(&self, caller_id: &Arc<str>) -> Option<Lease> {
        self.deletes
            .try_acquire(caller_id, self.max_deletes_per_caller)
    }

    /// Has the service delete the tenant's renderer and record, and forgets this replica's cached
    /// record.
    pub(crate) async fn delete(&self, tenant_id: &Arc<str>) -> Result<(), ProvisioningFailure> {
        time::timeout(self.timeout, self.client.delete_renderer(tenant_id))
            .await
            .unwrap_or_else(|_| Err(timed_out()))
            .map_err(|error| fail(tenant_id, Operation::Delete, &error))?;
        self.directory.evict(tenant_id);
        Ok(())
    }
}

fn timed_out() -> ProvisioningError {
    ProvisioningError::new("The provisioning service did not answer in time.")
}

fn unavailable(message: &str) -> ConversionError {
    ConversionError::new(ConversionErrorKind::BrowserUnavailable, message)
}

/// Logs a refusal or failure and maps it onto the caller's error.
fn fail(tenant_id: &str, operation: Operation, error: &ProvisioningError) -> ProvisioningFailure {
    let refused = error.kind.filter(|kind| {
        matches!(
            kind,
            Kind::NotAllowed | Kind::QuotaExceeded | Kind::Disabled | Kind::RateLimited
        )
    });
    let action = operation.as_str();
    let status = or_null(error.status);
    let failure = |error| ProvisioningFailure {
        error,
        status: None,
    };
    let Some(kind) = refused else {
        // `Failed`, another answer, a service that cannot be reached, or one that did not answer.
        tracing::error!(
            target: LOG, event_id = 67, Operation = action, TenantId = tenant_id,
            StatusCode = error.status, exception = %error,
            "The provisioning service could not {action} the renderer of tenant {tenant_id} (status {status})."
        );
        return failure(unavailable(match operation {
            Operation::Create => "The tenant's renderer could not be created.",
            Operation::Delete => "The tenant's renderer could not be deleted.",
        }));
    };

    macro_rules! log_refused {
        ($level:ident) => {
            tracing::$level!(
                target: LOG, event_id = 66, Operation = action, TenantId = tenant_id,
                Kind = kind.as_str(), StatusCode = error.status,
                "The provisioning service refused to {action} the renderer of tenant {tenant_id}: {kind} ({status})."
            )
        };
    }
    // The gateway resolved the tenant under one of its caller's prefixes, which the service does not
    // manage: the two configurations disagree.
    if kind == Kind::NotAllowed {
        log_refused!(error);
    } else {
        log_refused!(warn);
    }
    match (kind, operation) {
        (Kind::QuotaExceeded, _) => failure(unavailable(
            "The renderer quota of the tenant's prefix is full. Delete tenants that are no longer used, or ask the operator to raise the quota.",
        )),
        // The operator's kill switch: retrying does not help.
        (Kind::Disabled, Operation::Create) => {
            failure(unavailable("The tenant's renderer is not running."))
        }
        (Kind::Disabled, Operation::Delete) => ProvisioningFailure {
            error: ConversionError::new(
                ConversionErrorKind::InvalidRequest,
                "The operator disabled the tenant's renderer. The operator must enable or delete it before the tenant can be deleted.",
            ),
            status: Some(409),
        },
        (Kind::RateLimited, _) => failure(ConversionError {
            kind: ConversionErrorKind::Busy,
            message: "The provisioning service is at its rate limit. Retry later.".into(),
            retry_after: error.retry_after.map(whole_seconds),
        }),
        _ => failure(unavailable("The tenant's renderer is unavailable.")),
    }
}

fn whole_seconds(wait: Duration) -> u32 {
    let seconds = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
    let (min, max) = RETRY_AFTER_SECONDS;
    u32::try_from(seconds.clamp(min, max)).unwrap_or(u32::MAX)
}
