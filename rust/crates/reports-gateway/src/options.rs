use std::{collections::HashSet, sync::Arc};

use reports_core::{
    TimeSpan,
    config::{Config, ConfigError},
};
use reports_hosting::{
    RecordStoreKind, RecordStoreOptions, RendererRecord, Secret, address, tenant_id, tenant_prefix,
};
use url::Url;

const SECTION: &str = "ReportsServer:Gateway";

/// The header a caller names its tenant in. Only a selector: it is checked against the caller's
/// membership and never names a tenant the caller does not belong to.
pub const TENANT_HEADER: &str = "X-Reports-Tenant";

/// The tenant ID readiness looks up to see whether the record store answers. No caller and no
/// configured renderer may name it, so no conversion is ever routed to it.
pub(crate) const READINESS_PROBE: &str = "readiness-probe";

/// Why gateway mode cannot start.
#[derive(Debug, Clone, thiserror::Error)]
pub enum GatewayError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// The first invalid setting.
    #[error("{0}")]
    Invalid(String),
}

fn invalid<T>(message: impl Into<String>) -> Result<T, GatewayError> {
    Err(GatewayError::Invalid(message.into()))
}

/// `ReportsServer:Mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerMode {
    /// The default: the engine converts in this process.
    Integrated,
    /// Each conversion goes to its tenant's renderer; no engine and no browser run here.
    Gateway,
}

impl ServerMode {
    pub fn from_config(config: &Config) -> Result<Self, GatewayError> {
        match config.get("ReportsServer:Mode") {
            None | Some("" | "Integrated") => Ok(Self::Integrated),
            Some("Gateway") => Ok(Self::Gateway),
            Some(other) => invalid(format!(
                "ReportsServer:Mode must be Integrated (the default) or Gateway. It is '{other}'."
            )),
        }
    }
}

/// Gateway mode's settings, `ReportsServer:Gateway`, validated.
#[derive(Debug, Clone)]
pub(crate) struct GatewayOptions {
    pub(crate) tenants: Vec<CallerTenants>,
    pub(crate) records: RecordsOptions,
    /// `None` for `Provisioning:Mode=None`.
    pub(crate) provisioning: Option<ProvisioningOptions>,
    /// The deadline of one forwarded conversion, to the PDF's last byte.
    pub(crate) renderer_timeout: TimeSpan,
    pub(crate) max_pdf_bytes: u64,
    /// Conversions in flight per tenant in this replica, across its callers.
    pub(crate) max_concurrent_requests_per_tenant: u32,
    /// How many replicas send conversions to the same renderers.
    pub(crate) replicas: u32,
    pub(crate) max_new_tenant_lookups_per_caller_per_second: u32,
    pub(crate) allow_http_renderers: bool,
}

/// One caller's product tenants: those it lists, and every valid tenant ID under its prefixes.
#[derive(Debug, Clone)]
pub(crate) struct CallerTenants {
    pub(crate) caller_id: String,
    pub(crate) tenants: Vec<String>,
    pub(crate) prefixes: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct RecordsOptions {
    pub(crate) store: RecordsStore,
    pub(crate) cache_duration: TimeSpan,
}

#[derive(Debug, Clone)]
pub(crate) enum RecordsStore {
    /// `Configuration`: the renderers listed in the gateway's own settings.
    Configuration(Vec<Arc<RendererRecord>>),
    /// `File` or `KeyVault`.
    External(RecordStoreOptions),
}

#[derive(Debug, Clone)]
pub(crate) struct ProvisioningOptions {
    pub(crate) url: Url,
    pub(crate) api_key: Secret,
    pub(crate) timeout: TimeSpan,
    pub(crate) max_concurrent_deletes_per_caller: u32,
}

/// The settings under one configuration path.
struct Section<'a> {
    config: &'a Config,
    path: String,
}

impl<'a> Section<'a> {
    fn key(&self, name: &str) -> String {
        format!("{}:{name}", self.path)
    }

    fn text(&self, name: &str) -> String {
        self.config
            .get(&self.key(name))
            .unwrap_or_default()
            .to_owned()
    }

    fn child(&self, name: &str) -> Self {
        Section {
            config: self.config,
            path: self.key(name),
        }
    }

    fn items(&self, name: &str) -> Vec<Section<'a>> {
        let list = self.child(name);
        self.config
            .children(&list.path)
            .iter()
            .map(|index| list.child(index))
            .collect()
    }

    fn list(&self, name: &str) -> Vec<String> {
        self.config.list(&self.key(name))
    }

    /// An integer within `min..=max`, or the message naming the setting.
    fn between(
        &self,
        name: &str,
        default: i64,
        (min, max): (i64, i64),
        range: &str,
    ) -> Result<i64, GatewayError> {
        let key = self.key(name);
        let rule = format!("{key} must be between {range}.");
        Ok(self
            .config
            .number(&key, default, |value| (min..=max).contains(&value), &rule)?)
    }

    fn time(
        &self,
        name: &str,
        default: i64,
        allowed: impl FnOnce(TimeSpan) -> bool,
        rule: &str,
    ) -> Result<TimeSpan, ConfigError> {
        let key = self.key(name);
        let rule = format!("{key} must be {rule}.");
        self.config
            .time(&key, TimeSpan::from_secs(default), allowed, &rule)
    }

    fn count(&self, name: &str, default: i64, max: i64) -> Result<u32, GatewayError> {
        let value = self.between(name, default, (1, max), &format!("1 and {max}"))?;
        Ok(u32::try_from(value).unwrap_or(u32::MAX))
    }
}

impl GatewayOptions {
    /// Reads and validates the section; the error names the first invalid setting.
    pub(crate) fn from_config(config: &Config) -> Result<Self, GatewayError> {
        let section = Section {
            config,
            path: SECTION.to_owned(),
        };
        if config.exists(&section.key("Wake")) {
            return invalid(
                "ReportsServer:Gateway:Wake was removed. Renderer ports must activate OnDemand; migrate existing Manual ports and remove the Wake section before upgrading the gateway.",
            );
        }
        if config.get(&section.key("TenantHeader")).is_some() {
            return invalid(format!(
                "ReportsServer:Gateway:TenantHeader was removed. Use the {TENANT_HEADER} header and remove the setting."
            ));
        }

        let tenants: Vec<_> = section
            .items("Tenants")
            .iter()
            .map(|caller| CallerTenants {
                caller_id: caller.text("CallerId"),
                tenants: caller.list("Tenants"),
                prefixes: caller.list("TenantPrefixes"),
            })
            .collect();
        validate_tenants(&tenants)?;
        let allow_http_renderers = config.flag(&section.key("AllowHttpRenderers"), false)?;
        let records = RecordsOptions::read(&section.child("Records"), allow_http_renderers)?;
        let provisioning = ProvisioningOptions::read(
            &section.child("Provisioning"),
            &records,
            allow_http_renderers,
        )?;
        let renderer_timeout = section.time(
            "RendererTimeout",
            90,
            |time| time > TimeSpan::ZERO && time <= TimeSpan::from_secs(86_400),
            "positive and at most 24 hours",
        )?;
        let max_pdf_bytes = section.between(
            "MaxPdfBytes",
            256 << 20,
            (1024, 64 << 30),
            "1024 bytes and 64 GiB",
        )?;
        let options = Self {
            tenants,
            records,
            provisioning,
            renderer_timeout,
            max_pdf_bytes: max_pdf_bytes.unsigned_abs(),
            max_concurrent_requests_per_tenant: section.count(
                "MaxConcurrentRequestsPerTenant",
                8,
                10_000,
            )?,
            replicas: section.count("Replicas", 1, 1000)?,
            max_new_tenant_lookups_per_caller_per_second: section.count(
                "MaxNewTenantLookupsPerCallerPerSecond",
                20,
                10_000,
            )?,
            allow_http_renderers,
        };

        // Without authentication every caller is "anonymous", so whoever reaches the gateway
        // converts as that caller's tenants.
        if config.get("ReportsServer:Authentication:Mode") == Some("None")
            && !config.flag(&section.key("AllowAnonymousCallers"), false)?
        {
            return invalid(
                "Gateway mode needs authenticated callers: set ReportsServer:Authentication:Mode to ApiKey or JwtBearer. For development only, ReportsServer:Gateway:AllowAnonymousCallers=true admits every caller as 'anonymous'.",
            );
        }
        Ok(options)
    }

    /// A tenant's limit in this replica when its renderer admits `admitted` requests at once: this
    /// replica's share, rounded down so that the replicas' shares add up to no more, but at least 1.
    pub(crate) fn tenant_limit(&self, admitted: Option<i32>) -> u32 {
        let limit = self.max_concurrent_requests_per_tenant;
        admitted.map_or(limit, |requests| {
            limit.min((requests.unsigned_abs() / self.replicas).max(1))
        })
    }
}

fn validate_tenants(callers: &[CallerTenants]) -> Result<(), GatewayError> {
    if callers.is_empty() {
        return invalid(
            "Gateway mode needs ReportsServer:Gateway:Tenants: each authenticated CallerId and its product tenants or tenant prefixes.",
        );
    }
    let mut ids = HashSet::new();
    for caller in callers {
        let id = &caller.caller_id;
        if id.trim().is_empty()
            || id.encode_utf16().count() > 256
            || id.contains(char::is_control)
            || !ids.insert(id)
        {
            return invalid(
                "ReportsServer:Gateway:Tenants entries need unique, non-empty CallerId values.",
            );
        }
        let setting = format!("ReportsServer:Gateway:Tenants for caller '{id}'");
        if caller.tenants.is_empty() && caller.prefixes.is_empty() {
            return invalid(format!(
                "{setting} needs at least one tenant ID in Tenants or one prefix in TenantPrefixes."
            ));
        }
        let mut tenants = HashSet::new();
        if !caller
            .tenants
            .iter()
            .all(|tenant| tenant_id::is_valid(tenant) && tenants.insert(tenant.as_str()))
        {
            return invalid(format!(
                "{setting} must list distinct tenant IDs: 1 to 63 lowercase letters, digits, and hyphens, starting with a letter or digit."
            ));
        }
        if tenants.contains(READINESS_PROBE) {
            return invalid(format!(
                "{setting} names the tenant ID '{READINESS_PROBE}', which readiness reserves."
            ));
        }
        let mut prefixes = HashSet::new();
        if !caller
            .prefixes
            .iter()
            .all(|prefix| tenant_prefix::is_valid(prefix) && prefixes.insert(prefix))
        {
            return invalid(format!(
                "{setting} must list distinct TenantPrefixes: 2 to {} lowercase letters, digits, and hyphens, starting with a letter or digit and ending with a hyphen.",
                tenant_prefix::MAX_LENGTH
            ));
        }
        if let Some(reserved) = caller
            .prefixes
            .iter()
            .find(|prefix| tenant_prefix::owns(prefix, READINESS_PROBE))
        {
            return invalid(format!(
                "{setting} has the tenant prefix '{reserved}', which owns the tenant ID '{READINESS_PROBE}' that readiness reserves."
            ));
        }
    }
    validate_prefix_owners(callers)
}

/// A prefix's tenants are its caller's alone, so no other caller's prefix may overlap it. They are
/// also managed through the prefix: the provisioning service retires and deletes the renderer of
/// every tenant under a prefix it serves, and the gateway never has it create a listed tenant's. A
/// listed tenant under a prefix, even its own caller's, would lose its renderer for good.
fn validate_prefix_owners(callers: &[CallerTenants]) -> Result<(), GatewayError> {
    for (index, owner) in callers.iter().enumerate() {
        let owner_id = &owner.caller_id;
        for prefix in &owner.prefixes {
            for (other_index, other) in callers.iter().enumerate() {
                let other_id = &other.caller_id;
                if let Some(listed) = other
                    .tenants
                    .iter()
                    .find(|tenant| tenant_prefix::owns(prefix, tenant))
                {
                    let conflict = if index == other_index {
                        format!("which is under its own tenant prefix '{prefix}'")
                    } else {
                        format!(
                            "which is under the tenant prefix '{prefix}' of caller '{owner_id}'"
                        )
                    };
                    return invalid(format!(
                        "ReportsServer:Gateway:Tenants for caller '{other_id}' lists the tenant ID '{listed}', {conflict}. A prefix's tenants are managed through the prefix, where the provisioning service creates, retires, and deletes their renderers, so no caller may list one."
                    ));
                }
                if index == other_index {
                    continue;
                }
                if let Some(overlapping) = other
                    .prefixes
                    .iter()
                    .find(|other| tenant_prefix::overlap(prefix, other))
                {
                    return invalid(format!(
                        "ReportsServer:Gateway:Tenants for callers '{owner_id}' and '{other_id}' have the tenant prefixes '{prefix}' and '{overlapping}', which overlap: one starts with the other, so both callers would own the same tenants."
                    ));
                }
            }
        }
    }
    Ok(())
}

const CONFIGURATION_STORE: &str = "Configuration";

impl RecordsOptions {
    fn read(section: &Section<'_>, allow_http: bool) -> Result<Self, GatewayError> {
        let store = section.text("Store");
        let renderers = section.items("Renderers");
        let store = if store == CONFIGURATION_STORE {
            RecordsStore::Configuration(read_renderers(&renderers, allow_http)?)
        } else {
            let options = RecordStoreOptions {
                store,
                path: section.text("Path"),
                vault_uri: section.text("VaultUri"),
                managed_identity_client_id: section.text("ManagedIdentityClientId"),
            };
            let _: RecordStoreKind = options.validate().map_err(|error| {
                GatewayError::Invalid(format!(
                    "ReportsServer:Gateway:Records configuration is invalid: {error}"
                ))
            })?;
            if !renderers.is_empty() {
                return invalid(
                    "ReportsServer:Gateway:Records:Renderers applies only to Records:Store=Configuration.",
                );
            }
            RecordsStore::External(options)
        };
        let cache_duration = section.time(
            "CacheDuration",
            30,
            |time| time >= TimeSpan::ZERO && time <= TimeSpan::from_secs(3600),
            "between zero and one hour",
        )?;
        Ok(Self {
            store,
            cache_duration,
        })
    }
}

fn read_renderers(
    entries: &[Section<'_>],
    allow_http: bool,
) -> Result<Vec<Arc<RendererRecord>>, GatewayError> {
    if entries.is_empty() {
        return invalid(
            "ReportsServer:Gateway:Records:Store=Configuration needs at least one entry in Records:Renderers.",
        );
    }
    let mut records: Vec<Arc<RendererRecord>> = Vec::new();
    for entry in entries {
        let tenant_id = entry.text("TenantId");
        if !tenant_id::is_valid(&tenant_id)
            || tenant_id == READINESS_PROBE
            || records.iter().any(|record| record.tenant_id == tenant_id)
        {
            return invalid(format!(
                "ReportsServer:Gateway:Records:Renderers need distinct, valid TenantId values other than '{READINESS_PROBE}'."
            ));
        }
        let Some(url) = address::parse_http(&entry.text("Url"))
            .filter(|url| address::is_service_base(url, allow_http))
        else {
            return invalid(format!(
                "The renderer Url for tenant '{tenant_id}' must be an absolute https address without credentials, query, or fragment{}",
                http_hint(allow_http)
            ));
        };
        let api_key = Secret::new(entry.text("ApiKey"));
        if !api_key.is_header_safe() {
            return invalid(format!(
                "The renderer for tenant '{tenant_id}' needs its ApiKey: printable ASCII without spaces, at most 1024 characters."
            ));
        }
        let sandbox_id = entry.config.get(&entry.key("SandboxId")).map(str::to_owned);
        if sandbox_id.as_ref().is_some_and(|id| {
            !(1..=128).contains(&id.len())
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        }) {
            return invalid(format!(
                "The renderer SandboxId for tenant '{tenant_id}' must be letters, digits, hyphens, and underscores."
            ));
        }
        let max_concurrent_requests = entry
            .config
            .parse::<i32>(&entry.key("MaxConcurrentRequests"))?;
        if let Some(requests) = max_concurrent_requests.filter(|requests| *requests < 1) {
            return invalid(format!(
                "The renderer MaxConcurrentRequests for tenant '{tenant_id}' must be at least 1. {} is '{requests}'.",
                entry.key("MaxConcurrentRequests")
            ));
        }
        records.push(Arc::new(RendererRecord {
            tenant_id,
            url,
            api_key,
            sandbox_id,
            disk_image_id: None,
            created_at: None,
            max_concurrent_requests,
        }));
    }
    Ok(records)
}

const fn http_hint(allow_http: bool) -> &'static str {
    if allow_http {
        " (http is allowed)."
    } else {
        "; http needs AllowHttpRenderers=true."
    }
}

impl ProvisioningOptions {
    fn read(
        section: &Section<'_>,
        records: &RecordsOptions,
        allow_http: bool,
    ) -> Result<Option<Self>, GatewayError> {
        let on_demand = match section.config.get(&section.key("Mode")) {
            None | Some("None") => false,
            Some("OnDemand") => true,
            Some(other) => {
                return invalid(format!(
                    "ReportsServer:Gateway:Provisioning:Mode must be None (the default) or OnDemand. It is '{other}'."
                ));
            }
        };
        let timeout = section.time(
            "Timeout",
            60,
            |time| time > TimeSpan::ZERO && time <= TimeSpan::from_secs(600),
            "positive and at most 10 minutes",
        )?;
        let max_concurrent_deletes_per_caller =
            section.count("MaxConcurrentDeletesPerCaller", 2, 100)?;
        if !on_demand {
            return Ok(None);
        }
        // Over http, the gateway's credential for the service would travel in clear.
        let Some(url) = address::parse_http(&section.text("Url"))
            .filter(|url| address::is_service_base(url, allow_http))
        else {
            return invalid(format!(
                "ReportsServer:Gateway:Provisioning:Mode=OnDemand needs Provisioning:Url, the provisioning service's absolute https address without credentials, query, or fragment{}",
                http_hint(allow_http)
            ));
        };
        let api_key = Secret::new(section.text("ApiKey"));
        if !api_key.is_header_safe() {
            return invalid(
                "ReportsServer:Gateway:Provisioning:Mode=OnDemand needs Provisioning:ApiKey, the gateway's credential for the provisioning service.",
            );
        }
        if matches!(records.store, RecordsStore::Configuration(_)) {
            return invalid(
                "ReportsServer:Gateway:Provisioning:Mode=OnDemand needs a record store the provisioning service writes: File or KeyVault.",
            );
        }
        Ok(Some(Self {
            url,
            api_key,
            timeout,
            max_concurrent_deletes_per_caller,
        }))
    }
}
