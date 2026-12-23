use std::{borrow::Cow, sync::Arc};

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
        let verified = if values.next().is_none() {
            self.verify(value.as_bytes())
        } else {
            Err("There is more than one.".into())
        };
        // Only the log says why; the client hears the same whatever it was.
        verified
            .inspect_err(|why| {
                tracing::info!(
                    target: LOG_TARGET,
                    event_id = 7,
                    "{SCHEME} was not authenticated. Failure message: Invalid API credential. {why}"
                );
            })
            .ok()
    }

    /// Checks `<id>.<secret>`: an ID of 1 to 64 characters and a secret of at least 43.
    fn verify(&self, credential: &[u8]) -> Result<Caller, Cow<'static, str>> {
        const MALFORMED: Cow<'static, str> = Cow::Borrowed("It does not have the form of one.");
        if credential.len() > 1024 {
            return Err(MALFORMED);
        }
        let separator = credential.iter().position(|&byte| byte == b'.');
        let separator = separator.ok_or(MALFORMED)?;
        if !(1..=64).contains(&separator) || credential.len() - separator - 1 < 43 {
            return Err(MALFORMED);
        }
        let key = self
            .0
            .iter()
            .find(|key| key.id.as_bytes() == &credential[..separator])
            // What was sent instead of an ID may be a secret.
            .ok_or("Its key is not configured.")?;
        if !key.enabled {
            return Err(format!("The key '{}' is disabled.", key.id).into());
        }
        if let Some(at) = key.expires_at.filter(|at| *at <= Timestamp::now()) {
            return Err(format!("The key '{}' expired at {at}.", key.id).into());
        }
        let actual = digest::digest(&digest::SHA256, credential);
        verify_slices_are_equal(actual.as_ref(), &key.hash)
            .map(|()| key.caller.clone())
            .map_err(|_| format!("The secret is not that of the key '{}'.", key.id).into())
    }
}
