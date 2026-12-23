//! The .NET gateway tests that pin behaviour, against fake renderers and a fake provisioning service
//! on loopback, through the functions the HTTP server calls.

mod configuration;
mod deletion;
mod prefixes;
mod provisioning;
mod responses;
mod routing;

use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, Mutex},
    time::Duration,
};

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Response, StatusCode};
use reports_core::{
    BoxFuture, Caller, ConversionErrorKind, ConvertRequest, Converter, PdfOptions,
    config::Config,
    problem::{Problem as CoreProblem, TraceId},
};
use reports_hosting::{
    RendererRecord, RendererRecordStore, Secret, StoreError, address,
    http_client::HttpSettings,
    test_support::{Exchange, FakeServer, eventually},
};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;
use tracing::{Level, Subscriber, field::Field, subscriber::DefaultGuard};
use tracing_subscriber::{Layer, layer::Context, layer::SubscriberExt, registry::LookupSpan};

use crate::{
    Gateway, GatewayError, Overrides, TENANT_HEADER,
    shared::{Clock, SystemClock, lock},
};

const KEY: &str = "reports-000000000000.test-renderer-key";

/// Settings under `ReportsServer:Gateway`, or whole keys; later ones win.
fn config(settings: &[&str]) -> Config {
    let mut config = Config::default();
    for setting in settings {
        let (key, value) = setting.split_once('=').unwrap();
        if key.starts_with("ReportsServer:") {
            config.set(key, value);
        } else {
            config.set(&format!("ReportsServer:Gateway:{key}"), value);
        }
    }
    config
}

/// A renderer in the gateway's configuration store.
fn renderer(index: usize, tenant: &str, url: &str, key: &str) -> Vec<String> {
    vec![
        "Records:Store=Configuration".into(),
        format!("Records:Renderers:{index}:TenantId={tenant}"),
        format!("Records:Renderers:{index}:Url={url}"),
        format!("Records:Renderers:{index}:ApiKey={key}"),
    ]
}

fn caller(index: usize, id: &str, tenants: &[&str], prefixes: &[&str]) -> Vec<String> {
    let mut settings = vec![format!("Tenants:{index}:CallerId={id}")];
    for (position, tenant) in tenants.iter().enumerate() {
        settings.push(format!("Tenants:{index}:Tenants:{position}={tenant}"));
    }
    for (position, prefix) in prefixes.iter().enumerate() {
        settings.push(format!(
            "Tenants:{index}:TenantPrefixes:{position}={prefix}"
        ));
    }
    settings
}

fn strs(settings: &[String]) -> Vec<&str> {
    settings.iter().map(String::as_str).collect()
}

/// The anonymous caller in `acme`, served by one renderer.
fn one_tenant(url: &str) -> Vec<String> {
    [
        caller(0, "anonymous", &["acme"], &[]),
        renderer(0, "acme", url, KEY),
    ]
    .concat()
}

struct Harness {
    gateway: Arc<Gateway>,
    logs: Logs,
}

#[derive(Default)]
struct Setup {
    store: Option<Arc<FakeStore>>,
    clock: Option<Arc<ManualClock>>,
    connect_timeout: Option<Duration>,
}

impl Harness {
    fn start(settings: &[String]) -> Self {
        Self::with(settings, Setup::default())
    }

    /// A gateway with HTTP renderers allowed. Its logs are those of this test's thread.
    fn with(settings: &[String], setup: Setup) -> Self {
        let logs = Logs::collect();
        let mut all = vec!["AllowHttpRenderers=true"];
        all.extend(settings.iter().map(String::as_str));
        let mut renderer_http = HttpSettings::default();
        if let Some(timeout) = setup.connect_timeout {
            renderer_http.connect_timeout = timeout;
        }
        let gateway = Gateway::create(
            &config(&all),
            Overrides {
                store: setup
                    .store
                    .map(|store| store as Arc<dyn RendererRecordStore>),
                clock: match setup.clock {
                    Some(clock) => clock,
                    None => Arc::new(SystemClock::default()),
                },
                renderer_http,
            },
        );
        Self {
            gateway: gateway.unwrap(),
            logs,
        }
    }

    /// A gateway over `store`, with the anonymous caller in `acme`.
    fn over(store: &Arc<FakeStore>, settings: &[&str]) -> Self {
        Self::with(
            &store_settings(settings),
            Setup {
                store: Some(store.clone()),
                ..Setup::default()
            },
        )
    }

    async fn convert(&self) -> Answer {
        self.convert_as("anonymous", &[]).await
    }

    async fn convert_for(&self, tenant: &str) -> Answer {
        self.convert_as("anonymous", &[tenant]).await
    }

    async fn convert_as(&self, caller: &str, tenants: &[&str]) -> Answer {
        self.send(caller, tenants, "<p>x</p>").collect().await
    }

    /// Starts a conversion as the server does.
    fn send(&self, caller: &str, tenants: &[&str], html: &str) -> Conversion {
        let request = ConvertRequest {
            html: html.into(),
            options: PdfOptions::default(),
            caller: caller.into(),
        };
        let (caller, headers) = (identity(caller), headers(tenants));
        let (gateway, cancel) = (self.gateway.clone(), CancellationToken::new());
        let (sink, chunks) = mpsc::channel(4);
        let canceled = cancel.clone();
        let result = tokio::spawn(async move {
            let (converter, lease) = gateway
                .admit(&caller, &headers)
                .await
                .map_err(|problem| (None, respond(problem)))?;
            let result = converter.convert(request, sink, canceled).await;
            drop(lease);
            result.map_err(|error| (Some(error.kind), respond(CoreProblem::from(&error))))
        });
        Conversion {
            cancel,
            chunks,
            result,
        }
    }

    async fn delete_as(&self, caller: &str, tenant: &str) -> Answer {
        Answer::of_deletion(self.gateway.delete_tenant(&identity(caller), tenant).await)
    }
}

/// `store` settings only satisfy validation: the injected store replaces the one they name.
fn store_settings(settings: &[&str]) -> Vec<String> {
    let mut all = caller(0, "anonymous", &["acme"], &[]);
    all.push("Records:Store=File".into());
    all.push("Records:Path=/nonexistent/records-unused".into());
    all.extend(settings.iter().map(|&setting| setting.to_owned()));
    all
}

fn identity(caller: &str) -> Caller {
    Caller {
        id: caller.into(),
        partition: caller.into(),
        permissions: Arc::from([]),
    }
}

fn headers(tenants: &[&str]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in [
        ("x-reports-api-key", "caller-key"),
        ("authorization", "Bearer caller-token"),
        ("cookie", "session=caller-cookie"),
        (
            "traceparent",
            "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
        ),
        ("baggage", "secret=caller-baggage"),
        ("x-forwarded-for", "203.0.113.7"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    for tenant in tenants {
        let value = HeaderValue::from_bytes(tenant.as_bytes()).unwrap();
        headers.append(TENANT_HEADER, value);
    }
    headers
}

fn respond(problem: CoreProblem) -> Response<Bytes> {
    problem.into_response(&TraceId("00-trace-00".into()))
}

/// The response of a failed conversion, and its kind unless admission refused it.
type Failed = (Option<ConversionErrorKind>, Response<Bytes>);

struct Conversion {
    cancel: CancellationToken,
    chunks: mpsc::Receiver<Bytes>,
    result: tokio::task::JoinHandle<Result<u64, Failed>>,
}

impl Conversion {
    async fn collect(mut self) -> Answer {
        let mut pdf = Vec::new();
        while let Some(chunk) = self.chunks.recv().await {
            pdf.extend_from_slice(&chunk);
        }
        match self.result.await.unwrap() {
            Ok(length) => {
                assert_eq!(length, pdf.len() as u64);
                Answer::Pdf(String::from_utf8(pdf).unwrap())
            }
            Err((_, response)) if pdf.is_empty() => Answer::from_response(&response),
            Err((kind, _)) => Answer::Aborted(kind.unwrap()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Answer {
    Pdf(String),
    /// An error after the PDF started: the server aborts the connection.
    Aborted(ConversionErrorKind),
    Empty(u16),
    Problem(Problem),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Problem {
    status: u16,
    kind: String,
    title: String,
    detail: String,
    retry_after: Option<u32>,
}

impl Answer {
    fn of_deletion(result: Result<(), CoreProblem>) -> Self {
        match result {
            Ok(()) => Self::Empty(StatusCode::NO_CONTENT.as_u16()),
            Err(problem) => Self::from_response(&respond(problem)),
        }
    }

    fn from_response(response: &Response<Bytes>) -> Self {
        let status = response.status().as_u16();
        if response.body().is_empty() {
            return Self::Empty(status);
        }
        assert_eq!(
            response.headers()["content-type"],
            "application/problem+json"
        );
        let body: serde_json::Value = serde_json::from_slice(response.body()).unwrap();
        let text = |name: &str| body[name].as_str().unwrap_or_default().to_owned();
        assert_eq!(text("traceId"), "00-trace-00");
        Self::Problem(Problem {
            status,
            kind: text("kind"),
            title: text("title"),
            detail: text("detail"),
            retry_after: response
                .headers()
                .get("retry-after")
                .map(|value| value.to_str().unwrap().parse().unwrap()),
        })
    }

    fn pdf(self) -> String {
        match self {
            Self::Pdf(pdf) => pdf,
            other => panic!("not a PDF: {other:?}"),
        }
    }

    fn problem(self) -> Problem {
        match self {
            Self::Problem(problem) => problem,
            other => panic!("not a problem: {other:?}"),
        }
    }

    /// The problem, checked for its status, kind, and `Retry-After`.
    #[track_caller]
    fn expect(self, status: u16, kind: &str, retry_after: Option<u32>) -> Problem {
        let problem = self.problem();
        assert_eq!(
            (problem.status, &*problem.kind, problem.retry_after),
            (status, kind, retry_after),
            "{problem:?}"
        );
        problem
    }

    #[track_caller]
    fn unavailable(self) -> Problem {
        self.expect(503, "BrowserUnavailable", Some(5))
    }
}

fn record(tenant: &str, url: &str) -> RendererRecord {
    RendererRecord {
        tenant_id: tenant.into(),
        url: address::parse_http(url).unwrap(),
        api_key: Secret::new(KEY),
        sandbox_id: None,
        disk_image_id: None,
        created_at: None,
        max_concurrent_requests: None,
    }
}

/// A record store whose records and failures a test controls.
#[derive(Default)]
struct FakeStore {
    records: Mutex<HashMap<String, RendererRecord>>,
    failure: Mutex<Option<StoreError>>,
    lookups: Mutex<Vec<String>>,
    held: Mutex<Option<(String, Arc<Held>)>>,
}

/// A lookup held once it has read its record: it finishes after changes made meanwhile.
#[derive(Default)]
struct Held {
    read: Notify,
    release: Notify,
}

impl FakeStore {
    fn put(&self, record: RendererRecord) {
        lock(&self.records).insert(record.tenant_id.clone(), record);
    }

    fn with(records: impl IntoIterator<Item = RendererRecord>) -> Arc<Self> {
        let store = Arc::new(Self::default());
        for record in records {
            store.put(record);
        }
        store
    }

    fn fail(&self, failure: Option<StoreError>) {
        *lock(&self.failure) = failure;
    }

    fn lookups(&self) -> Vec<String> {
        lock(&self.lookups).clone()
    }

    /// Holds the next lookup of `tenant`; later ones answer at once.
    fn hold(&self, tenant: &str) -> Arc<Held> {
        let held = Arc::new(Held::default());
        *lock(&self.held) = Some((tenant.to_owned(), held.clone()));
        held
    }
}

impl RendererRecordStore for FakeStore {
    fn get<'a>(
        &'a self,
        tenant_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<RendererRecord>, StoreError>> {
        lock(&self.lookups).push(tenant_id.to_owned());
        // No request's trace context reaches a store.
        assert!(tracing::Span::current().is_none());
        let answer = match lock(&self.failure).clone() {
            Some(failure) => Err(failure),
            None => Ok(lock(&self.records).get(tenant_id).cloned()),
        };
        let held = lock(&self.held)
            .take_if(|(tenant, _)| tenant == tenant_id)
            .map(|(_, held)| held);
        Box::pin(async move {
            if let Some(held) = held {
                held.read.notify_one();
                held.release.notified().await;
            }
            answer
        })
    }
}

/// A clock that moves only when told to; timers still run on real time.
#[derive(Default)]
struct ManualClock(Mutex<Duration>);

impl ManualClock {
    fn advance(&self, seconds: u64) {
        *lock(&self.0) += Duration::from_secs(seconds);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Duration {
        *lock(&self.0)
    }
}

/// One log event.
#[derive(Debug, Clone)]
struct Entry {
    level: Level,
    target: String,
    fields: HashMap<&'static str, String>,
}

impl Entry {
    fn get(&self, name: &str) -> Option<&str> {
        self.fields.get(name).map(String::as_str)
    }

    fn message(&self) -> &str {
        self.get("message").unwrap()
    }
}

#[derive(Debug, Default)]
struct Recorded {
    events: Vec<Entry>,
    /// Values recorded on spans.
    span_fields: HashMap<&'static str, String>,
}

/// Everything logged on this thread, on which a `#[tokio::test]` runs all of its tasks.
struct Logs {
    recorded: Arc<Mutex<Recorded>>,
    _guard: DefaultGuard,
}

struct Collector(Arc<Mutex<Recorded>>);

struct Fields<'a>(&'a mut HashMap<&'static str, String>);

impl tracing::field::Visit for Fields<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name(), value.to_owned());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.0.insert(field.name(), format!("{value:?}"));
    }
}

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for Collector {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        let mut fields = HashMap::new();
        event.record(&mut Fields(&mut fields));
        lock(&self.0).events.push(Entry {
            level: *event.metadata().level(),
            target: event.metadata().target().to_owned(),
            fields,
        });
    }

    fn on_record(
        &self,
        _: &tracing::span::Id,
        values: &tracing::span::Record<'_>,
        _: Context<'_, S>,
    ) {
        values.record(&mut Fields(&mut lock(&self.0).span_fields));
    }
}

impl Logs {
    fn collect() -> Self {
        let recorded = Arc::<Mutex<Recorded>>::default();
        let subscriber = tracing_subscriber::registry().with(Collector(recorded.clone()));
        Self {
            recorded,
            _guard: tracing::subscriber::set_default(subscriber),
        }
    }

    /// Every event, those of libraries included.
    fn all(&self) -> Vec<Entry> {
        lock(&self.recorded).events.clone()
    }

    fn with_id(&self, id: u32) -> Vec<Entry> {
        let id = id.to_string();
        let mut events = self.all();
        events.retain(|entry| entry.get("event_id") == Some(&*id));
        events
    }

    #[track_caller]
    fn single(&self, id: u32) -> Entry {
        let events = self.with_id(id);
        assert_eq!(events.len(), 1, "event {id}: {events:?}");
        events[0].clone()
    }

    /// Whether any field of any event holds `text`.
    fn mention(&self, text: &str) -> bool {
        self.all()
            .iter()
            .any(|entry| entry.fields.values().any(|value| value.contains(text)))
    }
}

/// A renderer that answers with a PDF naming the credential it was sent, which tells which tenant's
/// record the gateway used.
async fn echo_renderer() -> FakeServer {
    FakeServer::start(|mut exchange: Exchange| async move {
        let key = exchange.request.header("x-reports-api-key").unwrap();
        let pdf = format!("%PDF-1.7 {key}");
        exchange.pdf(&pdf).await;
    })
    .await
}

async fn pdf_renderer(pdf: &'static str) -> FakeServer {
    FakeServer::start(move |mut exchange| async move { exchange.pdf(pdf).await }).await
}

fn invalid(settings: &[&str]) -> String {
    match crate::options::GatewayOptions::from_config(&config(settings)) {
        Ok(_) => panic!("accepted: {settings:?}"),
        Err(error @ (GatewayError::Invalid(_) | GatewayError::Config(_))) => error.to_string(),
    }
}
