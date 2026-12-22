use std::sync::Arc;

use aws_lc_rs::{constant_time::verify_slices_are_equal, digest};
use http::HeaderMap;
use jiff::Timestamp;
use reports_core::Caller;

use super::options::ApiKeyOptions;

pub(super) const SCHEME: &str = "ReportsApiKey";
pub(super) const HEADER: &str = "X-Reports-Api-Key";
pub(super) const LOG_TARGET: &str = "Atli.Reports.Server.Security.ApiKeyAuthenticationHandler";

const HEADER_NAME: http::HeaderName = http::HeaderName::from_static("x-reports-api-key");

/// The configured API keys. Only verifiers: the server never holds a credential.
pub(super) struct ApiKeys(Vec<ApiKey>);

struct ApiKey {
    id: String,
    hash: [u8; 32],
    enabled: bool,
    expires_at: Option<Timestamp>,
    caller: Caller,
}

impl ApiKeys {
    pub(super) fn new(keys: &[ApiKeyOptions]) -> Self {
        Self(
            keys.iter()
                .map(|key| {
                    let caller: Arc<str> = key.caller_id.as_str().into();
                    ApiKey {
                        id: key.id.clone(),
                        hash: key.hash,
                        enabled: key.enabled,
                        expires_at: key.expires_at,
                        caller: Caller {
                            id: Arc::clone(&caller),
                            partition: caller,
                            permissions: key.permissions.clone().into(),
                        },
                    }
                })
                .collect(),
        )
    }

    pub(super) fn authenticate(&self, headers: &HeaderMap) -> Option<Caller> {
        let mut values = headers.get_all(&HEADER_NAME).iter();
        let value = values.next()?;
        let caller = if values.next().is_none() {
            self.verify(value.as_bytes())
        } else {
            None
        };
        if caller.is_none() {
            tracing::info!(
                target: LOG_TARGET,
                event_id = 7,
                "{SCHEME} was not authenticated. Failure message: Invalid API credential."
            );
        }
        caller
    }

    /// Checks `<id>.<secret>`: an ID of 1 to 64 characters and a secret of at least 43.
    fn verify(&self, credential: &[u8]) -> Option<Caller> {
        if credential.len() > 1024 {
            return None;
        }
        let separator = credential.iter().position(|&byte| byte == b'.')?;
        if !(1..=64).contains(&separator) || credential.len() - separator - 1 < 43 {
            return None;
        }
        let key = self
            .0
            .iter()
            .find(|key| key.id.as_bytes() == &credential[..separator])?;
        let expired = || key.expires_at.is_some_and(|at| at <= Timestamp::now());
        if !key.enabled || expired() {
            return None;
        }
        let actual = digest::digest(&digest::SHA256, credential);
        verify_slices_are_equal(actual.as_ref(), &key.hash)
            .ok()
            .map(|()| key.caller.clone())
    }
}
