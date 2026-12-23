//! A server on a free loopback port, with a scripted converter in place of the browser.
#![allow(dead_code, reason = "each test binary uses a part")]

use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use aws_lc_rs::digest;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use reports_core::{
    BoxFuture, ConversionError, ConversionErrorKind, ConvertRequest, Converter, PdfOptions, PdfSink,
};
use reports_server::{MetadataSource, Overrides, Running, Server, StartupError};
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpStream,
};
use tokio_util::sync::CancellationToken;

pub(crate) const CREDENTIAL: &str = "primary.abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG";
pub(crate) const SAFE: &str = r#"{"html":"safe"}"#;

type Outcome = Result<(), ConversionError>;
type Script =
    dyn Fn(usize, PdfSink, CancellationToken) -> BoxFuture<'static, Outcome> + Send + Sync;

/// Runs a script instead of a browser. The script gets the number of the call, from 1.
pub(crate) struct FakeConverter {
    script: Box<Script>,
    calls: AtomicUsize,
    options: Mutex<Option<PdfOptions>>,
    caller: Mutex<Option<Arc<str>>>,
}

impl FakeConverter {
    pub(crate) fn new<F>(
        script: impl Fn(usize, PdfSink, CancellationToken) -> F + Send + Sync + 'static,
    ) -> Arc<Self>
    where
        F: Future<Output = Outcome> + Send + 'static,
    {
        Arc::new(Self {
            script: Box::new(move |call, sink, cancel| Box::pin(script(call, sink, cancel))),
            calls: AtomicUsize::new(0),
            options: Mutex::default(),
            caller: Mutex::default(),
        })
    }

    pub(crate) fn succeeds() -> Arc<Self> {
        Self::new(async |_, _, _| Ok(()))
    }

    pub(crate) fn fails(kind: ConversionErrorKind, message: &'static str) -> Arc<Self> {
        Self::new(move |_, _, _| async move { Err(ConversionError::new(kind, message)) })
    }

    pub(crate) fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    pub(crate) fn options(&self) -> PdfOptions {
        self.options
            .lock()
            .unwrap()
            .clone()
            .expect("a conversion ran")
    }

    /// Whose turn the last conversion was.
    pub(crate) fn caller(&self) -> Arc<str> {
        let caller = self.caller.lock().unwrap();
        Arc::clone(caller.as_ref().expect("a conversion ran"))
    }
}

impl Converter for FakeConverter {
    fn convert(
        &self,
        request: ConvertRequest,
        sink: PdfSink,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<u64, ConversionError>> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        *self.options.lock().unwrap() = Some(request.options);
        *self.caller.lock().unwrap() = Some(request.caller);
        let run = (self.script)(call, sink, cancel);
        Box::pin(async move { run.await.map(|()| 0) })
    }
}

pub(crate) fn canceled() -> ConversionError {
    ConversionError::new(ConversionErrorKind::Canceled, "The client left.")
}

pub(crate) async fn send(sink: &PdfSink, bytes: impl Into<Bytes>) -> Outcome {
    sink.send(bytes.into()).await.map_err(|_| canceled())
}

pub(crate) struct TestServer {
    pub(crate) address: SocketAddr,
    pub(crate) client: reqwest::Client,
    running: Option<Running>,
}

pub(crate) fn build(
    converter: Option<Arc<FakeConverter>>,
    metadata: Option<Arc<dyn MetadataSource>>,
    arguments: &[String],
) -> Result<Server, StartupError> {
    let mut all = vec![
        "--urls=http://127.0.0.1:0".to_owned(),
        "--ReportsEngine:Browser:WarmUpOnStartup=false".to_owned(),
        "--ReportsEngine:Browser:NoSandbox=true".to_owned(),
    ];
    all.extend_from_slice(arguments);
    let config = reports_server::load([], all)?;
    let overrides = Overrides {
        converter: converter.map(|converter| converter as _),
        metadata,
    };
    Server::build(&config, false, overrides)
}

impl TestServer {
    pub(crate) async fn start(converter: Arc<FakeConverter>, arguments: &[String]) -> Self {
        Self::start_with(Some(converter), None, arguments).await
    }

    /// Without authentication.
    pub(crate) async fn open(converter: Arc<FakeConverter>, arguments: &[&str]) -> Self {
        let mut all = vec!["--ReportsServer:Authentication:Mode=None".to_owned()];
        all.extend(arguments.iter().map(|&argument| argument.to_owned()));
        Self::start(converter, &all).await
    }

    pub(crate) async fn start_with(
        converter: Option<Arc<FakeConverter>>,
        metadata: Option<Arc<dyn MetadataSource>>,
        arguments: &[String],
    ) -> Self {
        let server = build(converter, metadata, arguments).unwrap();
        let running = server.start().await.unwrap();
        Self {
            address: running.addresses()[0],
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            running: Some(running),
        }
    }

    pub(crate) fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }

    /// A conversion request with an API key, or without one when it is empty.
    pub(crate) fn convert(
        &self,
        body: impl Into<String>,
        credential: &str,
    ) -> reqwest::RequestBuilder {
        let request = self
            .client
            .post(self.url("/convert"))
            .header("Content-Type", "application/json")
            .body(body.into());
        if credential.is_empty() {
            request
        } else {
            request.header("X-Reports-Api-Key", credential)
        }
    }

    pub(crate) async fn post(&self, body: impl Into<String>) -> reqwest::Response {
        self.convert(body, "").send().await.unwrap()
    }

    /// Sends bytes as they are and reads until the connection ends or resets.
    pub(crate) async fn raw(&self, request: &[u8]) -> RawResponse {
        let mut stream = TcpStream::connect(self.address).await.unwrap();
        stream.write_all(request).await.unwrap();
        let mut bytes = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(20), async {
            let mut buffer = vec![0; 64 * 1024];
            loop {
                match stream.read(&mut buffer).await {
                    Ok(0) => return false,
                    Ok(count) => bytes.extend_from_slice(&buffer[..count]),
                    Err(_) => return true,
                }
            }
        });
        let reset = read.await.expect("the connection ends");
        RawResponse {
            text: String::from_utf8_lossy(&bytes).into_owned(),
            reset,
        }
    }

    pub(crate) async fn stop(mut self) {
        if let Some(running) = self.running.take() {
            running.shutdown().await;
        }
    }

    pub(crate) fn into_running(mut self) -> Running {
        self.running.take().expect("the server runs")
    }
}

pub(crate) struct RawResponse {
    pub(crate) text: String,
    /// The connection was reset rather than closed.
    pub(crate) reset: bool,
}

/// Asserts a problem response and returns its body.
pub(crate) async fn problem(response: reqwest::Response, status: u16, kind: &str) -> Value {
    assert_eq!(response.status().as_u16(), status);
    assert_eq!(
        response.headers()["content-type"],
        "application/problem+json"
    );
    let body: Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
    assert_eq!(body["status"], status);
    assert_eq!(body["kind"], kind);
    assert_eq!(body["traceId"].as_str().map(str::len), Some(55), "{body}");
    body
}

pub(crate) fn api_key_settings(permission: &str) -> Vec<String> {
    let mut settings = vec!["--ReportsServer:Authentication:Mode=ApiKey".to_owned()];
    settings.extend(key_settings(
        0, "primary", CREDENTIAL, permission, "billing",
    ));
    settings
}

pub(crate) fn key_settings(
    index: usize,
    id: &str,
    credential: &str,
    permission: &str,
    caller: &str,
) -> Vec<String> {
    let hash = STANDARD.encode(digest::digest(&digest::SHA256, credential.as_bytes()));
    [
        format!("Id={id}"),
        format!("Hash={hash}"),
        format!("CallerId={caller}"),
        format!("Permissions:0={permission}"),
    ]
    .map(|setting| format!("--ReportsServer:Authentication:ApiKeys:{index}:{setting}"))
    .into()
}

/// Polls until `check` holds.
pub(crate) async fn eventually<F: Future<Output = bool>>(
    limit: Duration,
    mut check: impl FnMut() -> F,
) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    while tokio::time::Instant::now() < deadline {
        if check().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}
