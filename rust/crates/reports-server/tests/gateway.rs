//! Gateway mode through the whole server: caller, tenant, renderer, and back. The gateway crate
//! tests the rest.

mod support;

use reports_core::{ConversionError, ConversionErrorKind};
use serde_json::Value;
use support::{CREDENTIAL, FakeConverter, SAFE, TestServer, api_key_settings, problem, send};

/// A gateway whose caller `billing` has the tenants `contoso`, at `renderer`, and `fabrikam`,
/// which has none.
fn settings(renderer: &str) -> Vec<String> {
    let mut settings = api_key_settings("reports.convert");
    settings.extend(
        [
            "Mode=Gateway",
            "Gateway:AllowHttpRenderers=true",
            "Gateway:Tenants:0:CallerId=billing",
            "Gateway:Tenants:0:Tenants:0=contoso",
            "Gateway:Tenants:0:Tenants:1=fabrikam",
            "Gateway:Records:Store=Configuration",
            "Gateway:Records:Renderers:0:TenantId=contoso",
            &format!("Gateway:Records:Renderers:0:Url={renderer}"),
            &format!("Gateway:Records:Renderers:0:ApiKey={CREDENTIAL}"),
        ]
        .map(|setting| format!("--ReportsServer:{setting}")),
    );
    settings
}

#[tokio::test]
async fn a_conversion_reaches_its_tenants_renderer() {
    let converter = FakeConverter::new(async |call, sink, _| {
        if call > 1 {
            return Err(ConversionError::new(
                ConversionErrorKind::SignalTimeout,
                "No signal.",
            ));
        }
        send(&sink, "%PDF-1.7 ").await?;
        send(&sink, "%%EOF").await
    });
    let renderer = TestServer::start(converter.clone(), &api_key_settings("reports.convert")).await;
    let gateway = TestServer::start_with(None, None, &settings(&renderer.url(""))).await;
    let convert = async |tenant: Option<&str>, credential: &str| {
        let mut request = gateway.convert(SAFE, credential);
        if let Some(tenant) = tenant {
            request = request.header("X-Reports-Tenant", tenant);
        }
        request.send().await.unwrap()
    };

    let response = convert(Some("contoso"), CREDENTIAL).await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "application/pdf");
    assert_eq!(response.text().await.unwrap(), "%PDF-1.7 %%EOF");
    let body = problem(
        convert(Some("contoso"), CREDENTIAL).await,
        422,
        "SignalTimeout",
    )
    .await;
    assert_eq!(body["detail"], "No signal.");

    problem(convert(Some("contoso"), "").await, 401, "Unauthorized").await;
    problem(convert(Some("adatum"), CREDENTIAL).await, 403, "Forbidden").await;
    problem(convert(None, CREDENTIAL).await, 400, "InvalidRequest").await;
    let response = convert(Some("fabrikam"), CREDENTIAL).await;
    assert_eq!(response.headers()["retry-after"], "5");
    problem(response, 503, "BrowserUnavailable").await;
    assert_eq!(converter.calls(), 2);
    gateway.stop().await;
    renderer.stop().await;
}

#[tokio::test]
async fn the_tenant_route_exists_only_with_provisioning() {
    let records = tempfile::tempdir().unwrap();
    let mut settings = api_key_settings("reports.tenants");
    settings
        .push("--ReportsServer:Authentication:ApiKeys:0:Permissions:1=reports.diagnostics".into());
    settings.extend(
        [
            "Mode=Gateway",
            "Gateway:AllowHttpRenderers=true",
            "Gateway:Tenants:0:CallerId=billing",
            "Gateway:Tenants:0:TenantPrefixes:0=myapp-",
            "Gateway:Records:Store=File",
            &format!("Gateway:Records:Path={}", records.path().display()),
            "Gateway:Provisioning:Mode=OnDemand",
            "Gateway:Provisioning:Url=http://127.0.0.1:1",
            "Gateway:Provisioning:ApiKey=gateway.abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGH",
        ]
        .map(|setting| format!("--ReportsServer:{setting}")),
    );
    let gateway = TestServer::start_with(None, None, &settings).await;
    let delete = async |tenant: &str, credential: &str| {
        let url = gateway.url(&format!("/tenants/{tenant}"));
        let request = gateway
            .client
            .delete(url)
            .header("X-Reports-Api-Key", credential);
        request.send().await.unwrap()
    };
    problem(delete("myapp-1", "x").await, 401, "Unauthorized").await;
    problem(delete("contoso", CREDENTIAL).await, 403, "Forbidden").await;
    problem(delete("Not%20One", CREDENTIAL).await, 400, "InvalidRequest").await;
    // Nothing listens where the provisioning service should be.
    problem(
        delete("myapp-1", CREDENTIAL).await,
        503,
        "BrowserUnavailable",
    )
    .await;
    let get = gateway
        .client
        .get(gateway.url("/tenants/myapp-1"))
        .send()
        .await
        .unwrap();
    assert_eq!(get.headers()["allow"], "DELETE");
    problem(get, 405, "InvalidRequest").await;

    let openapi = gateway.client.get(gateway.url("/openapi/v1.json"));
    let openapi = openapi
        .header("X-Reports-Api-Key", CREDENTIAL)
        .send()
        .await
        .unwrap();
    let openapi: Value = serde_json::from_str(&openapi.text().await.unwrap()).unwrap();
    assert!(openapi["paths"]["/tenants/{tenantId}"]["delete"].is_object());
    gateway.stop().await;
}
