use super::*;

/// `alpha-app` in `acme`, `beta-app` in `acme` and `globex`, and `gamma-app` in none.
fn callers() -> Vec<String> {
    [
        caller(0, "alpha-app", &["acme"], &[]),
        caller(1, "beta-app", &["acme", "globex"], &[]),
    ]
    .concat()
}

#[tokio::test]
async fn conversions_reach_the_tenants_renderer_with_that_renderers_own_key() {
    let (acme, globex) = (echo_renderer().await, echo_renderer().await);
    let under = Harness::start(
        &[
            callers(),
            renderer(0, "acme", &acme.url(), "acme-key"),
            renderer(
                1,
                "globex",
                &format!("{}/base/", globex.url()),
                "globex-key",
            ),
        ]
        .concat(),
    );
    // One tenant: the header may be left out, be empty, or name that tenant.
    for tenants in [&[][..], &["acme"], &[""]] {
        let answer = under.convert_as("alpha-app", tenants).await;
        assert_eq!(answer.pdf(), "%PDF-1.7 acme-key");
    }
    // Several tenants: the header picks one of them.
    let answer = under.convert_as("beta-app", &["globex"]).await;
    assert_eq!(answer.pdf(), "%PDF-1.7 globex-key");
    assert_eq!(acme.requests().len(), 3);
    assert_eq!(acme.requests()[0].path, "/convert");
    assert_eq!(globex.requests()[0].path, "/base/convert");
}

#[tokio::test]
async fn membership_decides_and_the_header_only_selects() {
    let server = echo_renderer().await;
    let under = Harness::start(
        &[
            callers(),
            renderer(0, "acme", &server.url(), KEY),
            renderer(1, "initech", &server.url(), KEY),
        ]
        .concat(),
    );
    let none = under.convert_as("gamma-app", &["acme"]).await;
    let none = none.expect(403, "Forbidden", None);
    assert_eq!(none.title, "Forbidden");
    assert_eq!(
        none.detail,
        "The caller does not belong to any product tenant."
    );
    for (caller, tenant) in [
        ("alpha-app", "initech"),
        ("beta-app", "initech"),
        ("beta-app", "../ACME"),
        ("beta-app", "acme, globex"),
        ("beta-app", "\u{e9}"),
    ] {
        let answer = under.convert_as(caller, &[tenant]).await;
        let problem = answer.expect(403, "Forbidden", None);
        assert!(problem.detail.contains("requested product tenant"));
    }
    for tenants in [&[][..], &[""]] {
        let answer = under.convert_as("beta-app", tenants).await;
        let problem = answer.expect(400, "InvalidRequest", None);
        assert_eq!(
            problem.detail,
            "Name the product tenant in the X-Reports-Tenant header."
        );
    }
    // Two lines are ambiguous, even when both name a member or one is empty.
    for (caller, tenants) in [
        ("beta-app", ["acme", "globex"]),
        ("alpha-app", ["", "acme"]),
    ] {
        let answer = under.convert_as(caller, &tenants).await;
        let problem = answer.expect(400, "InvalidRequest", None);
        assert_eq!(problem.detail, "Send the X-Reports-Tenant header once.");
    }
    assert!(server.requests().is_empty());

    let denied = under.logs.with_id(52);
    assert_eq!(denied.len(), 10);
    assert_eq!(denied[0].target, "Atli.Reports.Server.Gateway");
    assert_eq!(denied[0].get("CallerId"), Some("gamma-app"));
    assert_eq!(denied[0].get("Rejection"), Some("NoTenants"));
    assert_eq!(
        denied[0].message(),
        "Caller gamma-app was refused a tenant (NoTenants)."
    );
}

#[tokio::test]
async fn nothing_of_the_callers_request_reaches_the_renderer() {
    let server = pdf_renderer("%PDF-1.7").await;
    let under = Harness::start(&one_tenant(&server.url()));
    let html = "<!doctype html><p>Invoice &amp; \"total\" <b>42</b></p>";
    let answer = under.send("anonymous", &["acme"], html).collect().await;
    assert_eq!(answer.pdf(), "%PDF-1.7");

    let requests = server.requests();
    let [received] = &requests[..] else {
        panic!("one request")
    };
    assert_eq!(received.method, "POST");
    assert_eq!(received.header("x-reports-api-key"), Some(KEY));
    let allowed = [
        "host",
        "x-reports-api-key",
        "content-type",
        "transfer-encoding",
    ];
    for (name, value) in &received.headers {
        assert!(allowed.contains(&&*name.to_ascii_lowercase()), "{name}");
        assert!(!value.contains("caller"), "{name}: {value}");
    }
    let body: serde_json::Value = serde_json::from_slice(&received.body).unwrap();
    assert_eq!(body["html"], html);
    let mut members: Vec<_> = body.as_object().unwrap().keys().collect();
    members.sort();
    assert_eq!(members, ["html", "options"]);
}

#[tokio::test]
async fn a_renderer_that_rejects_the_gateways_key_is_unavailable() {
    let server = FakeServer::start(|mut exchange| async move {
        exchange
            .problem("401 Unauthorized", r#"{"kind":"Unauthorized"}"#)
            .await;
    })
    .await;
    let under = Harness::start(&one_tenant(&server.url()));
    // Not 401: the caller's own credentials are fine.
    under.convert().await.unavailable();
    let rejected = under.logs.single(44);
    assert_eq!(rejected.level, Level::ERROR);
    assert_eq!(rejected.get("TenantId"), Some("acme"));
    assert_eq!(rejected.get("StatusCode"), Some("401"));
    assert_eq!(
        rejected.message(),
        "The renderer of tenant acme (sandbox (null)) rejected the gateway's credential with 401. Check the tenant's renderer record."
    );
    assert!(!under.logs.mention(KEY) && !under.logs.mention("<p>x</p>"));
}

#[tokio::test]
async fn the_request_span_names_the_tenant() {
    let server = pdf_renderer("%PDF-1.7").await;
    let under = Harness::start(&one_tenant(&server.url()));
    let span = tracing::info_span!("request", atli.reports.tenant = tracing::field::Empty);
    let mut parts = parts("anonymous", &[]);
    let lease = tracing::Instrument::instrument(under.gateway.admit(&mut parts), span).await;
    assert!(lease.is_ok());
    let recorded = lock(&under.logs.recorded);
    assert_eq!(recorded.span_fields[crate::TENANT_TAG], "acme");
}

#[tokio::test]
async fn a_conversion_without_an_admitted_tenant_is_refused() {
    let server = pdf_renderer("%PDF-1.7").await;
    let under = Harness::start(&one_tenant(&server.url()));
    let request = ConvertRequest {
        html: "x".into(),
        options: PdfOptions::default(),
    };
    let (sink, _chunks) = mpsc::channel(1);
    let result = under
        .gateway
        .convert(
            request,
            http::Extensions::new(),
            sink,
            CancellationToken::new(),
        )
        .await;
    assert_eq!(result.unwrap_err().kind, ConversionErrorKind::RenderFailed);
    assert!(server.requests().is_empty());
}
