use reports_hosting::test_support::closed_url;

use super::*;

pub(super) const TENANT: &str = "app-3f2504e0";
pub(super) const SERVICE_KEY: &str = "gateway.provisioning-0123456789abcdefghijklmnopqrstuv";
/// The detail of the service's problems, which no caller may see.
pub(super) const SERVICE_WORDS: &str = "The provisioning service's own words.";

/// A stand-in for the provisioning service over a [`FakeStore`], as the real one writes the vault.
pub(super) struct Service {
    pub(super) server: FakeServer,
    pub(super) store: Arc<FakeStore>,
}

/// What the service does with a call to `/tenants/{tenant}/renderer`.
type Handler = Arc<dyn Fn(Exchange, String) -> BoxFuture<'static, ()> + Send + Sync>;

pub(super) async fn ensured(mut exchange: Exchange, tenant: &str, created: bool) {
    let body = format!(r#"{{"tenantId":"{tenant}","created":{created}}}"#);
    exchange.json("200 OK", &body).await;
}

pub(super) async fn refuse(
    mut exchange: Exchange,
    status: &str,
    kind: &str,
    retry_after: Option<&str>,
) {
    let body = serde_json::json!({"kind": kind, "detail": SERVICE_WORDS}).to_string();
    let mut headers = vec![("Content-Type", "application/problem+json")];
    headers.extend(retry_after.map(|value| ("Retry-After", value)));
    exchange.respond(status, &headers, body.as_bytes()).await;
}

impl Service {
    pub(super) async fn start(store: Arc<FakeStore>, handler: Handler) -> Self {
        let server = FakeServer::start(move |mut exchange| {
            let handler = handler.clone();
            async move {
                if exchange.request.header("x-reports-api-key") != Some(SERVICE_KEY) {
                    exchange.problem("401 Unauthorized", "{}").await;
                    return;
                }
                let tenant = exchange.request.path.split('/').nth(2).unwrap().to_owned();
                handler(exchange, tenant).await;
            }
        })
        .await;
        Self { server, store }
    }

    /// The service's own behaviour: `PUT` finds the tenant's record or writes one that routes to
    /// `renderer`, and `DELETE` removes it.
    pub(super) async fn creating(store: Arc<FakeStore>, renderer: &FakeServer) -> Self {
        let (records, url) = (store.clone(), renderer.url());
        let handler: Handler = Arc::new(move |mut exchange, tenant| {
            let (records, url) = (records.clone(), url.clone());
            Box::pin(async move {
                if exchange.request.method == "DELETE" {
                    lock(&records.records).remove(&tenant);
                    exchange.respond("204 No Content", &[], b"").await;
                    return;
                }
                let created = !lock(&records.records).contains_key(&tenant);
                if created {
                    records.put(record(&tenant, &url));
                }
                ensured(exchange, &tenant, created).await;
            })
        });
        Self::start(store, handler).await
    }

    pub(super) async fn refusing(
        status: &'static str,
        kind: &'static str,
        retry_after: Option<&'static str>,
    ) -> Self {
        let handler: Handler =
            Arc::new(move |exchange, _| Box::pin(refuse(exchange, status, kind, retry_after)));
        Self::start(FakeStore::with([]), handler).await
    }

    pub(super) fn calls(&self, method: &str) -> usize {
        let calls = self.server.requests();
        calls.iter().filter(|call| call.method == method).count()
    }

    /// A gateway in on-demand mode: `anonymous` lists `acme` and owns `app-`; `beta-app` owns
    /// `beta-`; `billing-app` lists `globex` and owns `bill-`.
    pub(super) fn gateway(&self, settings: &[&str]) -> Harness {
        let mut all = [
            caller(0, "anonymous", &["acme"], &["app-"]),
            caller(1, "beta-app", &[], &["beta-"]),
            caller(2, "billing-app", &["globex"], &["bill-"]),
        ]
        .concat();
        all.extend([
            "Records:Store=File".into(),
            "Records:Path=/nonexistent/records-unused".into(),
            "Provisioning:Mode=OnDemand".into(),
            format!("Provisioning:Url={}", self.server.url()),
            format!("Provisioning:ApiKey={SERVICE_KEY}"),
        ]);
        all.extend(settings.iter().map(|&setting| setting.to_owned()));
        Harness::with(
            &all,
            Setup {
                store: Some(self.store.clone()),
                ..Setup::default()
            },
        )
    }
}

/// The Sandboxes proxy's answer for a sandbox that no longer exists.
async fn deleted_renderer() -> FakeServer {
    FakeServer::start(|mut exchange| async move {
        exchange
            .json("404 Not Found", r#"{"error":"Not found"}"#)
            .await;
    })
    .await
}

#[tokio::test]
async fn the_first_conversion_of_a_prefix_tenant_creates_its_renderer() {
    let renderer = pdf_renderer("%PDF-1.7 created").await;
    let service = Service::creating(FakeStore::with([]), &renderer).await;
    let under = service.gateway(&[]);
    for _ in 0..2 {
        let answer = under.convert_for(TENANT).await;
        assert_eq!(answer.pdf(), "%PDF-1.7 created");
    }
    // The record is cached after the first.
    let calls = service.server.requests();
    let [call] = &calls[..] else {
        panic!("one call: {calls:?}")
    };
    assert_eq!(call.method, "PUT");
    assert_eq!(call.path, format!("/tenants/{TENANT}/renderer"));
    for (name, value) in &call.headers {
        assert!(!name.eq_ignore_ascii_case("traceparent"));
        assert!(!name.eq_ignore_ascii_case(TENANT_HEADER));
        assert!(!value.contains("caller"), "{name}: {value}");
    }
    let asked = under.logs.single(64);
    assert_eq!(
        asked.target,
        "Atli.Reports.Server.Gateway.TenantProvisioning"
    );
    assert_eq!(asked.get("TenantId"), Some(TENANT));
    assert_eq!(under.logs.single(65).get("Outcome"), Some("created"));
    assert!(under.logs.with_id(40).is_empty());
    assert!(!under.logs.mention(SERVICE_KEY));
}

/// A service that waits for a permit before it creates a renderer.
async fn slow_service(renderer: &FakeServer) -> (Service, Arc<tokio::sync::Semaphore>) {
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let store = FakeStore::with([]);
    let (gate, records, url) = (release.clone(), store.clone(), renderer.url());
    let handler: Handler = Arc::new(move |exchange, tenant| {
        let (gate, records, url) = (gate.clone(), records.clone(), url.clone());
        Box::pin(async move {
            let _permit = gate.acquire().await;
            records.put(record(&tenant, &url));
            ensured(exchange, &tenant, true).await;
        })
    });
    (Service::start(store, handler).await, release)
}

#[tokio::test]
async fn concurrent_first_conversions_share_one_ensure_that_outlives_its_starter() {
    let renderer = pdf_renderer("%PDF-1.7").await;
    let (service, release) = slow_service(&renderer).await;
    let under = service.gateway(&[]);
    // The first conversion starts the ensure, and its caller gives up.
    let first = under.send("anonymous", &[TENANT], "x");
    eventually("the ensure", || service.calls("PUT") == 1).await;
    first.cancel.cancel();
    assert_eq!(first.collect().await, Answer::Empty(499));

    let others: Vec<_> = (0..5)
        .map(|_| under.send("anonymous", &[TENANT], "x"))
        .collect();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(renderer.requests().is_empty());
    release.add_permits(1);
    for conversion in others {
        conversion.collect().await.pdf();
    }
    assert_eq!(service.calls("PUT"), 1);
    under.logs.single(64);
}

#[tokio::test]
async fn a_listed_tenant_gets_no_renderer() {
    let renderer = deleted_renderer().await;
    let service = Service::creating(FakeStore::with([]), &renderer).await;
    let under = service.gateway(&[]);
    let problem = under.convert_for("acme").await.unavailable();
    assert_eq!(problem.detail, "The tenant has no renderer.");
    under.logs.single(40);
    // Nor a new one when the platform no longer finds its own.
    service.store.put(record("acme", &renderer.url()));
    let under = service.gateway(&[]);
    under.convert_for("acme").await.unavailable();
    assert_eq!(renderer.requests().len(), 1);
    assert!(service.server.requests().is_empty());
}

#[tokio::test]
async fn refusals_reach_the_caller_as_the_gateways_own_errors() {
    const LIMITED: &str = "The provisioning service is at its rate limit. Retry later.";
    const TOO_MANY: &str = "429 Too Many Requests";
    for (status, kind, given, caller_kind, detail, retry_after, level) in [
        (
            "403 Forbidden",
            "NotAllowed",
            None,
            "BrowserUnavailable",
            "The tenant's renderer is unavailable.",
            5,
            Level::ERROR,
        ),
        (
            TOO_MANY,
            "QuotaExceeded",
            None,
            "BrowserUnavailable",
            "The renderer quota of the tenant's prefix is full. Delete tenants that are no longer used, or ask the operator to raise the quota.",
            5,
            Level::WARN,
        ),
        (
            "409 Conflict",
            "Disabled",
            None,
            "BrowserUnavailable",
            "The tenant's renderer is not running.",
            5,
            Level::WARN,
        ),
        (
            TOO_MANY,
            "RateLimited",
            None,
            "Busy",
            LIMITED,
            1,
            Level::WARN,
        ),
        (
            TOO_MANY,
            "RateLimited",
            Some("30"),
            "Busy",
            LIMITED,
            30,
            Level::WARN,
        ),
        (
            TOO_MANY,
            "RateLimited",
            Some("600"),
            "Busy",
            LIMITED,
            60,
            Level::WARN,
        ),
        (
            TOO_MANY,
            "RateLimited",
            Some("0"),
            "Busy",
            LIMITED,
            1,
            Level::WARN,
        ),
    ] {
        let service = Service::refusing(status, kind, given).await;
        let under = service.gateway(&[]);
        let problem = under.convert_for(TENANT).await;
        let problem = problem.expect(503, caller_kind, Some(retry_after));
        assert_eq!(problem.detail, detail);
        let refused = under.logs.single(66);
        assert_eq!(refused.level, level);
        assert_eq!(refused.get("Kind"), Some(kind));
        assert_eq!(refused.get("Operation"), Some("create"));
        assert_eq!(service.calls("PUT"), 1);
    }
}

#[tokio::test]
async fn a_failure_or_an_unexpected_answer_makes_the_renderer_unavailable() {
    const NOT_CREATED: &str = "The tenant's renderer could not be created.";
    for (status, kind) in [
        ("503 Service Unavailable", "Failed"),
        ("500 Internal Server Error", "Else"),
    ] {
        let service = Service::refusing(status, kind, None).await;
        let under = service.gateway(&[]);
        let problem = under.convert_for(TENANT).await.unavailable();
        assert_eq!(problem.detail, NOT_CREATED);
        let failed = under.logs.single(67);
        assert_eq!(failed.level, Level::ERROR);
        assert_eq!(failed.get("StatusCode"), Some(&status[..3]));
        assert!(!failed.message().contains(SERVICE_WORDS));
    }
    let another: Handler =
        Arc::new(|exchange, _| Box::pin(async { ensured(exchange, "app-another", true).await }));
    let service = Service::start(FakeStore::with([]), another).await;
    let under = service.gateway(&[]);
    let problem = under.convert_for(TENANT).await.unavailable();
    assert_eq!(problem.detail, NOT_CREATED);

    let wrong_key = "gateway.wrong-0123456789";
    let under = service.gateway(&[&format!("Provisioning:ApiKey={wrong_key}")]);
    under.convert_for(TENANT).await.unavailable();
    assert_eq!(under.logs.single(67).get("StatusCode"), Some("401"));
    assert!(!under.logs.mention(wrong_key));

    let under = service.gateway(&[&format!("Provisioning:Url={}", closed_url())]);
    under.convert_for(TENANT).await.unavailable();
    let failed = under.logs.single(67);
    assert_eq!(failed.get("StatusCode"), None);
    assert!(failed.message().ends_with("(status (null))."));
}

#[tokio::test]
async fn an_ensure_is_bounded_by_its_own_timeout_and_the_conversions() {
    let renderer = pdf_renderer("%PDF-1.7").await;
    let (service, _release) = slow_service(&renderer).await;
    let under = service.gateway(&["Provisioning:Timeout=00:00:01"]);
    let problem = under.convert_for(TENANT).await.unavailable();
    assert_eq!(
        problem.detail,
        "The tenant's renderer could not be created."
    );
    under.logs.single(67);

    let under = service.gateway(&["RendererTimeout=00:00:01"]);
    let answer = under.convert_for(TENANT).await;
    answer.expect(504, "Timeout", None);
    under.logs.single(49);
}

#[tokio::test]
async fn a_renderer_the_platform_no_longer_finds_is_replaced_once() {
    let deleted = deleted_renderer().await;
    let replacement = pdf_renderer("%PDF-1.7 replacement").await;
    for (target, replaced) in [(&replacement, true), (&deleted, false)] {
        let store = FakeStore::with([record(TENANT, &deleted.url())]);
        let (records, url) = (store.clone(), target.url());
        let handler: Handler = Arc::new(move |exchange, tenant| {
            let (records, url) = (records.clone(), url.clone());
            Box::pin(async move {
                records.put(record(&tenant, &url));
                ensured(exchange, &tenant, replaced).await;
            })
        });
        let service = Service::start(store, handler).await;
        let under = service.gateway(&[]);
        let before = deleted.requests().len();
        let answer = under.convert_for(TENANT).await;
        let sent = deleted.requests().len() - before;
        if replaced {
            assert_eq!(answer.pdf(), "%PDF-1.7 replacement");
            assert_eq!((sent, under.logs.with_id(57).len()), (1, 1));
        } else {
            answer.unavailable();
            assert_eq!((sent, under.logs.with_id(57).len()), (2, 2));
            assert_eq!(under.logs.single(65).get("Outcome"), Some("found"));
        }
        assert_eq!(service.calls("PUT"), 1);
    }
}

#[tokio::test]
async fn a_disabled_renderer_is_not_replaced() {
    let disabled = FakeServer::start(|mut exchange| async move {
        let body = r#"{"error":"Sandbox is not running"}"#;
        exchange.json("403 Forbidden", body).await;
    })
    .await;
    let mut stopped = record(TENANT, &disabled.url());
    stopped.sandbox_id = Some("sandbox-disabled".into());
    let service = Service::creating(FakeStore::with([stopped]), &disabled).await;
    let under = service.gateway(&[]);
    let problem = under.convert_for(TENANT).await.unavailable();
    assert_eq!(problem.detail, "The tenant's renderer is not running.");
    assert_eq!(disabled.requests().len(), 1);
    assert!(service.server.requests().is_empty());
    assert_eq!(
        under.logs.single(50).get("SandboxId"),
        Some("sandbox-disabled")
    );
}

#[tokio::test]
async fn a_lookup_that_finishes_after_a_reload_does_not_replace_the_reloaded_record() {
    let deleted = deleted_renderer().await;
    let replacement = pdf_renderer("%PDF-1.7 replacement").await;
    let (service, release) = slow_service(&replacement).await;
    service.store.put(record(TENANT, &deleted.url()));
    let under = service.gateway(&[]);
    let conversion = under.send("anonymous", &[TENANT], "x");
    eventually("the ensure", || service.calls("PUT") == 1).await;
    // Meanwhile another request reads the old record, and is held before it answers.
    let held = service.store.hold(TENANT);
    let gateway = under.gateway.clone();
    let stale = tokio::spawn(async move {
        let headers = headers(&[TENANT]);
        gateway
            .admit(&identity("anonymous"), &headers)
            .await
            .is_ok()
    });
    held.read.notified().await;
    release.add_permits(1);
    assert_eq!(conversion.collect().await.pdf(), "%PDF-1.7 replacement");
    held.release.notify_one();
    assert!(stale.await.unwrap());

    under.convert_for(TENANT).await.pdf();
    assert_eq!(deleted.requests().len(), 1);
    assert_eq!(service.calls("PUT"), 1);
}

#[tokio::test]
async fn without_on_demand_mode_nothing_is_created_or_deleted() {
    let renderer = pdf_renderer("%PDF-1.7").await;
    let service = Service::creating(FakeStore::with([]), &renderer).await;
    let under = service.gateway(&["Provisioning:Mode=None"]);
    assert!(!under.gateway.has_tenant_endpoints());
    let problem = under.convert_for(TENANT).await.unavailable();
    assert_eq!(problem.detail, "The tenant has no renderer.");
    let deleted = under.delete_as("anonymous", TENANT).await;
    assert_eq!(deleted.problem().status, 404);
    assert!(service.server.requests().is_empty());
}
