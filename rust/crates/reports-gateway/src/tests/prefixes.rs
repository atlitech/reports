use super::*;
use crate::options::GatewayOptions;

const WORKSPACE: &str = "myapp-3f2504e0-4f89-11d3-9a0c-0305e82c3301";

fn workspace(url: &str) -> RendererRecord {
    let mut record = record(WORKSPACE, url);
    record.api_key = Secret::new("key-workspace");
    record
}

fn over(store: &Arc<FakeStore>, clock: &Arc<ManualClock>, settings: &[Vec<String>]) -> Harness {
    let mut all = vec![
        "Records:Store=File".to_owned(),
        "Records:Path=/nonexistent/records-unused".to_owned(),
    ];
    all.extend(settings.concat());
    Harness::with(
        &all,
        Setup {
            store: Some(store.clone()),
            clock: Some(clock.clone()),
            ..Setup::default()
        },
    )
}

#[tokio::test]
async fn tenants_the_callers_prefixes_do_not_own_are_refused_before_any_lookup() {
    let server = echo_renderer().await;
    let store = FakeStore::with([
        workspace(&server.url()),
        record("myapp-", &server.url()),
        record("globex", &server.url()),
        record("otherapp-1", &server.url()),
    ]);
    let under = over(
        &store,
        &Arc::default(),
        &[
            caller(0, "alpha-app", &[], &["myapp-"]),
            caller(1, "beta-app", &["globex"], &["otherapp-"]),
        ],
    );
    let too_long = format!("myapp-{}", "a".repeat(58));
    for tenant in [
        // Another caller's tenants, listed and under its prefix.
        "globex",
        "otherapp-1",
        // The bare prefix names no tenant under it.
        "myapp-",
        "myapp",
        "myappcorp-1",
        // Under the prefix, but not valid tenant IDs.
        "myapp-Workspace",
        "myapp-work_space",
        "myapp-../acme",
        &too_long,
    ] {
        let answer = under.convert_as("alpha-app", &[tenant]).await;
        let problem = answer.expect(403, "Forbidden", None);
        assert!(problem.detail.contains("requested product tenant"));
    }
    assert!(store.lookups().is_empty() && server.requests().is_empty());
    let answer = under.convert_as("alpha-app", &[WORKSPACE]).await;
    assert_eq!(answer.pdf(), "%PDF-1.7 key-workspace");
    // A caller with a prefix has no tenant to fall back on, even with one listed.
    for (caller, tenants) in [
        ("alpha-app", &[][..]),
        ("alpha-app", &[""]),
        ("beta-app", &[]),
    ] {
        let answer = under.convert_as(caller, tenants).await;
        answer.expect(400, "InvalidRequest", None);
    }
}

#[tokio::test]
async fn each_callers_lookups_of_new_tenants_are_limited() {
    let server = echo_renderer().await;
    let store = FakeStore::with([workspace(&server.url())]);
    let clock = Arc::new(ManualClock::default());
    let under = over(
        &store,
        &clock,
        &[
            caller(0, "alpha-app", &["acme"], &["myapp-"]),
            caller(1, "beta-app", &[], &["otherapp-"]),
            vec!["MaxNewTenantLookupsPerCallerPerSecond=3".into()],
        ],
    );
    let alpha = |tenant| under.convert_as("alpha-app", std::slice::from_ref(tenant));
    alpha(&WORKSPACE).await.pdf();
    alpha(&"myapp-1").await.unavailable();
    alpha(&"myapp-2").await.unavailable();
    // A fourth is busy, and reads nothing.
    let busy = alpha(&"myapp-3").await.expect(503, "Busy", Some(1));
    assert!(busy.detail.contains("more new tenants"));
    assert_eq!(store.lookups().len(), 3);

    // Answers the gateway has cost nothing, listed tenants are not limited, and the other caller
    // has a budget of its own.
    alpha(&WORKSPACE).await.pdf();
    alpha(&"myapp-1").await.unavailable();
    alpha(&"acme").await.unavailable();
    let beta = under.convert_as("beta-app", &["otherapp-1"]).await;
    beta.unavailable();
    assert_eq!(store.lookups().len(), 5);

    clock.advance(1);
    alpha(&"myapp-3").await.unavailable();
    let spent = under.logs.single(70);
    assert_eq!(spent.get("CallerId"), Some("alpha-app"));
    assert_eq!(spent.get("PerSecond"), Some("3"));
}

#[tokio::test]
async fn refreshing_a_tenant_that_had_a_renderer_costs_no_budget() {
    let server = echo_renderer().await;
    let store = FakeStore::with([workspace(&server.url())]);
    let clock = Arc::new(ManualClock::default());
    let under = over(
        &store,
        &clock,
        &[
            caller(0, "alpha-app", &[], &["myapp-"]),
            vec!["MaxNewTenantLookupsPerCallerPerSecond=1".into()],
        ],
    );
    under.convert_as("alpha-app", &[WORKSPACE]).await.pdf();
    // Past the record's cache duration; the budget is back, and a new tenant spends it.
    clock.advance(31);
    let missing = under.convert_as("alpha-app", &["myapp-1"]).await;
    missing.unavailable();
    under.convert_as("alpha-app", &[WORKSPACE]).await.pdf();
    assert_eq!(store.lookups(), [WORKSPACE, "myapp-1", WORKSPACE]);
}

fn check(callers: &[Vec<String>]) -> Result<(), String> {
    let settings = [
        callers.concat(),
        renderer(0, "acme", "https://r.test/", KEY),
    ]
    .concat();
    GatewayOptions::from_config(&config(&strs(&settings)))
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[test]
fn prefixes_that_give_each_tenant_one_owner_are_accepted() {
    check(&[
        // Overlapping prefixes of one caller.
        caller(0, "anonymous", &["legacy"], &["myapp-", "myapp-eu-"]),
        // Tenants that only share a prefix's letters, and one two callers share.
        caller(1, "billing-app", &["myapp", "myappcorp-1", "acme"], &[]),
        caller(2, "docs-app", &["acme"], &["docs-"]),
        caller(3, "wiki-app", &[], &["wiki-"]),
    ])
    .unwrap();
}

#[test]
fn invalid_prefixes_fail() {
    let error = check(&[caller(0, "anonymous", &[], &[])]).unwrap_err();
    assert!(error.contains("'anonymous' needs at least one tenant ID"));
    for prefix in [
        "Myapp-",
        "myapp",
        "-myapp-",
        "-",
        "my_app-",
        "myapp-\n",
        "abcdefghijklmnopqrstuvwxyz0-",
    ] {
        let error = check(&[caller(0, "anonymous", &["acme"], &[prefix])]).unwrap_err();
        assert!(error.contains("'anonymous' must list distinct TenantPrefixes: 2 to 27"));
    }
    let error = check(&[caller(0, "anonymous", &[], &["myapp-", "myapp-"])]).unwrap_err();
    assert!(error.contains("distinct TenantPrefixes"));
    let error = check(&[caller(0, "anonymous", &[], &["readiness-"])]).unwrap_err();
    assert!(error.contains("readiness-probe") && error.contains("reserves"));
}

#[test]
fn no_tenant_may_have_two_owners() {
    for (first, second) in [
        ("myapp-", "myapp-"),
        ("myapp-", "myapp-eu-"),
        ("myapp-eu-", "myapp-"),
    ] {
        let error = check(&[
            caller(0, "billing-app", &[], &[first]),
            caller(1, "docs-app", &[], &[second]),
        ])
        .unwrap_err();
        assert_eq!(
            error,
            format!(
                "ReportsServer:Gateway:Tenants for callers 'billing-app' and 'docs-app' have the tenant prefixes '{first}' and '{second}', which overlap: one starts with the other, so both callers would own the same tenants."
            )
        );
    }
    for (owner, lister) in [(0, 1), (1, 0)] {
        let error = check(&[
            caller(owner, "billing-app", &[], &["myapp-"]),
            caller(lister, "anonymous", &["acme", WORKSPACE], &[]),
        ])
        .unwrap_err();
        assert!(error.contains(&format!(
            "'anonymous' lists the tenant ID '{WORKSPACE}', which is under the tenant prefix 'myapp-' of caller 'billing-app'."
        )));
    }
    let error = check(&[caller(0, "anonymous", &["myapp-legacy"], &["myapp-"])]).unwrap_err();
    assert!(error.contains(
        "'anonymous' lists the tenant ID 'myapp-legacy', which is under its own tenant prefix 'myapp-'. A prefix's tenants"
    ));
    assert!(error.ends_with("so no caller may list one."));
}
