use std::{sync::Arc, time::Duration};

use reports_core::{BoxFuture, HealthCheck, HealthReport};
use reports_hosting::{RendererRecordStore, StoreError};
use tokio::sync::Mutex;

use crate::{options::READINESS_PROBE, shared::Clock};

/// How long the store's last answer counts, so that probes do not call a remote store each time.
const SUCCESS_LIFETIME: Duration = Duration::from_secs(30);

const STORE_TIMEOUT: Duration = Duration::from_secs(10);

/// Readiness in gateway mode: the renderer record store answers a lookup of the reserved tenant.
/// Finding nothing there, or something unreadable, is an answer. No tenant's record is read, so a
/// damaged one fails only that tenant's conversions.
pub(crate) struct RendererRecordsCheck {
    /// `None` for the configuration store, which is always ready.
    store: Option<Arc<dyn RendererRecordStore>>,
    clock: Arc<dyn Clock>,
    /// When the store last answered. Held during a lookup, so concurrent probes share it.
    succeeded_at: Mutex<Option<Duration>>,
}

impl RendererRecordsCheck {
    pub(crate) fn new(
        store: Option<Arc<dyn RendererRecordStore>>,
        clock: Arc<dyn Clock>,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            clock,
            succeeded_at: Mutex::default(),
        })
    }
}

impl HealthCheck for RendererRecordsCheck {
    fn name(&self) -> &'static str {
        "renderer_records"
    }

    fn check(&self) -> BoxFuture<'_, HealthReport> {
        Box::pin(async {
            let Some(store) = &self.store else {
                return HealthReport::healthy("The renderers are listed in configuration.");
            };
            let mut succeeded_at = self.succeeded_at.lock().await;
            let is_recent = |at| self.clock.now().saturating_sub(at) < SUCCESS_LIFETIME;
            if !succeeded_at.is_some_and(is_recent) {
                let lookup = tokio::time::timeout(STORE_TIMEOUT, store.get(READINESS_PROBE));
                match lookup.await.unwrap_or(Err(StoreError::Timeout)) {
                    Ok(_) | Err(StoreError::InvalidData(_)) => {
                        *succeeded_at = Some(self.clock.now());
                    }
                    Err(error) => {
                        return HealthReport::unhealthy(format!(
                            "The renderer record store did not answer ({}).",
                            error.type_name()
                        ));
                    }
                }
            }
            HealthReport::healthy("The renderer record store answered.")
        })
    }
}
