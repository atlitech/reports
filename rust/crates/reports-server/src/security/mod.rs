//! Who may call: authentication, permissions, and per-caller admission.

mod admission;
mod api_key;
mod jwt;
mod options;

use std::{collections::HashMap, sync::Arc, time::Duration};

use http::{HeaderMap, HeaderValue, header};
use reports_core::{Caller, config::Config, problem::Problem};

pub(crate) use admission::{CallerAdmission, Lease, Refusal};
pub(crate) use jwt::HttpsMetadata;
pub use jwt::MetadataSource;
pub(crate) use options::{CallerLimits, SecurityOptions};

use crate::{problems, settings::StartupError};
use options::AuthenticationMode;

const CONVERT: &str = "reports.convert";
const TENANTS: &str = "reports.tenants";
const DIAGNOSTICS: &str = "reports.diagnostics";

/// What an endpoint requires of its caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Permission {
    Convert,
    Diagnostics,
    Tenants,
}

/// A caller the server turns away.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Denied {
    /// No valid credential: 401.
    Unauthorized,
    /// A valid credential without the permission: 403.
    Forbidden(Caller),
    /// The identity provider kept the request waiting until its deadline: 504.
    Late,
}

enum Scheme {
    None,
    ApiKey(api_key::ApiKeys),
    Jwt(Box<jwt::JwtBearer>),
}

pub(crate) struct Security {
    scheme: Scheme,
    convert_permission: String,
    tenants_permission: String,
    admission: Arc<CallerAdmission>,
    limits: CallerLimits,
    caller_limits: HashMap<String, CallerLimits>,
    /// The latest any caller's request can end. Until the caller is known, no other limit is.
    longest_request: Duration,
}

impl Security {
    /// Reads and validates `ReportsServer`. `metadata` fetches identity metadata for `JwtBearer`.
    pub(crate) fn from_config(
        config: &Config,
        metadata: Arc<dyn MetadataSource>,
    ) -> Result<Self, StartupError> {
        let options = SecurityOptions::from_config(config)?;
        let mut convert_permission = CONVERT.to_owned();
        let mut tenants_permission = TENANTS.to_owned();
        let scheme = match options.mode {
            AuthenticationMode::None => Scheme::None,
            AuthenticationMode::ApiKey => Scheme::ApiKey(api_key::ApiKeys::new(&options.api_keys)),
            AuthenticationMode::JwtBearer => {
                convert_permission.clone_from(&options.jwt.required_permission);
                tenants_permission.clone_from(&options.jwt.tenants_permission);
                Scheme::Jwt(Box::new(jwt::JwtBearer::new(&options.jwt, metadata)))
            }
        };
        let limits = options.callers.iter().map(|(_, limits)| limits);
        let longest_request = limits
            .map(|limits| limits.request_timeout)
            .fold(options.limits.request_timeout, Duration::max);
        Ok(Self {
            longest_request,
            scheme,
            convert_permission,
            tenants_permission,
            admission: Arc::new(CallerAdmission::new(options.max_concurrent_requests)),
            limits: options.limits,
            caller_limits: options.callers.into_iter().collect(),
        })
    }

    /// The caller, if it may do what `permission` guards.
    pub(crate) async fn authorize(
        &self,
        headers: &HeaderMap,
        permission: Permission,
    ) -> Result<Caller, Denied> {
        let caller = match &self.scheme {
            Scheme::None => return Ok(Caller::anonymous()),
            Scheme::ApiKey(keys) => keys.authenticate(headers),
            Scheme::Jwt(bearer) => {
                tokio::time::timeout(self.longest_request, bearer.authenticate(headers))
                    .await
                    .map_err(|_| Denied::Late)?
            }
        };
        let Some(caller) = caller else {
            self.log(12, "challenged");
            return Err(Denied::Unauthorized);
        };
        let needed = match permission {
            Permission::Convert => &self.convert_permission,
            Permission::Diagnostics => DIAGNOSTICS,
            Permission::Tenants => &self.tenants_permission,
        };
        if caller.has_permission(needed) {
            Ok(caller)
        } else {
            self.log(13, "forbidden");
            Err(Denied::Forbidden(caller))
        }
    }

    /// ASP.NET Core's handlers log these. The JWT one does so below the default level, so it says
    /// nothing here.
    fn log(&self, event_id: u32, outcome: &str) {
        if let Scheme::ApiKey(_) = self.scheme {
            tracing::info!(
                target: api_key::LOG_TARGET,
                event_id,
                "AuthenticationScheme: {} was {outcome}.",
                api_key::SCHEME
            );
        }
    }

    pub(crate) fn problem(&self, denied: &Denied) -> Problem {
        match denied {
            Denied::Unauthorized => {
                let challenge = HeaderValue::from_static(match self.scheme {
                    Scheme::Jwt(_) => "Bearer",
                    Scheme::ApiKey(_) | Scheme::None => api_key::SCHEME,
                });
                Problem::new(401).header(header::WWW_AUTHENTICATE, challenge)
            }
            Denied::Forbidden(_) => Problem::new(403),
            Denied::Late => problems::late(),
        }
    }

    /// The `OpenAPI` description of the credential, if any is needed.
    pub(crate) fn openapi_scheme(&self) -> Option<serde_json::Value> {
        match self.scheme {
            Scheme::None => None,
            Scheme::ApiKey(_) => Some(serde_json::json!({
                "type": "apiKey",
                "description": "A scoped API credential in the form key-id.random-secret. Converting requires the reports.convert permission; deleting a tenant, reports.tenants.",
                "name": api_key::HEADER,
                "in": "header",
            })),
            Scheme::Jwt(_) => Some(serde_json::json!({
                "type": "http",
                "description": "An access token from the configured trusted issuer, for this API's audience and with conversion permission.",
                "scheme": "bearer",
                "bearerFormat": "JWT",
            })),
        }
    }

    /// The caller's limits, and its place among the requests in flight.
    pub(crate) fn admit(&self, caller: &Caller) -> Result<(CallerLimits, Lease), Refusal> {
        let limits = self
            .caller_limits
            .get(&*caller.id)
            .copied()
            .unwrap_or(self.limits);
        self.admission
            .try_acquire(&caller.partition, limits.max_concurrent_requests)
            .map(|lease| (limits, lease))
    }
}

/// A caller ID or permission name: not blank, at most 256 UTF-16 units, no control characters.
fn valid_identifier(value: &str) -> bool {
    !value.trim().is_empty()
        && value.encode_utf16().count() <= 256
        && !value.chars().any(char::is_control)
}
