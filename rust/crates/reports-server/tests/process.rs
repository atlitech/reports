//! The server as a process: its configuration, logs, exit, and telemetry, with the real engine.

mod support;

use std::{
    os::unix::fs::PermissionsExt,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::Value;
use support::eventually;
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    net::TcpListener,
    process::{Child, Command},
};

const MISSING_LIBRARY: &str = "echo 'chrome-headless-shell: error while loading shared libraries: libnss3.so: cannot open shared object file' >&2; exit 127";

fn command(arguments: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_reports-server"));
    command
        .args([
            "--urls=http://127.0.0.1:0",
            "--ReportsServer:Authentication:Mode=None",
        ])
        .args(arguments)
        .env_remove("OTEL_EXPORTER_OTLP_ENDPOINT")
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    command
}

struct Process {
    child: Child,
    url: String,
    output: Arc<Mutex<String>>,
    client: reqwest::Client,
}

impl Process {
    async fn start(arguments: &[&str]) -> Self {
        let mut child = command(arguments).spawn().unwrap();
        let output = Arc::new(Mutex::new(String::new()));
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let copy = Arc::clone(&output);
        tokio::spawn(async move {
            while let Ok(Some(line)) = lines.next_line().await {
                let mut copy = copy.lock().unwrap();
                copy.push_str(&line);
                copy.push('\n');
            }
        });
        let started = eventually(Duration::from_secs(60), async || {
            output.lock().unwrap().contains("Content root path: ")
        })
        .await;
        let text = output.lock().unwrap().clone();
        assert!(started, "{text}");
        let (_, rest) = text.split_once("Now listening on: ").unwrap();
        Self {
            child,
            url: rest.lines().next().unwrap().to_owned(),
            output,
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
        }
    }

    async fn get(&self, path: &str) -> (u16, Value) {
        let response = self
            .client
            .get(format!("{}{path}", self.url))
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        (
            status,
            serde_json::from_str(&response.text().await.unwrap()).unwrap(),
        )
    }

    async fn convert(&self, body: &'static str) -> reqwest::Response {
        self.client
            .post(format!("{}/convert", self.url))
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap()
    }

    async fn signal(&self) {
        let id = self.child.id().unwrap().to_string();
        let mut kill = Command::new("kill");
        let status = kill.args(["-TERM", &id]).status().await.unwrap();
        assert!(status.success());
    }

    /// Asks the server to stop, and returns its output once it has.
    async fn terminate(mut self) -> String {
        self.signal().await;
        let exit = tokio::time::timeout(Duration::from_secs(30), self.child.wait()).await;
        assert!(exit.unwrap().unwrap().success());
        self.output.lock().unwrap().clone()
    }
}

/// A script in place of the browser.
struct FakeBrowser(tempfile::TempDir);

impl FakeBrowser {
    fn new(body: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("browser.sh");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
        Self(directory)
    }

    fn setting(&self) -> String {
        let path = self.0.path().join("browser.sh");
        format!("--ReportsEngine:Browser:ExecutablePath={}", path.display())
    }
}

#[tokio::test]
async fn invalid_settings_exit_with_the_reason() {
    for (argument, message) in [
        (
            "--ReportsServer:Authentication:Mode=",
            "Configure ReportsServer:Authentication:Mode as ApiKey or JwtBearer.",
        ),
        (
            "--ReportsServer:Mode=Other",
            "ReportsServer:Mode must be Integrated (the default) or Gateway.",
        ),
        (
            "--HostOptions:ShutdownTimeout=00:00:00",
            "HostOptions:ShutdownTimeout must be positive and at most one day.",
        ),
        (
            "--ReportsServer:MaxConcurrentRequests=x",
            "Failed to convert configuration value 'x' at 'ReportsServer:MaxConcurrentRequests'",
        ),
        (
            "--ReportsEngine:Concurrency:MaxConcurrentConversions=-1",
            "MaxConcurrentConversions",
        ),
        ("--urls=foo", "Invalid url: 'foo'"),
    ] {
        let output = command(&[argument])
            .stderr(Stdio::piped())
            .output()
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{argument}");
        let text = String::from_utf8_lossy(&output.stderr);
        assert!(text.contains(message), "{argument}: {text}");
    }
}

#[tokio::test]
async fn a_browser_that_cannot_start_makes_the_server_unready_with_the_reason() {
    let browser = FakeBrowser::new(MISSING_LIBRARY);
    let server = Process::start(&[&browser.setting()]).await;
    let (status, details) = server.get("/health/details").await;
    assert_eq!(
        (status, details["status"].as_str()),
        (503, Some("Unhealthy"))
    );
    let check = &details["checks"]["browser"];
    let description = check["description"].as_str().unwrap();
    for part in [
        "The browser failed to start (",
        "retrying in the background",
        "exited with code 127",
        "libnss3.so: cannot open shared object file",
    ] {
        assert!(description.contains(part), "{description}");
    }
    assert_eq!(details["checks"]["conversion_health"]["status"], "Healthy");
    assert_eq!(server.get("/health/ready").await.0, 503);
    assert_eq!(
        server.get("/health/live").await.0,
        200,
        "a restart would not repair the browser"
    );
    let output = server.terminate().await;
    assert!(output.contains("fail: Atli.Reports.Engine.Chromium.Browser.BrowserManager[301]\n"));
    assert!(output.contains("DefaultHealthCheckService[103]\n      Health check browser with status Unhealthy completed after "));
}

#[tokio::test]
async fn without_warm_up_the_server_is_ready_before_the_browser_starts() {
    let browser = FakeBrowser::new(MISSING_LIBRARY);
    let arguments = [
        "--ReportsEngine:Browser:WarmUpOnStartup=false",
        &browser.setting(),
    ];
    let server = Process::start(&arguments).await;
    let (status, details) = server.get("/health/details").await;
    assert_eq!(status, 200, "{details}");
    server.terminate().await;

    let missing = [
        "--ReportsEngine:Browser:WarmUpOnStartup=false",
        "--ReportsEngine:Browser:ExecutablePath=/missing/chrome",
    ];
    let server = Process::start(&missing).await;
    let (status, details) = server.get("/health/details").await;
    assert_eq!(status, 503);
    let description = details["checks"]["browser"]["description"]
        .as_str()
        .unwrap();
    assert!(description.contains("does not exist"), "{description}");
    server.terminate().await;
}

/// A load balancer goes on sending for a while. It gets answers, and learns to go elsewhere.
#[tokio::test]
async fn a_server_told_to_stop_drains_until_it_is_told_again() {
    let server = Process::start(&[
        "--ReportsEngine:Browser:WarmUpOnStartup=false",
        "--HostOptions:DrainDelay=00:10:00",
    ])
    .await;
    let get = async |path: &str| {
        let url = format!("{}{path}", server.url);
        server.client.get(url).send().await.unwrap()
    };
    let live = get("/health/live").await;
    assert!(live.headers().get("connection").is_none());
    server.signal().await;
    let draining = eventually(Duration::from_secs(10), async || {
        get("/health/ready").await.status() == 503
    });
    assert!(draining.await);
    let live = get("/health/live").await;
    assert_eq!(live.status(), 200);
    assert_eq!(live.headers()["connection"], "close");
    let (status, details) = server.get("/health/details").await;
    assert_eq!(status, 503);
    let shutdown = &details["checks"]["shutdown"]["description"];
    assert_eq!(shutdown, "The server is shutting down.");
    // It still converts, or would if this were a valid request.
    let blank = server.convert(r#"{"html":" "}"#).await;
    support::problem(blank, 400, "InvalidRequest").await;
    server.terminate().await;
}

/// Chrome's processes run as the same user. Without a test for root, which may read everything.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn other_processes_cannot_read_the_servers_memory_or_environment() {
    let server = Process::start(&["--ReportsEngine:Browser:WarmUpOnStartup=false"]).await;
    let id = server.child.id().unwrap();
    let read = |file: &str| std::fs::read(format!("/proc/{id}/{file}"));
    // What the pod's metrics are made of.
    assert!(read("stat").is_ok() && read("status").is_ok() && read("cmdline").is_ok());
    if std::fs::read("/proc/1/environ").is_ok() {
        eprintln!("Skipped: this user may read every process.");
    } else {
        assert!(read("environ").is_err() && read("maps").is_err());
    }
    server.terminate().await;
}

/// What an operator needs to know, and what a client does not hear.
#[tokio::test]
async fn the_log_says_why_a_request_or_a_setting_does_not_work() {
    let secret = "s".repeat(43);
    let hash = format!("{}=", "A".repeat(43));
    let keys = [
        "--ReportsServer:Authentication:Mode=ApiKey".to_owned(),
        "--ReportsServer:Authentication:ApiKeys:0:Id=old".into(),
        format!("--ReportsServer:Authentication:ApiKeys:0:Hash={hash}"),
        "--ReportsServer:Authentication:ApiKeys:0:CallerId=app".into(),
        "--ReportsServer:Authentication:ApiKeys:0:Permissions:0=reports.convert".into(),
        "--ReportsServer:Authentication:ApiKeys:0:ExpiresAt=2000-01-01T00:00:00Z".into(),
        "--ReportsEngine:Browser:WarmUpOnStartup=false".into(),
        "--ReportsEngine:Concurency:MaxQueueLength=7".into(),
    ];
    let server = Process::start(&keys.each_ref().map(String::as_str)).await;
    let convert = async |server: &Process, header: &str, value: &str| {
        let request = server.client.post(format!("{}/convert", server.url));
        let request = request.header("Content-Type", "application/json");
        let response = request.header(header, value).body("{}").send().await;
        support::problem(response.unwrap(), 401, "Unauthorized").await
    };
    let problem = convert(&server, "X-Reports-Api-Key", &format!("old.{secret}")).await;
    let trace = problem["traceId"].as_str().unwrap();
    assert!(!problem.to_string().contains("expired"));
    convert(&server, "X-Reports-Api-Key", &format!("new.{secret}")).await;
    let output = server.terminate().await;
    for part in [
        "Invalid API credential. The key 'old' expired at 2000-01-01T00:00:00Z.\n",
        "Invalid API credential. Its key is not configured.\n",
        "warn: Atli.Reports.Server[22]\n      The setting ReportsEngine:Concurency:MaxQueueLength has no effect",
        &format!(" ms. Trace {trace}.\n"),
    ] {
        assert!(output.contains(part), "{part:?} is not in\n{output}");
    }
    assert_eq!(output.matches("has no effect").count(), 1, "{output}");
    assert!(!output.contains(&secret));

    let server = Process::start(&[
        "--ReportsServer:Authentication:Mode=JwtBearer",
        "--ReportsServer:Authentication:Jwt:Authority=https://127.0.0.1:1",
        "--ReportsServer:Authentication:Jwt:Audience=reports",
        "--ReportsEngine:Browser:WarmUpOnStartup=false",
    ])
    .await;
    convert(&server, "Authorization", "Bearer x").await;
    // {"alg":"RS256"}
    convert(
        &server,
        "Authorization",
        "Bearer eyJhbGciOiJSUzI1NiJ9.e30.eA",
    )
    .await;
    let output = server.terminate().await;
    for part in [
        "Failure message: The token is malformed.\n",
        "Failure message: The identity provider's metadata is not available.\n",
        "onnection refused",
    ] {
        assert!(output.contains(part), "{part:?} is not in\n{output}");
    }
}

/// Skipped without an installed Chrome, as the engine's own tests are.
#[tokio::test]
async fn converts_with_the_real_engine_and_logs_as_dotnet_does() {
    let server = Process::start(&[
        "--ReportsEngine:Browser:StartupTimeout=00:01:00",
        "--ReportsEngine:Browser:NoSandbox=true",
    ])
    .await;
    let (_, details) = server.get("/health/details").await;
    let browser = details["checks"]["browser"]["description"].to_string();
    if browser.contains("No Chrome executable was found") {
        eprintln!("Skipped: no Chrome or Chromium is installed.");
        return;
    }
    assert_eq!(server.get("/health/ready").await.0, 200, "{browser}");
    let response = server
        .convert(r#"{"html":"<!DOCTYPE html><h1>Served</h1>"}"#)
        .await;
    assert_eq!(response.status(), 200);
    let pdf = response.bytes().await.unwrap();
    assert!(pdf.starts_with(b"%PDF-") && pdf.trim_ascii_end().ends_with(b"%%EOF"));
    // The engine's own validation, whose messages are part of the contract too.
    let blank = r#"{"html":"<p>x</p>","options":{"waitForSignal":" "}}"#;
    let body = support::problem(server.convert(blank).await, 400, "InvalidRequest").await;
    assert_eq!(body["detail"], "The signal name must not be blank.");

    let output = server.terminate().await;
    for part in [
        "info: Atli.Reports.Engine.Chromium.Browser.BrowserInstance[300]\n      Browser 1 started (process ",
        "info: Microsoft.Hosting.Lifetime[0]\n      Application started. Press Ctrl+C to shut down.\n",
        "      Hosting environment: Production\n",
        "info: Atli.Reports.Server[20]\n      Reports conversion caller anonymous completed with status 200 in ",
        " completed with status 400 in ",
        "      Application is shutting down...\n",
    ] {
        assert!(output.contains(part), "{part:?} is not in\n{output}");
    }
    assert!(!output.contains("Served"), "documents never reach the log");
}

/// Accepts OTLP/HTTP and keeps the bodies. Protobuf holds text as it is, so tests can search it.
async fn collector() -> (String, Arc<Mutex<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let received = Arc::new(Mutex::new(String::new()));
    let copy = Arc::clone(&received);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let copy = Arc::clone(&copy);
            tokio::spawn(async move {
                let mut request = Vec::new();
                loop {
                    let mut buffer = vec![0; 64 * 1024];
                    let Ok(count @ 1..) = stream.read(&mut buffer).await else {
                        return;
                    };
                    request.extend_from_slice(&buffer[..count]);
                    let text = String::from_utf8_lossy(&request).to_lowercase();
                    let Some((head, _)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let length: usize = head
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: "))
                        .map_or(0, |length| length.parse().unwrap());
                    let start = request
                        .windows(4)
                        .position(|end| end == b"\r\n\r\n")
                        .unwrap()
                        + 4;
                    if request.len() < start + length {
                        continue;
                    }
                    copy.lock()
                        .unwrap()
                        .push_str(&String::from_utf8_lossy(&request));
                    request.clear();
                    let answer = "HTTP/1.1 200 OK\r\nContent-Type: application/x-protobuf\r\nContent-Length: 0\r\n\r\n";
                    if stream.write_all(answer.as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (url, received)
}

#[tokio::test]
async fn requests_and_conversions_are_exported_but_probes_are_not() {
    let (url, received) = collector().await;
    let endpoint = format!("--OTEL_EXPORTER_OTLP_ENDPOINT={url}");
    let server = Process::start(&[
        &endpoint,
        "--OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf",
        "--OTEL_EXPORTER_OTLP_HEADERS=x-key=a%20b",
        "--OTEL_RESOURCE_ATTRIBUTES=deployment.environment.name=staging-7",
        "--ReportsEngine:Browser:WarmUpOnStartup=false",
    ])
    .await;
    assert_eq!(server.get("/health/live").await.0, 200);
    // Fails in the engine, before it needs a browser.
    let blank = r#"{"html":"<p>secret</p>","options":{"waitForSignal":" "}}"#;
    let trace = "0af7651916cd43dd8448eb211c80319c";
    let response = server
        .client
        .post(format!("{}/convert", server.url))
        .header("Content-Type", "application/json")
        .header("traceparent", format!("00-{trace}-b7ad6b7169203331-01"))
        .body(blank)
        .send()
        .await
        .unwrap();
    let body = support::problem(response, 400, "InvalidRequest").await;
    let id = body["traceId"].as_str().unwrap();
    assert!(
        id.starts_with(&format!("00-{trace}-")) && id.ends_with("-01"),
        "{id}"
    );
    // Shutdown sends what is left.
    server.terminate().await;

    let received = received.lock().unwrap();
    for part in [
        "POST /v1/traces ",
        "POST /v1/metrics ",
        "POST /v1/logs ",
        "x-key: a b",
        "atli-reports-server",
        "staging-7",
        "POST /convert",
        "atli.reports.convert",
        "InvalidRequest",
        "http.server.request.duration",
        "atli.reports.conversion.duration",
        "Reports conversion caller anonymous completed with status 400",
    ] {
        assert!(received.contains(part), "{part}");
    }
    assert!(!received.contains("/health/live"));
    assert!(!received.contains("secret"));
}

/// Traces, logs, and metrics wait for it at the same time, not one after the other.
#[tokio::test]
async fn a_silent_collector_holds_the_exit_up_only_once() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    // The kernel accepts, and nobody ever answers.
    let endpoint = format!(
        "--OTEL_EXPORTER_OTLP_ENDPOINT=http://{}",
        listener.local_addr().unwrap()
    );
    let stop = async |protocol: &str| {
        let protocol = format!("--OTEL_EXPORTER_OTLP_PROTOCOL={protocol}");
        let warm_up = "--ReportsEngine:Browser:WarmUpOnStartup=false";
        let server = Process::start(&[&endpoint, &protocol, warm_up]).await;
        let blank = server.convert(r#"{"html":" "}"#).await;
        support::problem(blank, 400, "InvalidRequest").await;
        let started = std::time::Instant::now();
        server.terminate().await;
        started.elapsed()
    };
    let (http, grpc) = tokio::join!(stop("http/protobuf"), stop("grpc"));
    for taken in [http, grpc] {
        assert!(taken < Duration::from_secs(9), "{http:?} {grpc:?}");
    }
}
