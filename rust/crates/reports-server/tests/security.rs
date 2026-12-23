//! Authentication, permissions, and admission, before the body is read.

mod support;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use jsonwebtoken::{Algorithm, EncodingKey, Header, jwk::Jwk};
use reports_core::BoxFuture;
use reports_server::MetadataSource;
use serde_json::{Value, json};
use support::{
    CREDENTIAL, FakeConverter, SAFE, TestServer, api_key_settings, eventually, key_settings,
    problem, send,
};
use tokio::sync::Semaphore;

const ISSUER: &str = "https://identity.example.test/";
const AUDIENCE: &str = "atli-reports";

#[tokio::test]
async fn invalid_security_settings_fail_at_startup() {
    for arguments in [
        &["--ReportsServer:Authentication:Mode="][..],
        &["--environment=Development"],
        &[
            "--ReportsServer:Authentication:Mode=ApiKey",
            "--ReportsServer:Authentication:ApiKeys:0:Hash=invalid",
        ],
        &[
            "--ReportsServer:Authentication:Mode=JwtBearer",
            "--ReportsServer:Authentication:Jwt:Authority=http://identity.test",
        ],
        &[
            "--ReportsServer:Authentication:Mode=None",
            "--ReportsServer:MaxConcurrentRequests=0",
        ],
        &[
            "--ReportsServer:Authentication:Mode=None",
            "--ReportsServer:Mode=Other",
        ],
        // Whoever reaches such a gateway would convert as its one caller.
        &[
            "--ReportsServer:Authentication:Mode=None",
            "--ReportsServer:Mode=Gateway",
        ],
    ] {
        let arguments: Vec<String> = arguments.iter().map(|&argument| argument.into()).collect();
        assert!(
            support::build(None, None, &arguments).is_err(),
            "{arguments:?}"
        );
    }
}

#[tokio::test]
async fn wrong_credentials_are_401_before_the_body_is_judged() {
    let converter = FakeConverter::succeeds();
    let server = TestServer::start(converter.clone(), &api_key_settings("reports.convert")).await;
    let unknown = format!("missing.{}", "x".repeat(43));
    let wrong = format!("{CREDENTIAL}wrong");
    for credential in ["", &wrong, &unknown, "primary", ".x"] {
        // None of these headers is an identity.
        let response = server
            .convert("not json", credential)
            .header("X-Tenant-Id", "billing")
            .header("X-MS-CLIENT-PRINCIPAL-ID", "billing")
            .header("X-Reports-Caller-Id", "billing")
            .send()
            .await
            .unwrap();
        assert_eq!(response.headers()["www-authenticate"], "ReportsApiKey");
        let body = problem(response, 401, "Unauthorized").await;
        assert_eq!(
            body["detail"],
            "Valid conversion service credentials are required."
        );
    }
    let twice = server
        .convert(SAFE, CREDENTIAL)
        .header("X-Reports-Api-Key", CREDENTIAL)
        .send()
        .await
        .unwrap();
    problem(twice, 401, "Unauthorized").await;
    assert_eq!(converter.calls(), 0);
    server.stop().await;
}

#[tokio::test]
async fn permissions_are_separate() {
    let get = async |server: &TestServer, path: &str, credential: &str| {
        let mut request = server.client.get(server.url(path));
        if !credential.is_empty() {
            request = request.header("X-Reports-Api-Key", credential);
        }
        request.send().await.unwrap()
    };
    let converter = FakeConverter::succeeds();
    let server = TestServer::start(converter.clone(), &api_key_settings("reports.convert")).await;
    assert_eq!(
        server
            .convert(SAFE, CREDENTIAL)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    for path in ["/openapi/v1.json", "/health/details"] {
        problem(get(&server, path, CREDENTIAL).await, 403, "Forbidden").await;
        problem(get(&server, path, "").await, 401, "Unauthorized").await;
    }
    server.stop().await;

    let server =
        TestServer::start(converter.clone(), &api_key_settings("reports.diagnostics")).await;
    let refused = server.convert("not json", CREDENTIAL).send().await.unwrap();
    problem(refused, 403, "Forbidden").await;
    for path in ["/health/live", "/health/ready"] {
        let response = get(&server, path, "").await;
        assert_eq!(response.headers()["cache-control"], "no-store, no-cache");
        let body: Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
        assert_eq!(
            body.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["status"]
        );
    }
    let details = get(&server, "/health/details", CREDENTIAL)
        .await
        .text()
        .await
        .unwrap();
    assert!(details.contains("\"conversion_health\""), "{details}");
    let openapi = get(&server, "/openapi/v1.json", CREDENTIAL).await;
    assert_eq!(
        openapi.headers()["content-type"],
        "application/json;charset=utf-8"
    );
    let openapi: Value = serde_json::from_str(&openapi.text().await.unwrap()).unwrap();
    let scheme = &openapi["components"]["securitySchemes"]["ReportsAuthentication"];
    assert_eq!(scheme["type"], "apiKey");
    assert_eq!(scheme["name"], "X-Reports-Api-Key");
    assert_eq!(openapi["servers"][0]["url"], server.url(""));
    assert_eq!(converter.calls(), 1);
    server.stop().await;
}

#[tokio::test]
async fn overlapping_keys_work_but_not_expired_or_revoked_ones() {
    let keys = ["replacement", "expired", "revoked"].map(|id| format!("{id}.{}", "y".repeat(43)));
    let mut settings = api_key_settings("reports.convert");
    for (index, (key, id)) in keys
        .iter()
        .zip(["replacement", "expired", "revoked"])
        .enumerate()
    {
        settings.extend(key_settings(
            index + 1,
            id,
            key,
            "reports.convert",
            "billing",
        ));
    }
    settings.push("--ReportsServer:Authentication:ApiKeys:2:ExpiresAt=2000-01-01T00:00:00Z".into());
    settings.push("--ReportsServer:Authentication:ApiKeys:3:Enabled=false".into());
    let server = TestServer::start(FakeConverter::succeeds(), &settings).await;
    let [replacement, expired, revoked] = &keys;
    for (key, status) in [
        (CREDENTIAL, 200),
        (replacement, 200),
        (expired, 401),
        (revoked, 401),
    ] {
        assert_eq!(
            server.convert(SAFE, key).send().await.unwrap().status(),
            status,
            "{key}"
        );
    }
    server.stop().await;
}

/// A converter that holds each conversion until the returned semaphore has a permit for it, and
/// says when one entered.
fn blocking() -> (Arc<FakeConverter>, Arc<Semaphore>, Arc<Semaphore>) {
    let (entered, release) = (Arc::new(Semaphore::new(0)), Arc::new(Semaphore::new(0)));
    let gates = (Arc::clone(&entered), Arc::clone(&release));
    let converter = FakeConverter::new(move |_, _, _| {
        let (entered, release) = gates.clone();
        async move {
            entered.add_permits(1);
            release.acquire().await.unwrap().forget();
            Ok(())
        }
    });
    (converter, entered, release)
}

#[tokio::test]
async fn a_caller_has_one_quota_whatever_its_key_or_headers_say() {
    let (converter, entered, release) = blocking();
    let rotated = "rotated.abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG";
    let mut settings = api_key_settings("reports.convert");
    settings.extend(key_settings(
        1,
        "rotated",
        rotated,
        "reports.convert",
        "billing",
    ));
    settings.extend([
        "--ReportsServer:Limits:MaxConcurrentRequestsPerCaller=1".into(),
        "--ReportsServer:Callers:0:CallerId=billing".into(),
        "--ReportsServer:Callers:0:Limits:MaxRequestBodyBytes=1024".into(),
    ]);
    let server = TestServer::start(converter.clone(), &settings).await;
    let first = tokio::spawn(server.convert(SAFE, CREDENTIAL).send());
    entered.acquire().await.unwrap().forget();
    let busy = server
        .convert(SAFE, rotated)
        .header("X-Tenant-Id", "another-tenant")
        .header("X-Reports-Caller-Id", "another-caller")
        .send()
        .await
        .unwrap();
    assert_eq!(busy.headers()["retry-after"], "1");
    assert_eq!(busy.headers()["connection"], "close");
    let body = problem(busy, 429, "Busy").await;
    assert_eq!(body["title"], "Conversion capacity is exhausted.");
    assert_eq!(
        body["detail"],
        "The in-flight request limit was reached. Retry later."
    );
    assert_eq!(converter.calls(), 1);
    release.add_permits(2);
    assert_eq!(first.await.unwrap().unwrap().status(), 200);
    assert_eq!(
        server
            .convert(SAFE, CREDENTIAL)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    server.stop().await;
}

#[tokio::test]
async fn callers_share_the_servers_limit() {
    let (converter, entered, release) = blocking();
    let other = format!("other.{}", "x".repeat(43));
    let mut settings = api_key_settings("reports.convert");
    settings.extend(key_settings(1, "other", &other, "reports.convert", "other"));
    settings.push("--ReportsServer:MaxConcurrentRequests=1".into());
    let server = TestServer::start(converter, &settings).await;
    let first = tokio::spawn(server.convert(SAFE, CREDENTIAL).send());
    entered.acquire().await.unwrap().forget();
    let busy = server.convert(SAFE, &other).send().await.unwrap();
    assert_eq!(busy.headers()["retry-after"], "1");
    problem(busy, 503, "Busy").await;
    release.add_permits(2);
    assert_eq!(first.await.unwrap().unwrap().status(), 200);
    assert_eq!(
        server.convert(SAFE, &other).send().await.unwrap().status(),
        200
    );
    server.stop().await;
}

/// The place is free by the time the client knows its request is over: a client that sends one
/// request after another never meets its own limit.
#[tokio::test]
async fn sequential_requests_never_meet_a_limit_of_one() {
    let converter = FakeConverter::new(async |call, sink, _| match call % 3 {
        0 => Ok(()),
        1 => send(&sink, "%PDF-").await,
        _ => Err(support::canceled()),
    });
    let mut settings = api_key_settings("reports.convert");
    settings.push("--ReportsServer:Limits:MaxConcurrentRequestsPerCaller=1".into());
    settings.push("--ReportsServer:Limits:MaxRequestBodyBytes=64".into());
    let server = TestServer::start(converter, &settings).await;
    for round in 0..300 {
        let (body, status) = match round % 5 {
            0 => ("invalid".to_owned(), 400),
            1 => (format!(r#"{{"html":"{}"}}"#, "x".repeat(65)), 413),
            _ => (SAFE.to_owned(), 0),
        };
        let response = server.convert(body, CREDENTIAL).send().await.unwrap();
        let found = response.status().as_u16();
        assert_ne!(found, 429, "round {round}");
        assert!(status == 0 || found == status, "round {round}: {found}");
        response.bytes().await.unwrap();
    }
    server.stop().await;
}

#[tokio::test]
async fn the_deadline_cancels_the_conversion_and_frees_the_place() {
    let converter = FakeConverter::new(async |call, _, cancel| {
        if call == 1 {
            cancel.cancelled().await;
            return Err(support::canceled());
        }
        Ok(())
    });
    let mut settings = api_key_settings("reports.convert");
    settings.push("--ReportsServer:Limits:MaxConcurrentRequestsPerCaller=1".into());
    settings.push("--ReportsServer:Limits:RequestTimeout=00:00:00.100".into());
    let server = TestServer::start(converter, &settings).await;
    let late = server.convert(SAFE, CREDENTIAL).send().await.unwrap();
    let body = problem(late, 504, "Timeout").await;
    assert_eq!(
        body["detail"],
        "The request exceeded the caller's time limit."
    );
    assert_eq!(
        server
            .convert(SAFE, CREDENTIAL)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );

    // It also covers a body that does not arrive.
    let head = format!(
        "POST /convert HTTP/1.1\r\nHost: x\r\nX-Reports-Api-Key: {CREDENTIAL}\r\nContent-Type: application/json\r\nContent-Length: 50\r\n\r\n{{"
    );
    let response = server.raw(head.as_bytes()).await;
    assert!(
        response.text.starts_with("HTTP/1.1 504 "),
        "{}",
        response.text
    );
    server.stop().await;
}

#[tokio::test]
async fn a_client_that_leaves_cancels_its_conversion() {
    for streams in [false, true] {
        let entered = Arc::new(Semaphore::new(0));
        let signal = Arc::clone(&entered);
        let converter = FakeConverter::new(move |call, sink, cancel| {
            let signal = Arc::clone(&signal);
            async move {
                if call == 1 {
                    if streams {
                        send(&sink, "%PDF-").await?;
                    }
                    signal.add_permits(1);
                    cancel.cancelled().await;
                    return Err(support::canceled());
                }
                Ok(())
            }
        });
        let mut settings = api_key_settings("reports.convert");
        settings.push("--ReportsServer:Limits:MaxConcurrentRequestsPerCaller=1".into());
        let server = TestServer::start(converter, &settings).await;
        let first = tokio::spawn(server.convert(SAFE, CREDENTIAL).send());
        entered.acquire().await.unwrap().forget();
        first.abort();
        drop(first.await);
        let freed = eventually(Duration::from_secs(5), async || {
            server
                .convert(SAFE, CREDENTIAL)
                .send()
                .await
                .unwrap()
                .status()
                == 200
        })
        .await;
        assert!(freed, "streaming: {streams}");
        server.stop().await;
    }
}

/// Even when the client stopped reading, so that nothing asks for the next chunk.
#[tokio::test]
async fn the_deadline_resets_a_response_that_started() {
    for flood in [false, true] {
        let converter = FakeConverter::new(move |_, sink, cancel| async move {
            send(&sink, "%PDF-").await?;
            loop {
                tokio::select! {
                    () = cancel.cancelled() => return Err(support::canceled()),
                    sent = send(&sink, vec![b'x'; 1024 * 1024]), if flood => sent?,
                }
            }
        });
        let mut settings = api_key_settings("reports.convert");
        settings.push("--ReportsServer:Limits:MaxConcurrentRequestsPerCaller=1".into());
        settings.push("--ReportsServer:Limits:RequestTimeout=00:00:00.300".into());
        let server = TestServer::start(converter, &settings).await;
        let response = server.convert(SAFE, CREDENTIAL).send().await.unwrap();
        assert_eq!(response.status(), 200);
        // Not reading here: with `flood` the socket's buffers are full by now.
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(response.bytes().await.is_err());
        server.stop().await;
    }
}

/// An identity provider whose documents the test decides.
#[derive(Default)]
struct Provider {
    documents: Mutex<HashMap<String, String>>,
    requests: Mutex<Vec<String>>,
    /// It takes requests and never answers.
    hangs: bool,
}

impl Provider {
    fn publish(&self, keys: &[&SigningKey]) {
        let keys: Vec<&Jwk> = keys.iter().map(|key| &key.public).collect();
        let mut documents = self.documents.lock().unwrap();
        documents.insert(
            format!("{ISSUER}.well-known/openid-configuration"),
            json!({"issuer": ISSUER, "jwks_uri": format!("{ISSUER}keys")}).to_string(),
        );
        documents.insert(format!("{ISSUER}keys"), json!({"keys": keys}).to_string());
    }
}

impl MetadataSource for Provider {
    fn fetch(&self, url: String) -> BoxFuture<'static, Result<Vec<u8>, String>> {
        let document = self.documents.lock().unwrap().get(&url).cloned();
        self.requests.lock().unwrap().push(url);
        let hangs = self.hangs;
        Box::pin(async move {
            if hangs {
                std::future::pending::<()>().await;
            }
            document.map(String::into_bytes).ok_or("not found".into())
        })
    }
}

struct SigningKey {
    id: &'static str,
    algorithm: Algorithm,
    private: EncodingKey,
    public: Jwk,
}

impl SigningKey {
    fn new(id: &'static str, algorithm: Algorithm) -> Self {
        let private = if algorithm == Algorithm::ES256 {
            let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
            EncodingKey::from_ec_pem(key.serialize_pem().as_bytes())
        } else {
            let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_RSA_SHA256).unwrap();
            EncodingKey::from_rsa_pem(key.serialize_pem().as_bytes())
        }
        .unwrap();
        let mut public = Jwk::from_encoding_key(&private, algorithm).unwrap();
        public.common.key_id = Some(id.into());
        Self {
            id,
            algorithm,
            private,
            public,
        }
    }

    fn sign(&self, claims: &Value) -> String {
        let mut header = Header::new(self.algorithm);
        header.kid = Some(self.id.into());
        jsonwebtoken::encode(&header, claims, &self.private).unwrap()
    }
}

fn now() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap();
    i64::try_from(elapsed.as_secs()).unwrap()
}

fn claims() -> Value {
    json!({
        "iss": ISSUER, "aud": AUDIENCE, "sub": "billing", "roles": ["reports.convert"],
        "nbf": now() - 7200, "exp": now() + 300,
        "permissions": "other reports.convert", "scp": "other reports.convert",
        "ATLI.REPORTS.PERMISSION": "reports.convert", "atli.reports.permission": "reports.convert",
        "atli.reports.caller": "forged",
    })
}

async fn jwt_server(provider: &Arc<Provider>, arguments: &[&str]) -> TestServer {
    jwt_server_with(FakeConverter::succeeds(), provider, arguments).await
}

async fn jwt_server_with(
    converter: Arc<FakeConverter>,
    provider: &Arc<Provider>,
    arguments: &[&str],
) -> TestServer {
    let mut settings = vec![
        "--ReportsServer:Authentication:Mode=JwtBearer".to_owned(),
        format!("--ReportsServer:Authentication:Jwt:Authority={ISSUER}"),
        format!("--ReportsServer:Authentication:Jwt:Audience={AUDIENCE}"),
    ];
    settings.extend(arguments.iter().map(|&argument| argument.to_owned()));
    let metadata: Arc<dyn MetadataSource> = provider.clone();
    TestServer::start_with(Some(converter), Some(metadata), &settings).await
}

async fn convert_with(server: &TestServer, token: &str) -> reqwest::Response {
    let request = server
        .convert(SAFE, "")
        .header("Authorization", format!("Bearer {token}"));
    request.send().await.unwrap()
}

#[tokio::test]
async fn only_valid_tokens_with_the_permission_convert() {
    let key = SigningKey::new("trusted", Algorithm::ES256);
    let impostor = SigningKey::new("trusted", Algorithm::ES256);
    let provider = Arc::new(Provider::default());
    provider.publish(&[&key]);
    let server = jwt_server(&provider, &[]).await;
    let with = |name: &str, value: Value| {
        let mut claims = claims();
        claims[name] = value;
        claims
    };
    let without = |name: &str| {
        let mut claims = claims();
        claims.as_object_mut().unwrap().remove(name);
        claims
    };
    for (scenario, claims, status) in [
        ("valid", claims(), 200),
        (
            "one of several audiences",
            with("aud", json!(["x", AUDIENCE])),
            200,
        ),
        ("within the clock skew", with("exp", json!(now() - 15)), 200),
        (
            "wrong issuer",
            with("iss", json!("https://other.example.test/")),
            401,
        ),
        ("wrong audience", with("aud", json!("some-other-api")), 401),
        (
            "audience with a slash more",
            with("aud", json!("atli-reports/")),
            401,
        ),
        ("expired", with("exp", json!(now() - 3600)), 401),
        ("no expiry", without("exp"), 401),
        ("not yet valid", with("nbf", json!(now() + 3600)), 401),
        ("no subject", without("sub"), 401),
        ("two subjects", with("sub", json!(["a", "b"])), 401),
        ("no permission", without("roles"), 403),
        (
            "a role that contains the permission",
            with("roles", json!("other reports.convert")),
            403,
        ),
    ] {
        let token = key.sign(&claims);
        let response = convert_with(&server, &token).await;
        assert_eq!(response.status(), status, "{scenario}");
        if status == 401 {
            assert_eq!(response.headers()["www-authenticate"], "Bearer");
        }
        if status != 200 {
            assert!(!response.text().await.unwrap().contains(&token));
        }
    }
    let unsigned = {
        let token = key.sign(&claims());
        let (message, _) = token.rsplit_once('.').unwrap();
        format!("{message}.")
    };
    for token in [&impostor.sign(&claims()), &unsigned, "x", "a.b.c", ""] {
        assert_eq!(convert_with(&server, token).await.status(), 401, "{token}");
    }
    server.stop().await;
}

#[tokio::test]
async fn the_configured_claims_carry_permission_and_caller() {
    let key = SigningKey::new("trusted", Algorithm::ES256);
    let provider = Arc::new(Provider::default());
    provider.publish(&[&key]);
    let converter = FakeConverter::succeeds();
    let server = jwt_server_with(Arc::clone(&converter), &provider, &[]).await;
    convert_with(&server, &key.sign(&claims())).await;
    // Turns go by the same key as limits: a caller is one only within its issuer.
    assert_eq!(*converter.caller(), format!("{ISSUER}\nbilling"));
    server.stop().await;
    for (claim, status) in [("scp", 200), ("permissions", 403), ("roles", 200)] {
        let setting = format!("--ReportsServer:Authentication:Jwt:PermissionClaimType={claim}");
        let server = jwt_server(&provider, &[&setting]).await;
        assert_eq!(
            convert_with(&server, &key.sign(&claims())).await.status(),
            status,
            "{claim}"
        );
        server.stop().await;
    }
}

#[tokio::test]
async fn signing_keys_are_discovered_once_and_again_when_they_rotate() {
    let old = SigningKey::new("old", Algorithm::RS256);
    let new = SigningKey::new("new", Algorithm::RS256);
    let unknown = SigningKey::new("unknown", Algorithm::RS256);
    let provider = Arc::new(Provider::default());
    let server = jwt_server(&provider, &[]).await;
    let requests = || provider.requests.lock().unwrap().len();

    assert_eq!(convert_with(&server, "x").await.status(), 401);
    assert_eq!(requests(), 0, "a token that is not one costs no request");
    provider.publish(&[&old]);
    for _ in 0..3 {
        assert_eq!(
            convert_with(&server, &old.sign(&claims())).await.status(),
            200
        );
    }
    assert_eq!(requests(), 2, "the discovery document and the keys, once");

    provider.publish(&[&old, &new]);
    for key in [&new, &old] {
        assert_eq!(
            convert_with(&server, &key.sign(&claims())).await.status(),
            200
        );
    }
    assert_eq!(requests(), 4);

    // Forged key IDs cannot make the server fetch over and over.
    for _ in 0..3 {
        assert_eq!(
            convert_with(&server, &unknown.sign(&claims()))
                .await
                .status(),
            401
        );
    }
    assert_eq!(requests(), 4);
    server.stop().await;
}

/// The deadline covers authentication, and nobody gets in without metadata.
#[tokio::test]
async fn an_identity_provider_that_hangs_costs_no_more_than_the_deadline() {
    let key = SigningKey::new("trusted", Algorithm::ES256);
    let token = key.sign(&claims());
    let hanging = Arc::new(Provider {
        hangs: true,
        ..Provider::default()
    });
    let limit = "--ReportsServer:Limits:RequestTimeout=00:00:00.300";
    let server = jwt_server(&hanging, &[limit]).await;
    let started = std::time::Instant::now();
    let answers = futures_util::future::join_all((0..10).map(|_| convert_with(&server, &token)));
    for response in answers.await {
        problem(response, 504, "Timeout").await;
    }
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(hanging.requests.lock().unwrap().len(), 1);
    server.stop().await;

    let down = Arc::new(Provider::default());
    let server = jwt_server(&down, &[]).await;
    for _ in 0..3 {
        problem(convert_with(&server, &token).await, 401, "Unauthorized").await;
    }
    assert_eq!(
        down.requests.lock().unwrap().len(),
        1,
        "the failure is remembered"
    );
    server.stop().await;
}
