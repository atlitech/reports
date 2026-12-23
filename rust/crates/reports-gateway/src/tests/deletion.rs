use reports_hosting::test_support::closed_url;

use super::{
    provisioning::{SERVICE_KEY, SERVICE_WORDS, Service, TENANT},
    *,
};

const NOT_DELETED: &str = "The tenant's renderer could not be deleted.";

#[tokio::test]
async fn deleting_a_prefix_tenant_deletes_its_renderer_and_this_replicas_record() {
    let first = pdf_renderer("%PDF-1.7 first").await;
    let second = pdf_renderer("%PDF-1.7 second").await;
    let store = FakeStore::with([record(TENANT, &first.url())]);
    let service = Service::creating(store, &second).await;
    let under = service.gateway(&[]);
    assert!(under.gateway.has_tenant_endpoints());
    let answer = under.convert_for(TENANT).await;
    assert_eq!(answer.pdf(), "%PDF-1.7 first");

    let deleted = under.delete_as("anonymous", TENANT).await;
    assert_eq!(deleted, Answer::Empty(204));
    let call = &service.server.requests()[0];
    assert_eq!(call.method, "DELETE");
    assert_eq!(call.path, format!("/tenants/{TENANT}/renderer"));
    assert_eq!(call.header("x-reports-api-key"), Some(SERVICE_KEY));
    assert_eq!(
        under.logs.single(68).message(),
        format!("Caller anonymous deleted the renderer of tenant {TENANT}.")
    );
    // The cached record is gone: the next conversion creates the renderer anew.
    let answer = under.convert_for(TENANT).await;
    assert_eq!(answer.pdf(), "%PDF-1.7 second");
    assert_eq!(first.requests().len(), 1);
    // Deleting a tenant without a renderer succeeds too.
    let deleted = under.delete_as("anonymous", "app-none").await;
    assert_eq!(deleted, Answer::Empty(204));
}

#[tokio::test]
async fn a_lookup_from_before_a_deletion_is_neither_joined_nor_cached() {
    let first = pdf_renderer("%PDF-1.7 first").await;
    let second = pdf_renderer("%PDF-1.7 second").await;
    let store = FakeStore::with([record(TENANT, &first.url())]);
    let service = Service::creating(store, &second).await;
    let under = service.gateway(&[]);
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
    under.delete_as("anonymous", TENANT).await;
    // While the old lookup is held, a conversion reads the store itself.
    let answer = under.convert_for(TENANT).await;
    assert_eq!(answer.pdf(), "%PDF-1.7 second");
    held.release.notify_one();
    assert!(stale.await.unwrap());
    let answer = under.convert_for(TENANT).await;
    assert_eq!(answer.pdf(), "%PDF-1.7 second");
    assert_eq!(service.calls("PUT"), 1);
    assert!(first.requests().is_empty());
}

#[tokio::test]
async fn only_tenants_under_the_callers_prefixes_can_be_deleted() {
    let service = Service::refusing("500 Error", "Failed", None).await;
    let under = service.gateway(&[]);
    let listed = under.delete_as("anonymous", "acme").await;
    let listed = listed.expect(403, "Forbidden", None);
    assert!(listed.detail.contains("the operator manages its renderer"));
    // Another caller's prefix, the prefix alone, another caller's listed tenant, and a stranger.
    for tenant in ["beta-3f2504e0", "app-", "globex", "initech"] {
        let problem = under.delete_as("anonymous", tenant).await;
        let problem = problem.expect(403, "Forbidden", None);
        assert_eq!(problem.title, "Forbidden");
        assert_eq!(
            problem.detail,
            "The tenant is not under one of the caller's tenant prefixes."
        );
    }
    for tenant in ["App-1", "app_1", "-app", "", &"a".repeat(64)] {
        let problem = under.delete_as("anonymous", tenant).await;
        let problem = problem.expect(400, "InvalidRequest", None);
        assert_eq!(problem.title, "The tenant ID is invalid.");
    }
    under
        .delete_as("stranger", TENANT)
        .await
        .expect(403, "Forbidden", None);
    assert!(service.server.requests().is_empty());
    let reasons: Vec<_> = under.logs.with_id(69);
    let reasons: Vec<_> = reasons.iter().filter_map(|e| e.get("Reason")).collect();
    assert_eq!(
        reasons,
        [
            "Listed",
            "NotMember",
            "NotMember",
            "NotMember",
            "NotMember",
            "NoTenants"
        ]
    );
}

#[tokio::test]
async fn service_failures_reach_the_caller_as_the_gateways_own_errors() {
    const DISABLED: &str = "The operator disabled the tenant's renderer. The operator must enable or delete it before the tenant can be deleted.";
    for (from, kind, given, status, caller_kind, detail, retry_after, event) in [
        (
            "503 Unavailable",
            "Failed",
            None,
            503,
            "BrowserUnavailable",
            NOT_DELETED,
            Some(5),
            67,
        ),
        (
            "429 Limited",
            "RateLimited",
            Some("20"),
            503,
            "Busy",
            "The provisioning service is at its rate limit. Retry later.",
            Some(20),
            66,
        ),
        (
            "403 Forbidden",
            "NotAllowed",
            None,
            503,
            "BrowserUnavailable",
            "The tenant's renderer is unavailable.",
            Some(5),
            66,
        ),
        (
            "409 Conflict",
            "Disabled",
            None,
            409,
            "InvalidRequest",
            DISABLED,
            None,
            66,
        ),
    ] {
        let service = Service::refusing(from, kind, given).await;
        let under = service.gateway(&[]);
        let answer = under.delete_as("anonymous", TENANT).await;
        let problem = answer.expect(status, caller_kind, retry_after);
        assert_eq!((&*problem.title, &*problem.detail), (NOT_DELETED, detail));
        let logged = under.logs.single(event);
        assert_eq!(logged.get("Operation"), Some("delete"));
        assert!(!logged.message().contains(SERVICE_WORDS));
        assert!(under.logs.with_id(68).is_empty());
    }
    let service = Service::refusing("500 Error", "Failed", None).await;
    let under = service.gateway(&[&format!("Provisioning:Url={}", closed_url())]);
    under.delete_as("anonymous", TENANT).await.unavailable();
    under.logs.single(67);
}

#[tokio::test]
async fn a_refused_deletion_keeps_the_cached_record() {
    let renderer = pdf_renderer("%PDF-1.7").await;
    let service = Service::refusing("409 Conflict", "Disabled", None).await;
    service.store.put(record(TENANT, &renderer.url()));
    let under = service.gateway(&[]);
    under.convert_for(TENANT).await.pdf();
    under.delete_as("anonymous", TENANT).await.problem();
    under.convert_for(TENANT).await.pdf();
    assert_eq!(service.store.lookups().len(), 1);
}

#[tokio::test]
async fn each_callers_deletions_in_flight_are_limited() {
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let gate = release.clone();
    let service = Service::start(
        FakeStore::with([]),
        Arc::new(move |mut exchange, tenant| {
            let gate = gate.clone();
            Box::pin(async move {
                if tenant.starts_with("bill-held") {
                    let _permit = gate.acquire().await;
                }
                exchange.respond("204 No Content", &[], b"").await;
            })
        }),
    )
    .await;
    let under = Arc::new(service.gateway(&[]));
    let delete = |caller: &'static str, tenant: &'static str| {
        let gateway = under.gateway.clone();
        tokio::spawn(async move {
            Answer::of_deletion(gateway.delete_tenant(&identity(caller), tenant).await)
        })
    };
    // The default limit: two in flight per caller.
    let held = [
        delete("billing-app", "bill-held-1"),
        delete("billing-app", "bill-held-2"),
    ];
    eventually("both", || service.calls("DELETE") == 2).await;
    let busy = delete("billing-app", "bill-1").await.unwrap();
    let busy = busy.expect(503, "Busy", Some(1));
    assert_eq!(
        busy.detail,
        "The caller's in-flight deletion limit was reached. Retry later."
    );
    let other = delete("beta-app", "beta-1").await.unwrap();
    assert_eq!(other, Answer::Empty(204));
    release.add_permits(2);
    for deletion in held {
        assert_eq!(deletion.await.unwrap(), Answer::Empty(204));
    }
    let next = delete("billing-app", "bill-1").await.unwrap();
    assert_eq!(next, Answer::Empty(204));
    // The refused deletion never reached the service.
    assert_eq!(service.calls("DELETE"), 4);
    let refused = under.logs.single(69);
    assert_eq!(refused.get("Reason"), Some("Busy"));
}
