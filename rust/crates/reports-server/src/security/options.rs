use std::{collections::HashSet, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use jiff::Timestamp;
use reports_core::{
    TimeSpan,
    config::{Config, ConfigError},
};

use super::{CONVERT, DIAGNOSTICS, TENANTS, valid_identifier};
use crate::settings::StartupError;

/// `ReportsServer`: identity and admission. Read once; a change needs a restart.
#[derive(Debug)]
pub(crate) struct SecurityOptions {
    pub(super) mode: AuthenticationMode,
    pub(super) api_keys: Vec<ApiKeyOptions>,
    pub(super) jwt: JwtOptions,
    pub(super) max_concurrent_requests: usize,
    pub(super) limits: CallerLimits,
    pub(super) callers: Vec<(String, CallerLimits)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AuthenticationMode {
    None,
    ApiKey,
    JwtBearer,
}

#[derive(Debug, Clone)]
pub(super) struct ApiKeyOptions {
    pub(super) id: String,
    /// SHA-256 of the whole credential, its ID included.
    pub(super) hash: [u8; 32],
    pub(super) caller_id: String,
    pub(super) permissions: Vec<String>,
    pub(super) expires_at: Option<Timestamp>,
    pub(super) enabled: bool,
}

#[derive(Debug, Clone)]
pub(super) struct JwtOptions {
    pub(super) authority: String,
    pub(super) audience: String,
    pub(super) permission_claim_type: String,
    pub(super) required_permission: String,
    pub(super) tenants_permission: String,
    pub(super) caller_id_claim_type: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CallerLimits {
    pub(crate) max_concurrent_requests: usize,
    pub(crate) max_request_body_bytes: u64,
    /// Covers reading the body, queueing, rendering, and streaming the response.
    pub(crate) request_timeout: Duration,
}

impl SecurityOptions {
    pub(super) fn from_config(config: &Config) -> Result<Self, StartupError> {
        const AUTHENTICATION: &str = "ReportsServer:Authentication";
        let mode = match config.get(&format!("{AUTHENTICATION}:Mode")) {
            Some("None") => AuthenticationMode::None,
            Some("ApiKey") => AuthenticationMode::ApiKey,
            Some("JwtBearer") => AuthenticationMode::JwtBearer,
            other => {
                return Err(StartupError::invalid(format!(
                    "Configure ReportsServer:Authentication:Mode as ApiKey or JwtBearer. Explicitly select None only when anonymous access is intended. It is '{}'.",
                    other.unwrap_or_default()
                )));
            }
        };
        let api_keys = if mode == AuthenticationMode::ApiKey {
            read_api_keys(config, &format!("{AUTHENTICATION}:ApiKeys"))?
        } else {
            Vec::new()
        };
        let jwt = JwtOptions::from_config(config, &format!("{AUTHENTICATION}:Jwt"));
        if mode == AuthenticationMode::JwtBearer {
            jwt.validate()?;
        }

        let max_concurrent_requests: i32 = config.number(
            "ReportsServer:MaxConcurrentRequests",
            128,
            |requests| (1..=100_000).contains(&requests),
            "ReportsServer:MaxConcurrentRequests must be between 1 and 100000.",
        )?;
        let limits = CallerLimits::read(config, "ReportsServer:Limits", CallerLimits::DEFAULT)?;
        let mut callers = Vec::new();
        let mut seen = HashSet::new();
        for index in config.children("ReportsServer:Callers") {
            let key = format!("ReportsServer:Callers:{index}");
            let id = config.get(&format!("{key}:CallerId")).unwrap_or_default();
            if !valid_identifier(id) || !seen.insert(id) {
                return Err(StartupError::invalid(
                    "Caller policies require unique, non-empty CallerId values.",
                ));
            }
            let own = CallerLimits::read(config, &format!("{key}:Limits"), limits)?;
            callers.push((id.to_owned(), own));
        }
        Ok(Self {
            mode,
            api_keys,
            jwt,
            max_concurrent_requests: usize::try_from(max_concurrent_requests).unwrap_or(1),
            limits,
            callers,
        })
    }
}

fn read_api_keys(config: &Config, section: &str) -> Result<Vec<ApiKeyOptions>, StartupError> {
    let mut keys = Vec::new();
    let mut ids = HashSet::new();
    for index in config.children(section) {
        let key = format!("{section}:{index}");
        let text = |name: &str| config.get(&format!("{key}:{name}")).unwrap_or_default();
        let (id, caller_id) = (text("Id"), text("CallerId"));
        let permissions = config.list(&format!("{key}:Permissions"));
        let url_safe = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_');
        if !(1..=64).contains(&id.len())
            || !id.bytes().all(url_safe)
            || !ids.insert(id.to_owned())
            || !valid_identifier(caller_id)
            || permissions
                .iter()
                .any(|permission| permission.trim().is_empty())
        {
            return Err(StartupError::invalid(
                "API keys require unique URL-safe identifiers, a caller identity, and valid permissions.",
            ));
        }
        let hash = STANDARD
            .decode(text("Hash").split_ascii_whitespace().collect::<String>())
            .ok()
            .and_then(|hash| hash.try_into().ok())
            .ok_or_else(|| {
                StartupError::invalid(
                    "Every API key Hash must be a base64-encoded SHA-256 verifier.",
                )
            })?;
        let expires_key = format!("{key}:ExpiresAt");
        let expires_at = match config.get(&expires_key).map(str::trim) {
            None | Some("") => None,
            Some(value) => Some(parse_time(value).ok_or_else(|| ConfigError::Value {
                key: expires_key,
                value: value.to_owned(),
            })?),
        };
        keys.push(ApiKeyOptions {
            id: id.to_owned(),
            hash,
            caller_id: caller_id.to_owned(),
            permissions,
            expires_at,
            enabled: config.flag(&format!("{key}:Enabled"), true)?,
        });
    }
    if keys.is_empty() {
        return Err(StartupError::invalid(
            "ApiKey authentication requires at least one configured key.",
        ));
    }
    Ok(keys)
}

/// ISO 8601. A time without an offset is UTC.
fn parse_time(text: &str) -> Option<Timestamp> {
    text.parse().ok().or_else(|| {
        let local: jiff::civil::DateTime = text.parse().ok()?;
        format!("{local}Z").parse().ok()
    })
}

impl JwtOptions {
    fn from_config(config: &Config, section: &str) -> Self {
        let text = |name: &str, default: &str| {
            config
                .get(&format!("{section}:{name}"))
                .unwrap_or(default)
                .to_owned()
        };
        Self {
            authority: text("Authority", ""),
            audience: text("Audience", ""),
            permission_claim_type: text("PermissionClaimType", "roles"),
            required_permission: text("RequiredPermission", CONVERT),
            tenants_permission: text("TenantsPermission", TENANTS),
            caller_id_claim_type: text("CallerIdClaimType", "sub"),
        }
    }

    fn validate(&self) -> Result<(), StartupError> {
        let trusted = reqwest::Url::parse(&self.authority).is_ok_and(|url| {
            url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none_or(str::is_empty)
                && url.fragment().is_none_or(str::is_empty)
        });
        // An incoming token must not be able to name a claim the server makes itself.
        let reserved = |name: &str| {
            name.get(..13)
                .is_some_and(|start| start.eq_ignore_ascii_case("atli.reports."))
        };
        if !trusted
            || self.audience.trim().is_empty()
            || ![
                &self.caller_id_claim_type,
                &self.permission_claim_type,
                &self.required_permission,
                &self.tenants_permission,
            ]
            .into_iter()
            .all(|value| valid_identifier(value))
            || reserved(&self.caller_id_claim_type)
            || reserved(&self.permission_claim_type)
        {
            return Err(StartupError::invalid(
                "JwtBearer authentication requires an HTTPS Authority, an Audience, and valid caller/permission claim settings.",
            ));
        }
        // Otherwise every caller that may convert, or every operator who may read diagnostics,
        // could delete tenants' renderers.
        if self.tenants_permission == self.required_permission
            || self.tenants_permission == DIAGNOSTICS
        {
            return Err(StartupError::invalid(format!(
                "ReportsServer:Authentication:Jwt:TenantsPermission must differ from Jwt:RequiredPermission and from {DIAGNOSTICS}."
            )));
        }
        Ok(())
    }
}

impl CallerLimits {
    const DEFAULT: Self = Self {
        max_concurrent_requests: 4,
        max_request_body_bytes: 10 * 1024 * 1024,
        request_timeout: Duration::from_secs(90),
    };

    fn read(config: &Config, section: &str, defaults: Self) -> Result<Self, ConfigError> {
        const RULE: &str = "Caller limits require 1-10000 concurrent requests, 1-2147483647 body bytes, and a timeout between 1ms and 24h.";
        let key = |name: &str| format!("{section}:{name}");
        let ticks = i64::try_from(defaults.request_timeout.as_nanos() / 100);
        let request_timeout = config.time(
            &key("RequestTimeout"),
            TimeSpan::from_ticks(ticks.unwrap_or(i64::MAX)),
            |time| time >= TimeSpan::from_millis(1) && time <= TimeSpan::from_secs(86_400),
            RULE,
        )?;
        let bytes = key("MaxRequestBodyBytes");
        let limits = Self {
            max_concurrent_requests: config.number(
                &key("MaxConcurrentRequestsPerCaller"),
                defaults.max_concurrent_requests,
                |requests| (1..=10_000).contains(&requests),
                RULE,
            )?,
            max_request_body_bytes: config.number(
                &bytes,
                defaults.max_request_body_bytes,
                |bytes| (1..=2_147_483_647).contains(&bytes),
                RULE,
            )?,
            request_timeout: request_timeout.limit().unwrap_or_default(),
        };
        if config.get(&bytes).is_some() && limits.max_request_body_bytes < 1024 {
            tracing::warn!(
                target: "Atli.Reports.Server",
                "{bytes} is {}, in bytes. Nearly every document is larger, and gets a 413.",
                limits.max_request_body_bytes
            );
        }
        Ok(limits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(settings: &[(&str, &str)]) -> Result<SecurityOptions, StartupError> {
        let mut config = Config::default();
        for (key, value) in settings {
            config.set(&format!("ReportsServer:{key}"), value);
        }
        SecurityOptions::from_config(&config)
    }

    #[test]
    fn callers_inherit_the_limits_they_do_not_override() {
        let options = read(&[
            ("Authentication:Mode", "None"),
            ("Limits:RequestTimeout", "00:00:10"),
            ("Callers:0:CallerId", "billing"),
            ("Callers:0:Limits:MaxRequestBodyBytes", "64"),
        ])
        .unwrap();
        assert_eq!(options.max_concurrent_requests, 128);
        assert_eq!(options.limits.max_concurrent_requests, 4);
        let (caller, limits) = &options.callers[0];
        assert_eq!(caller, "billing");
        assert_eq!(limits.max_request_body_bytes, 64);
        assert_eq!(limits.request_timeout, Duration::from_secs(10));
        assert_eq!(limits.max_concurrent_requests, 4);
    }

    #[test]
    fn invalid_settings_fail_with_the_dotnet_messages() {
        let hash = STANDARD.encode([1; 32]);
        let key = |changes: &[(&str, &str)]| {
            let mut settings = vec![
                ("Authentication:Mode", "ApiKey"),
                ("Authentication:ApiKeys:0:Id", "a"),
                ("Authentication:ApiKeys:0:Hash", &hash),
                ("Authentication:ApiKeys:0:CallerId", "c"),
                ("Callers:0:CallerId", "c"),
            ];
            settings.extend_from_slice(changes);
            read(&settings).map(drop).map_err(|error| error.to_string())
        };
        assert_eq!(key(&[]), Ok(()));
        assert_eq!(
            key(&[("Authentication:ApiKeys:0:ExpiresAt", "2027-01-01")]),
            Ok(())
        );
        for (change, message) in [
            (
                ("Authentication:ApiKeys:0:Hash", "invalid"),
                "Every API key Hash",
            ),
            (
                ("Authentication:ApiKeys:0:Id", "a.b"),
                "API keys require unique",
            ),
            (
                ("Authentication:ApiKeys:0:CallerId", " "),
                "API keys require unique",
            ),
            (
                ("Authentication:ApiKeys:0:Permissions:0", ""),
                "API keys require unique",
            ),
            (
                ("Authentication:ApiKeys:0:ExpiresAt", "soon"),
                "Failed to convert",
            ),
            (
                ("Authentication:ApiKeys:0:Enabled", "maybe"),
                "Failed to convert",
            ),
            (
                ("Authentication:Mode", "apikey"),
                "Configure ReportsServer:Authentication:Mode",
            ),
            (
                ("Limits:RequestTimeout", "00:00:00"),
                "Caller limits require",
            ),
            (
                ("Limits:RequestTimeout", "-00:00:00.001"),
                "Caller limits require",
            ),
            (("Limits:RequestTimeout", "90"), "Caller limits require"),
            (("Limits:RequestTimeout", "90s"), "Failed to convert"),
            (("Limits:MaxRequestBodyBytes", "-1"), "Failed to convert"),
            (("Limits:MaxRequestBodyBytes", "10MB"), "Failed to convert"),
            (
                ("Limits:MaxConcurrentRequestsPerCaller", "0"),
                "Caller limits require",
            ),
            (
                ("Callers:0:Limits:RequestTimeout", "90"),
                "Caller limits require",
            ),
            (("Limits:MaxRequestBodyBytes", "0"), "Caller limits require"),
            (
                ("MaxConcurrentRequests", "0"),
                "ReportsServer:MaxConcurrentRequests must",
            ),
            (("Callers:0:CallerId", ""), "Caller policies require"),
        ] {
            let message_found = key(&[change]).unwrap_err();
            assert!(
                message_found.starts_with(message),
                "{change:?}: {message_found}"
            );
            let (key, value) = change;
            if key.contains("Limits:") || key.contains("Requests") || key.ends_with("Mode") {
                assert!(
                    message_found.contains(&format!("ReportsServer:{key}"))
                        && message_found.contains(&format!("'{value}'")),
                    "{message_found}"
                );
            }
        }
        assert!(read(&[]).is_err());
        assert!(read(&[("Authentication:Mode", "ApiKey")]).is_err());
    }

    #[test]
    fn jwt_settings_are_checked() {
        let jwt = |changes: &[(&str, &str)]| {
            let mut settings = vec![
                ("Authentication:Mode", "JwtBearer"),
                ("Authentication:Jwt:Authority", "https://identity.test/"),
                ("Authentication:Jwt:Audience", "reports"),
            ];
            settings.extend_from_slice(changes);
            read(&settings).is_ok()
        };
        assert!(jwt(&[]));
        for change in [
            ("Authentication:Jwt:Authority", "http://identity.test"),
            ("Authentication:Jwt:Authority", "https://user@identity.test"),
            ("Authentication:Jwt:Authority", "https://identity.test?x=1"),
            ("Authentication:Jwt:Audience", " "),
            (
                "Authentication:Jwt:CallerIdClaimType",
                "ATLI.reports.caller",
            ),
            ("Authentication:Jwt:TenantsPermission", "reports.convert"),
            (
                "Authentication:Jwt:TenantsPermission",
                "reports.diagnostics",
            ),
        ] {
            assert!(!jwt(&[change]), "{change:?}");
        }
    }
}
