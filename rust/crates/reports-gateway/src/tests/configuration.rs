use std::sync::atomic::{AtomicUsize, Ordering};

use reports_core::HealthStatus;
use reports_hosting::test_support::closed_url;

use super::*;
use crate::{ServerMode, options::GatewayOptions};

const URL: &str = "https://acme.renderers.example.test/";

fn valid() -> Vec<String> {
    one_tenant(URL)
}

fn with<'a>(base: &'a [String], more: &[&'a str]) -> Vec<&'a str> {
    let mut settings = strs(base);
    settings.extend(more);
    settings
}

#[tokio::test]
async fn valid_settings_build_a_gateway() {
    let gateway = Gateway::from_config(&config(&strs(&valid()))).unwrap();
    assert!(!gateway.has_tenant_endpoints());
    assert_eq!(gateway.options.max_concurrent_requests_per_tenant, 8);
    assert_eq!(gateway.options.max_pdf_bytes, 268_435_456);
    let mut callers = caller(0, "app", &["acme"], &[]);
    for store in [
        ["Records:Store=file", "Records:Path=/tmp"],
        [
            "Records:Store=KEYVAULT",
            "Records:VaultUri=https://contoso.vault.azure.net/",
        ],
    ] {
        let settings = with(&callers, &store);
        assert!(Gateway::from_config(&config(&settings)).is_ok());
    }
    callers.extend([
        "Records:Store=File".into(),
        "Records:Path=/tmp".into(),
        "Provisioning:Mode=OnDemand".into(),
        "Provisioning:Url=https://provisioner.example.test/".into(),
        "Provisioning:ApiKey=gateway.0123".into(),
    ]);
    let gateway = Gateway::from_config(&config(&strs(&callers))).unwrap();
    assert!(gateway.has_tenant_endpoints());
    // Credentials stay out of the settings' text.
    assert!(!format!("{:?}", gateway.options).contains("gateway.0123"));
}

#[test]
fn the_mode_is_integrated_unless_it_is_gateway() {
    let mode = |settings: &[&str]| ServerMode::from_config(&config(settings));
    assert_eq!(mode(&[]).unwrap(), ServerMode::Integrated);
    assert_eq!(
        mode(&["ReportsServer:Mode="]).unwrap(),
        ServerMode::Integrated
    );
    assert_eq!(
        mode(&["ReportsServer:Mode=Gateway"]).unwrap(),
        ServerMode::Gateway
    );
    for other in ["gateway", "Proxy"] {
        assert_eq!(
            mode(&[&format!("ReportsServer:Mode={other}")])
                .unwrap_err()
                .to_string(),
            format!(
                "ReportsServer:Mode must be Integrated (the default) or Gateway. It is '{other}'."
            )
        );
    }
}

#[test]
fn invalid_settings_fail_naming_the_setting() {
    let base = valid();
    for (setting, named) in [
        ("Tenants:0:CallerId=", "CallerId"),
        ("Tenants:0:Tenants:0=Acme", "tenant IDs"),
        ("Tenants:0:Tenants:1=acme", "distinct"),
        ("Tenants:1:CallerId=anonymous", "unique"),
        ("Tenants:0:Tenants:1=readiness-probe", "reserves"),
        ("Records:Renderers:0:TenantId=readiness-probe", "TenantId"),
        ("TenantHeader=X-Reports-Tenant", "TenantHeader was removed"),
        ("TenantHeader=", "TenantHeader was removed"),
        ("Records:Store=", "Records configuration"),
        ("Records:Store=Redis", "Records configuration"),
        ("Records:Store=File", "needs Path"),
        ("Records:Store=KeyVault", "needs VaultUri"),
        ("Records:CacheDuration=-00:00:01", "CacheDuration"),
        ("Records:CacheDuration=01:00:01", "CacheDuration"),
        ("Records:CacheDuration=soon", "Records:CacheDuration"),
        ("Records:Renderers:0:TenantId=ACME", "TenantId"),
        (
            "Records:Renderers:0:Url=http://acme.example.test/",
            "http needs AllowHttpRenderers=true.",
        ),
        (
            "Records:Renderers:0:Url=https://user:secret@acme.example.test/",
            "Url",
        ),
        (
            "Records:Renderers:0:Url=https://acme.example.test/?key=1",
            "Url",
        ),
        ("Records:Renderers:0:Url=renderers/acme", "Url"),
        ("Records:Renderers:0:ApiKey=", "ApiKey"),
        ("Records:Renderers:0:ApiKey=two words", "ApiKey"),
        ("Records:Renderers:0:SandboxId=../x", "SandboxId"),
        ("Records:Renderers:0:SandboxId=", "SandboxId"),
        (
            "Records:Renderers:0:MaxConcurrentRequests=0",
            "MaxConcurrentRequests",
        ),
        ("Wake:Mode=None", "Wake was removed"),
        ("Wake:Timeout=00:00:00", "Wake was removed"),
        ("RendererTimeout=00:00:00", "RendererTimeout"),
        ("RendererTimeout=1.00:00:01", "RendererTimeout"),
        ("MaxPdfBytes=1023", "between 1024 bytes and 64 GiB"),
        (
            "MaxConcurrentRequestsPerTenant=0",
            "MaxConcurrentRequestsPerTenant must be between 1 and 10000",
        ),
        ("Replicas=0", "Replicas must be between 1 and 1000"),
        ("Replicas=1001", "Replicas"),
        (
            "MaxNewTenantLookupsPerCallerPerSecond=0",
            "MaxNewTenantLookupsPerCallerPerSecond",
        ),
        (
            "MaxNewTenantLookupsPerCallerPerSecond=10001",
            "MaxNewTenantLookupsPerCallerPerSecond",
        ),
        (
            "Provisioning:MaxConcurrentDeletesPerCaller=0",
            "Provisioning:MaxConcurrentDeletesPerCaller must be between 1 and 100",
        ),
        (
            "Provisioning:MaxConcurrentDeletesPerCaller=101",
            "MaxConcurrentDeletesPerCaller",
        ),
        ("Provisioning:Mode=ondemand", "Provisioning:Mode"),
        ("Provisioning:Timeout=00:10:01", "Provisioning:Timeout"),
        ("Provisioning:Mode=OnDemand", "Provisioning:Url"),
        ("RendererTimeout=90", "a number of days"),
        ("RendererTimeout=90s", "hours:minutes:seconds"),
        ("MaxPdfBytes=256MB", "without a unit"),
        ("MaxPdfBytes=-1", "between 1024 bytes and 64 GiB"),
        ("Records:CacheDuration=30", "a number of days"),
        ("Provisioning:Timeout=60", "a number of days"),
    ] {
        let message = invalid(&with(&base, &[setting]));
        assert!(message.contains(named), "{setting}: {message}");
        assert!(!message.contains(KEY) && !message.contains("secret"));
        let (key, value) = setting.split_once('=').unwrap();
        if value.starts_with(|c: char| c.is_ascii_digit() || c == '-') && !key.starts_with("Wake") {
            let key = format!("ReportsServer:Gateway:{key}");
            let whole = message.contains(&key) && message.contains(&format!("'{value}'"));
            assert!(whole, "{setting}: {message}");
        }
    }
    assert!(invalid(&[]).starts_with("Gateway mode needs ReportsServer:Gateway:Tenants"));
}

#[test]
fn on_demand_provisioning_needs_a_url_a_key_and_a_shared_store() {
    let callers = caller(0, "anonymous", &["acme"], &[]);
    let base = with(
        &callers,
        &[
            "Provisioning:Mode=OnDemand",
            "Provisioning:Url=https://provisioner.example.test/",
            "Provisioning:ApiKey=gateway.0123456789",
            "Records:Store=File",
            "Records:Path=/tmp",
        ],
    );
    assert!(GatewayOptions::from_config(&config(&base)).is_ok());
    for (setting, allow_http, named) in [
        (
            "Provisioning:Url=http://provisioner.example.test/",
            "false",
            "http needs AllowHttpRenderers=true",
        ),
        (
            "Provisioning:Url=https://user:secret@provisioner.example.test/",
            "true",
            "Provisioning:Url",
        ),
        (
            "Provisioning:Url=https://provisioner.example.test/?key=1",
            "true",
            "Provisioning:Url",
        ),
        (
            "Provisioning:Url=provisioner/relative",
            "true",
            "(http is allowed)",
        ),
        ("Provisioning:ApiKey=", "false", "Provisioning:ApiKey"),
    ] {
        let allow = format!("AllowHttpRenderers={allow_http}");
        let mut settings = base.clone();
        settings.extend([setting, &allow]);
        let message = invalid(&settings);
        assert!(message.contains(named), "{setting}: {message}");
    }
    let configured = valid();
    let mut settings = base[..5].to_vec();
    settings.extend(strs(&configured));
    assert!(invalid(&settings).contains("File or KeyVault"));
}

#[test]
fn anonymous_callers_need_the_development_flag() {
    let base = valid();
    let anonymous = with(&base, &["ReportsServer:Authentication:Mode=None"]);
    let message = invalid(&anonymous);
    assert!(message.contains("AllowAnonymousCallers"));
    assert!(message.contains("ReportsServer:Authentication:Mode"));
    for more in [
        "AllowAnonymousCallers=true",
        "ReportsServer:Authentication:Mode=ApiKey",
    ] {
        let mut settings = anonymous.clone();
        settings.push(more);
        assert!(GatewayOptions::from_config(&config(&settings)).is_ok());
    }
}

#[tokio::test]
async fn records_are_cached_and_a_missing_one_briefly_too() {
    let server = pdf_renderer("%PDF-1.7").await;
    let store = FakeStore::with([record("acme", &server.url())]);
    let clock = Arc::new(ManualClock::default());
    let under = Harness::with(
        &store_settings(&["Tenants:0:Tenants:1=globex"]),
        Setup {
            store: Some(store.clone()),
            clock: Some(clock.clone()),
            ..Setup::default()
        },
    );
    for _ in 0..2 {
        under.convert_for("acme").await.pdf();
        let problem = under.convert_for("globex").await.unavailable();
        assert_eq!(problem.detail, "The tenant has no renderer.");
    }
    assert_eq!(store.lookups(), ["acme", "globex"]);
    let missing = under.logs.with_id(40);
    assert_eq!(missing.len(), 2);
    assert_eq!(missing[0].get("TenantId"), Some("globex"));
    clock.advance(5);
    under.convert_for("acme").await.pdf();
    under.convert_for("globex").await.unavailable();
    assert_eq!(store.lookups(), ["acme", "globex", "globex"]);
    clock.advance(25);
    under.convert_for("acme").await.pdf();
    assert_eq!(store.lookups().last().unwrap(), "acme");
}

#[tokio::test]
async fn clearing_out_expired_answers_keeps_the_records_still_cached() {
    let server = pdf_renderer("%PDF-1.7").await;
    let store = FakeStore::with([
        record("acme", &server.url()),
        record("globex", &server.url()),
    ]);
    let clock = Arc::new(ManualClock::default());
    let under = Harness::with(
        &store_settings(&[
            "Tenants:0:Tenants:1=globex",
            "Records:CacheDuration=00:05:00",
        ]),
        Setup {
            store: Some(store.clone()),
            clock: Some(clock.clone()),
            ..Setup::default()
        },
    );
    under.convert_for("acme").await.pdf();
    // Past the sweep interval but within acme's cache duration.
    clock.advance(120);
    under.convert_for("globex").await.pdf();
    under.convert_for("acme").await.pdf();
    assert_eq!(store.lookups(), ["acme", "globex"]);
    // Far past every retention, the next lookup clears the rest out.
    clock.advance(3600);
    under.convert_for("globex").await.pdf();
    assert!(!under.gateway.directory.is_known("acme"));
}

#[tokio::test]
async fn without_a_cache_every_conversion_reads_the_store() {
    let server = pdf_renderer("%PDF-1.7").await;
    let store = FakeStore::with([record("acme", &server.url())]);
    let under = Harness::over(&store, &["Records:CacheDuration=00:00:00"]);
    under.convert().await.pdf();
    under.convert().await.pdf();
    assert_eq!(store.lookups().len(), 2);
}

#[tokio::test]
async fn a_failing_store_is_unavailable_and_not_cached() {
    let server = pdf_renderer("%PDF-1.7").await;
    let store = FakeStore::with([record("acme", &server.url())]);
    let under = Harness::over(&store, &[]);
    for failure in [
        StoreError::Io("The vault is unreachable.".into()),
        // Longer than a store call may take: a failure like any other.
        StoreError::Timeout,
    ] {
        store.fail(Some(failure));
        let problem = under.convert().await.unavailable();
        assert_eq!(problem.detail, "The renderer directory is unavailable.");
    }
    store.fail(None);
    under.convert().await.pdf();
    let failed = under.logs.with_id(41);
    assert_eq!(failed.len(), 2);
    assert_eq!(failed[0].level, Level::ERROR);
    assert_eq!(
        failed[0].get("exception"),
        Some("IOException: The vault is unreachable.")
    );
}

#[tokio::test]
async fn concurrent_lookups_share_one_store_call() {
    let server = pdf_renderer("%PDF-1.7").await;
    let store = FakeStore::with([record("acme", &server.url())]);
    let held = store.hold("acme");
    let under = Harness::over(&store, &[]);
    let conversions: Vec<_> = (0..4).map(|_| under.send("anonymous", &[], "x")).collect();
    held.read.notified().await;
    // One caller gives up; the lookup goes on for the others.
    let mut conversions = conversions.into_iter();
    conversions.next().unwrap().result.abort();
    held.release.notify_one();
    for conversion in conversions {
        conversion.collect().await.pdf();
    }
    assert_eq!(store.lookups().len(), 1);
}

#[tokio::test]
async fn a_record_the_gateway_cannot_trust_is_not_used() {
    let server = pdf_renderer("%PDF-1.7").await;
    let mut other_tenant = record("globex", &server.url());
    let store = FakeStore::with([]);
    lock(&store.records).insert("acme".into(), other_tenant.clone());
    Harness::over(&store, &[]).convert().await.unavailable();

    other_tenant.tenant_id = "acme".into();
    let mut bad_key = other_tenant.clone();
    bad_key.api_key = Secret::new("two words");
    let under = Harness::over(&FakeStore::with([bad_key]), &[]);
    under.convert().await.unavailable();
    assert!(!under.logs.mention("two words"));

    let http = FakeStore::with([other_tenant]);
    let under = Harness::over(&http, &["AllowHttpRenderers=false"]);
    under.convert().await.unavailable();
    assert_eq!(under.logs.single(42).level, Level::ERROR);
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn readiness_follows_the_record_store() {
    let store = FakeStore::with([]);
    let clock = Arc::new(ManualClock::default());
    let under = Harness::with(
        &store_settings(&[]),
        Setup {
            store: Some(store.clone()),
            clock: Some(clock.clone()),
            ..Setup::default()
        },
    );
    let checks = under.gateway.health_checks();
    let [check] = &checks[..] else {
        panic!("one check")
    };
    assert_eq!(check.name(), "renderer_records");
    store.fail(Some(StoreError::Io("The vault is unreachable.".into())));
    let failing = check.check().await;
    assert_eq!(failing.status, HealthStatus::Unhealthy);
    assert_eq!(
        failing.description,
        "The renderer record store did not answer (IOException)."
    );
    // Something unreadable under the reserved name is an answer.
    store.fail(Some(StoreError::InvalidData("not a record".into())));
    assert_eq!(check.check().await.status, HealthStatus::Healthy);
    store.fail(Some(StoreError::Timeout));
    // A recent success is reused, then not.
    assert_eq!(check.check().await.status, HealthStatus::Healthy);
    assert_eq!(store.lookups(), ["readiness-probe"; 2]);
    clock.advance(30);
    assert_eq!(check.check().await.status, HealthStatus::Unhealthy);
}

#[tokio::test]
async fn the_configuration_store_is_always_ready() {
    let under = Harness::start(&valid());
    let report = under.gateway.health_checks()[0].check().await;
    assert_eq!(report.status, HealthStatus::Healthy);
    assert_eq!(
        report.description,
        "The renderers are listed in configuration."
    );
}

#[tokio::test]
async fn a_damaged_record_fails_only_its_own_tenant() {
    let server = pdf_renderer("%PDF-1.7").await;
    let records = tempfile::tempdir().unwrap();
    let json = format!(
        r#"{{"tenantId":"acme","url":"{}","apiKey":"{KEY}"}}"#,
        server.url()
    );
    for (name, content) in [
        ("acme.json", &*json),
        // Another tenant's record names acme, and the reserved name holds no record at all.
        ("globex.json", &json),
        ("readiness-probe.json", "not a record"),
    ] {
        std::fs::write(records.path().join(name), content).unwrap();
    }
    let path = format!("Records:Path={}", records.path().display());
    let under = Harness::start(&store_settings(&["Tenants:0:Tenants:1=globex", &path]));
    let ready = under.gateway.health_checks()[0].check().await;
    assert_eq!(ready.status, HealthStatus::Healthy);
    under.convert_for("acme").await.pdf();
    under.convert_for("globex").await.unavailable();
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn a_record_that_stopped_working_is_read_again() {
    let working = echo_renderer().await;
    let rejecting = FakeServer::start(|mut exchange| async move {
        exchange
            .problem("401 Unauthorized", r#"{"kind":"Unauthorized"}"#)
            .await;
    })
    .await;
    let deleted = FakeServer::start(|mut exchange| async move {
        exchange
            .json("404 Not Found", r#"{"error":"Not found"}"#)
            .await;
    })
    .await;
    for (url, event) in [
        (closed_url(), 43),
        (rejecting.url(), 44),
        (deleted.url(), 57),
    ] {
        let store = FakeStore::with([record("acme", &url)]);
        let under = Harness::over(&store, &[]);
        under.convert().await.unavailable();
        // The provisioner replaced the record; the cached one must not stay.
        store.put(record("acme", &working.url()));
        under.convert().await.pdf();
        assert_eq!(store.lookups().len(), 2);
        assert_eq!(under.logs.single(event).get("TenantId"), Some("acme"));
    }
}

#[tokio::test]
async fn a_port_that_refuses_the_gateways_address_is_the_gateways_error() {
    let server = FakeServer::start(|mut exchange| async move {
        let body =
            r#"{"error":"Access denied by IP access control policy","errorCode":"IpAccessDenied"}"#;
        exchange.json("403 Forbidden", body).await;
    })
    .await;
    let store = FakeStore::with([record("acme", &server.url())]);
    let under = Harness::over(&store, &[]);
    under.convert().await.unavailable();
    under.convert().await.unavailable();
    // Only the port's allow-list is wrong, so the record stays cached.
    assert_eq!(store.lookups().len(), 1);
    let denied = under.logs.with_id(58);
    assert_eq!(denied.len(), 2);
    assert_eq!(denied[0].level, Level::ERROR);
    assert!(under.logs.with_id(45).is_empty());
}

/// A renderer whose first `held` requests wait for `release`.
async fn holding(held: usize) -> (FakeServer, Arc<tokio::sync::Semaphore>) {
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let (gate, count) = (release.clone(), Arc::new(AtomicUsize::new(0)));
    let server = FakeServer::start(move |mut exchange| {
        let (gate, count) = (gate.clone(), count.clone());
        async move {
            if count.fetch_add(1, Ordering::SeqCst) < held {
                let _permit = gate.acquire().await;
            }
            exchange.pdf("%PDF-1.7").await;
        }
    })
    .await;
    (server, release)
}

#[tokio::test]
async fn a_tenant_at_its_limit_is_busy_across_callers() {
    let (server, release) = holding(1).await;
    let under = Harness::start(
        &[
            vec!["MaxConcurrentRequestsPerTenant=1".into()],
            caller(0, "first-app", &["acme"], &[]),
            caller(1, "second-app", &["acme"], &[]),
            caller(2, "other-app", &["globex"], &[]),
            renderer(0, "acme", &server.url(), KEY),
            renderer(1, "globex", &server.url(), KEY),
        ]
        .concat(),
    );
    let first = under.send("first-app", &[], "x");
    eventually("the request", || server.requests().len() == 1).await;
    let busy = under.convert_as("second-app", &[]).await;
    let busy = busy.expect(503, "Busy", Some(1));
    assert_eq!(
        busy.detail,
        "The tenant's in-flight conversion limit was reached. Retry later."
    );
    assert_eq!(
        under.logs.single(53).message(),
        "Tenant acme reached its limit of 1 conversions in flight."
    );
    under.convert_as("other-app", &[]).await.pdf();
    release.add_permits(1);
    first.collect().await.pdf();
    // The lease was released.
    under.convert_as("second-app", &[]).await.pdf();
}

#[tokio::test]
async fn each_replica_admits_its_share_of_the_renderers_requests() {
    for (admitted, replicas, share) in [(1, 1, 1), (4, 2, 2), (3, 2, 1), (2, 2, 1), (1, 3, 1)] {
        let (server, release) = holding(share).await;
        let mut settings = one_tenant(&server.url());
        settings.push(format!("Replicas={replicas}"));
        settings.push(format!(
            "Records:Renderers:0:MaxConcurrentRequests={admitted}"
        ));
        let under = Harness::start(&settings);
        let conversions: Vec<_> = (0..share)
            .map(|_| under.send("anonymous", &[], "x"))
            .collect();
        eventually("the share", || server.requests().len() == share).await;
        under.convert().await.expect(503, "Busy", Some(1));
        release.add_permits(share);
        for conversion in conversions {
            conversion.collect().await.pdf();
        }
        assert_eq!(server.requests().len(), share);
    }
}
