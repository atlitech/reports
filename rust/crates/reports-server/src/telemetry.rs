//! OTLP export of traces, metrics, and logs, which `OTEL_EXPORTER_OTLP_ENDPOINT` switches on.
//!
//! The standard variables may come from any configuration source. Those of the SDK itself, such as
//! `OTEL_BSP_SCHEDULE_DELAY`, are read by the SDK, from the environment only.

use std::{
    collections::{BTreeMap, HashMap},
    pin::Pin,
    sync::{Arc, LazyLock},
    task::{Context, Poll},
    time::{Duration, Instant},
};

use axum::{body::Body, extract::Request, response::Response};
use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Version, header};
use http_body::Frame;
use opentelemetry::{
    KeyValue, Value,
    metrics::{Counter, Histogram, UpDownCounter},
    propagation::{Extractor, TextMapPropagator as _},
    trace::{TraceContextExt as _, TracerProvider as _},
};
use opentelemetry_otlp::{
    Protocol, WithExportConfig, WithHttpConfig, WithTonicConfig, tonic_types::metadata::MetadataMap,
};
use opentelemetry_sdk::{
    Resource,
    logs::SdkLoggerProvider,
    metrics::{PeriodicReader, SdkMeterProvider},
    propagation::TraceContextPropagator,
    trace::{SdkTracer, SdkTracerProvider},
};
use reports_core::{config::Config, problem::TraceId};
use tokio::{task::spawn_blocking, time::timeout};
use tracing::{Instrument as _, Span, field::Empty};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

use crate::{
    prometheus::{self, TextExporter},
    security::Refusal,
    settings::StartupError,
};

const SERVICE_NAME: &str = "atli-reports-server";
/// How long the exporters may take together to send what is left when the server exits.
pub(crate) const EXPORT_TIMEOUT: Duration = Duration::from_secs(5);
/// The target of request spans.
pub(crate) const REQUESTS: &str = "Microsoft.AspNetCore";

/// When the process started, as good as its first statement can tell.
pub(crate) static STARTED: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Records how long the server took from its start until it listened, which is when it is ready.
pub(crate) fn started_listening() {
    opentelemetry::global::meter("Atli.Reports.Server")
        .f64_gauge("atli.reports.start.duration")
        .with_unit("s")
        .with_description("Time from the start of the process until it listened.")
        .build()
        .record(STARTED.elapsed().as_secs_f64(), &[]);
}

/// The exporters' pipelines.
pub(crate) struct Exporters {
    /// What the metrics endpoint answers with, when metrics are scraped and not pushed.
    scraped: Option<TextExporter>,
    pub(crate) tracer: SdkTracerProvider,
    pub(crate) meter: SdkMeterProvider,
    pub(crate) logger: SdkLoggerProvider,
}

impl Exporters {
    /// `None` unless an endpoint is configured. Call it within the runtime.
    pub(crate) fn from_config(config: &Config) -> Result<Option<Self>, StartupError> {
        let endpoint = config
            .get("OTEL_EXPORTER_OTLP_ENDPOINT")
            .unwrap_or_default();
        let scraped = match config.get("OTEL_METRICS_EXPORTER").map(str::trim) {
            None | Some("" | "otlp") => None,
            Some("prometheus") => Some(TextExporter::default()),
            Some(other) => {
                return Err(StartupError::invalid(format!(
                    "OTEL_METRICS_EXPORTER must be otlp or prometheus, not '{other}'."
                )));
            }
        };
        if endpoint.trim().is_empty() {
            // Without an OTLP endpoint, spans and logs have nowhere to go.
            return Ok(scraped.map(|text| Self {
                tracer: SdkTracerProvider::builder().build(),
                meter: SdkMeterProvider::builder()
                    .with_reader(text.reader())
                    .with_resource(resource(config))
                    .build(),
                logger: SdkLoggerProvider::builder().build(),
                scraped: Some(text),
            }));
        }
        let failed = |error: &dyn std::fmt::Display| {
            StartupError::invalid(format!("The OTLP exporter could not be created: {error}"))
        };
        let resource = resource(config);

        let traces = Target::from_config(config, "TRACES")?;
        let spans = opentelemetry_otlp::SpanExporter::builder();
        let spans = match traces.protocol {
            Protocol::Grpc => traces.tonic(spans.with_tonic()).build(),
            _ => traces.http(spans.with_http()).build(),
        }
        .map_err(|error| failed(&error))?;

        let metrics = Target::from_config(config, "METRICS")?;
        let points = opentelemetry_otlp::MetricExporter::builder();
        let points = match metrics.protocol {
            Protocol::Grpc => metrics.tonic(points.with_tonic()).build(),
            _ => metrics.http(points.with_http()).build(),
        }
        .map_err(|error| failed(&error))?;
        let mut reader = PeriodicReader::builder(points);
        if let Some(interval) = milliseconds(config, "OTEL_METRIC_EXPORT_INTERVAL")? {
            reader = reader.with_interval(interval);
        }

        let logs = Target::from_config(config, "LOGS")?;
        let records = opentelemetry_otlp::LogExporter::builder();
        let records = match logs.protocol {
            Protocol::Grpc => logs.tonic(records.with_tonic()).build(),
            _ => logs.http(records.with_http()).build(),
        }
        .map_err(|error| failed(&error))?;

        Ok(Some(Self {
            tracer: SdkTracerProvider::builder()
                .with_batch_exporter(spans)
                .with_resource(resource.clone())
                .build(),
            meter: match &scraped {
                Some(text) => SdkMeterProvider::builder().with_reader(text.reader()),
                None => SdkMeterProvider::builder().with_reader(reader.build()),
            }
            .with_resource(resource.clone())
            .build(),
            scraped,
            logger: SdkLoggerProvider::builder()
                .with_batch_exporter(records)
                .with_resource(resource)
                .build(),
        }))
    }

    /// Whether spans and logs go anywhere.
    pub(crate) fn traces(config: &Config) -> bool {
        config
            .get("OTEL_EXPORTER_OTLP_ENDPOINT")
            .is_some_and(|endpoint| !endpoint.trim().is_empty())
    }

    /// Opens the metrics endpoint, when metrics are scraped. Its port is not the server's, so that a Service
    /// or an ingress for documents does not publish it.
    pub(crate) async fn serve_metrics(&self, config: &Config) -> Result<(), StartupError> {
        let Some(text) = &self.scraped else {
            return Ok(());
        };
        let host = config
            .get("OTEL_EXPORTER_PROMETHEUS_HOST")
            .filter(|host| !host.is_empty())
            .unwrap_or("localhost");
        let port: u16 = config
            .parse("OTEL_EXPORTER_PROMETHEUS_PORT")?
            .unwrap_or(9464);
        let listener = tokio::net::TcpListener::bind((host, port))
            .await
            .map_err(|error| {
                StartupError::Io(
                    format!("Failed to bind the metrics endpoint to {host}:{port}: {error}"),
                    error,
                )
            })?;
        tokio::spawn(prometheus::serve(
            listener,
            self.meter.clone(),
            text.clone(),
        ));
        Ok(())
    }

    pub(crate) fn tracer(&self) -> SdkTracer {
        self.tracer.tracer(reports_engine::TELEMETRY_NAME)
    }

    /// Sends what is left, all three signals side by side, for at most [`EXPORT_TIMEOUT`].
    pub(crate) async fn shutdown(self) {
        let Self {
            tracer,
            meter,
            logger,
            ..
        } = self;
        // Each blocks, and waits for threads that need this runtime.
        let traces = spawn_blocking(move || tracer.shutdown_with_timeout(EXPORT_TIMEOUT));
        let logs = spawn_blocking(move || logger.shutdown_with_timeout(EXPORT_TIMEOUT));
        // The SDK ignores this one's timeout and has its own, so the limit below is what counts.
        let metrics = spawn_blocking(move || meter.shutdown_with_timeout(EXPORT_TIMEOUT));
        // A collector that is gone must not hold up the exit, and there is no one to tell.
        let _ = timeout(EXPORT_TIMEOUT, async {
            tokio::join!(traces, logs, metrics)
        })
        .await;
    }
}

/// Where one signal goes: its own settings, else the shared ones.
struct Target {
    endpoint: String,
    protocol: Protocol,
    headers: HashMap<String, String>,
    timeout: Option<Duration>,
}

impl Target {
    fn from_config(config: &Config, signal: &str) -> Result<Self, StartupError> {
        let own = |name: &str| {
            config
                .get(&format!("OTEL_EXPORTER_OTLP_{signal}_{name}"))
                .filter(|value| !value.trim().is_empty())
        };
        let shared = |name: &str| {
            config
                .get(&format!("OTEL_EXPORTER_OTLP_{name}"))
                .filter(|value| !value.trim().is_empty())
        };
        let protocol = match own("PROTOCOL")
            .or_else(|| shared("PROTOCOL"))
            .map(str::trim)
        {
            None | Some("grpc") => Protocol::Grpc,
            Some("http/protobuf") => Protocol::HttpBinary,
            Some(other) => {
                return Err(StartupError::invalid(format!(
                    "OTEL_EXPORTER_OTLP_PROTOCOL must be grpc or http/protobuf, not '{other}'."
                )));
            }
        };
        let endpoint = match (own("ENDPOINT"), protocol) {
            (Some(endpoint), _) => endpoint.trim().to_owned(),
            (None, Protocol::Grpc) => shared("ENDPOINT").unwrap_or_default().trim().to_owned(),
            (None, _) => format!(
                "{}/v1/{}",
                shared("ENDPOINT")
                    .unwrap_or_default()
                    .trim()
                    .trim_end_matches('/'),
                signal.to_ascii_lowercase()
            ),
        };
        let headers = pairs(
            own("HEADERS")
                .or_else(|| shared("HEADERS"))
                .unwrap_or_default(),
        );
        let timeout = match milliseconds(config, &format!("OTEL_EXPORTER_OTLP_{signal}_TIMEOUT"))? {
            Some(own) => Some(own),
            None => milliseconds(config, "OTEL_EXPORTER_OTLP_TIMEOUT")?,
        };
        Ok(Self {
            endpoint,
            protocol,
            headers: headers.collect(),
            timeout,
        })
    }

    fn tonic<B: WithExportConfig + WithTonicConfig>(&self, mut builder: B) -> B {
        let headers: HeaderMap = self
            .headers
            .iter()
            .filter_map(|(name, value)| {
                Some((
                    name.parse::<HeaderName>().ok()?,
                    HeaderValue::from_str(value).ok()?,
                ))
            })
            .collect();
        builder = builder
            .with_endpoint(&self.endpoint)
            .with_metadata(MetadataMap::from_headers(headers));
        match self.timeout {
            Some(timeout) => builder.with_timeout(timeout),
            None => builder,
        }
    }

    fn http<B: WithExportConfig + WithHttpConfig>(&self, mut builder: B) -> B {
        builder = builder
            .with_endpoint(&self.endpoint)
            .with_protocol(Protocol::HttpBinary)
            .with_headers(self.headers.clone());
        match self.timeout {
            Some(timeout) => builder.with_timeout(timeout),
            None => builder,
        }
    }
}

/// One of the standard variables that hold a time, all in milliseconds.
fn milliseconds(config: &Config, key: &str) -> Result<Option<Duration>, StartupError> {
    if config.get(key).is_none_or(|value| value.trim().is_empty()) {
        return Ok(None);
    }
    let rule = format!("{key} must be at least 1, in milliseconds.");
    let time = config.number(key, 0, |time| time > 0, &rule)?;
    Ok(Some(Duration::from_millis(time)))
}

/// The `key=value,key=value` lists of the OpenTelemetry variables, with escaped values.
fn pairs(text: &str) -> impl Iterator<Item = (String, String)> {
    text.split(',').filter_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        let value = percent_encoding::percent_decode_str(value.trim())
            .decode_utf8_lossy()
            .into_owned();
        Some((key.trim().to_owned(), value))
    })
}

/// What the server calls itself, unless `OTEL_RESOURCE_ATTRIBUTES` or `OTEL_SERVICE_NAME` differ.
fn resource(config: &Config) -> Resource {
    let mut random = [0_u8; 16];
    // Only tells replicas apart; without entropy they look alike.
    let _ = getrandom::fill(&mut random);
    let instance = format!("{:032x}", u128::from_be_bytes(random));
    let mut attributes = BTreeMap::from([
        ("service.name".to_owned(), SERVICE_NAME.to_owned()),
        (
            "service.version".to_owned(),
            env!("CARGO_PKG_VERSION").to_owned(),
        ),
        ("service.instance.id".to_owned(), instance),
        ("telemetry.sdk.language".to_owned(), "rust".to_owned()),
        ("telemetry.sdk.name".to_owned(), "opentelemetry".to_owned()),
    ]);
    attributes.extend(pairs(
        config.get("OTEL_RESOURCE_ATTRIBUTES").unwrap_or_default(),
    ));
    if let Some(name) = config
        .get("OTEL_SERVICE_NAME")
        .filter(|name| !name.is_empty())
    {
        attributes.insert("service.name".to_owned(), name.to_owned());
    }
    Resource::builder_empty()
        .with_attributes(
            attributes
                .into_iter()
                .map(|(key, value)| KeyValue::new(key, value)),
        )
        .build()
}

/// Spans and metrics of incoming requests, named after ASP.NET Core's. Health probes have neither:
/// they come every few seconds and would drown the conversions.
pub(crate) struct RequestTelemetry {
    duration: Histogram<f64>,
    active: UpDownCounter<i64>,
    rejections: Counter<u64>,
    propagator: TraceContextPropagator,
}

impl RequestTelemetry {
    /// Measures on the global meter provider.
    pub(crate) fn new() -> Self {
        let meter = opentelemetry::global::meter("Microsoft.AspNetCore.Hosting");
        Self {
            duration: meter
                .f64_histogram("http.server.request.duration")
                .with_unit("s")
                .with_description("Duration of HTTP server requests.")
                .with_boundaries(vec![
                    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0,
                ])
                .build(),
            active: meter
                .i64_up_down_counter("http.server.active_requests")
                .with_unit("{request}")
                .with_description("Number of active HTTP server requests.")
                .build(),
            rejections: opentelemetry::global::meter("Atli.Reports.Server")
                .u64_counter("atli.reports.server.rejections")
                .with_unit("{request}")
                .with_description("Requests refused for the caller's limit or the server's.")
                .build(),
            propagator: TraceContextPropagator::new(),
        }
    }

    pub(crate) fn rejected(&self, refusal: Refusal) {
        let reason = match refusal {
            Refusal::CallerBusy => "caller_limit",
            Refusal::ServerBusy => "server_limit",
        };
        self.rejections.add(1, &[KeyValue::new("reason", reason)]);
    }

    pub(crate) async fn observe<F, E>(
        self: &Arc<Self>,
        mut request: Request,
        next: impl FnOnce(Request) -> F,
    ) -> Result<Response, E>
    where
        F: Future<Output = Result<Response, E>>,
    {
        let path = request.uri().path();
        if path == "/health" || path.starts_with("/health/") {
            return next(request).await;
        }
        let mut observation = self.begin(&mut request);
        let span = observation.span.clone();
        let response = next(request).instrument(span).await?;
        observation.status = Some(response.status().as_u16());
        Ok(response.map(|body| {
            Body::new(ObservedBody {
                body,
                _observation: observation,
            })
        }))
    }

    /// Starts the request's span, below the caller's if it sent one, and makes it the request's
    /// trace ID.
    fn begin(self: &Arc<Self>, request: &mut Request) -> Observation {
        let path = request.uri().path();
        let method = known_method(request.method());
        let route = route_of(path);
        let version = match request.version() {
            Version::HTTP_10 => "1.0",
            _ => "1.1",
        };
        let text = |name| {
            request
                .headers()
                .get(name)
                .and_then(|value: &HeaderValue| value.to_str().ok())
        };
        let host = text(header::HOST).unwrap_or_default();
        let (address, port) = host.rsplit_once(':').unwrap_or((host, "80"));
        let span = tracing::info_span!(
            target: REQUESTS,
            "request",
            otel.name = route.map_or_else(|| method.to_owned(), |route| format!("{method} {route}")),
            otel.kind = "server",
            otel.status_code = Empty,
            http.request.method = method,
            http.route = route,
            http.response.status_code = Empty,
            network.protocol.version = version,
            server.address = address,
            server.port = port.parse::<i64>().ok(),
            url.path = path,
            url.scheme = "http",
            user_agent.original = text(header::USER_AGENT),
            "error.type" = Empty,
            "atli.reports.tenant" = Empty,
        );
        let parent = self.propagator.extract(&Headers(request.headers()));
        let continued = parent.span().span_context().is_valid();
        // Fails only for a span that is not recorded, which needs no parent.
        let _ = span.set_parent(parent);
        let context = span.context();
        let context = context.span().span_context().clone();
        if context.is_valid() {
            // 02 marks a trace ID made here, which is random.
            let flags = context.trace_flags().to_u8() | if continued { 0 } else { 2 };
            request.extensions_mut().insert(TraceId(format!(
                "00-{}-{}-{flags:02x}",
                context.trace_id(),
                context.span_id()
            )));
        }

        let common = [
            KeyValue::new("http.request.method", method),
            KeyValue::new("url.scheme", "http"),
        ];
        self.active.add(1, &common);
        Observation {
            telemetry: Arc::clone(self),
            span,
            started: Instant::now(),
            common,
            route,
            version,
            status: None,
        }
    }
}

/// A request until its response has been sent.
struct Observation {
    telemetry: Arc<RequestTelemetry>,
    span: Span,
    started: Instant,
    common: [KeyValue; 2],
    route: Option<&'static str>,
    version: &'static str,
    status: Option<u16>,
}

impl Drop for Observation {
    fn drop(&mut self) {
        let status = i64::from(self.status.unwrap_or(499));
        self.span.record("http.response.status_code", status);
        self.telemetry.active.add(-1, &self.common);
        let mut attributes = self.common.to_vec();
        attributes.push(KeyValue::new("http.response.status_code", status));
        attributes.push(KeyValue::new("network.protocol.version", self.version));
        if let Some(route) = self.route {
            attributes.push(KeyValue::new("http.route", route));
        }
        if status >= 500 {
            self.span.record("otel.status_code", "ERROR");
            self.span.record("error.type", status.to_string());
            attributes.push(KeyValue::new("error.type", Value::from(status.to_string())));
        }
        self.telemetry
            .duration
            .record(self.started.elapsed().as_secs_f64(), &attributes);
    }
}

struct ObservedBody {
    body: Body,
    _observation: Observation,
}

impl http_body::Body for ObservedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        Pin::new(&mut self.body).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.body.size_hint()
    }
}

fn known_method(method: &http::Method) -> &'static str {
    match method.as_str() {
        "GET" => "GET",
        "POST" => "POST",
        "PUT" => "PUT",
        "DELETE" => "DELETE",
        "HEAD" => "HEAD",
        "OPTIONS" => "OPTIONS",
        "PATCH" => "PATCH",
        "TRACE" => "TRACE",
        "CONNECT" => "CONNECT",
        // Attribute values must come from a small set.
        _ => "_OTHER",
    }
}

fn route_of(path: &str) -> Option<&'static str> {
    if path == "/convert" {
        Some("/convert")
    } else if path.starts_with("/openapi/") {
        Some("/openapi/{documentName}.json")
    } else if path.starts_with("/tenants/") {
        Some("/tenants/{tenantId}")
    } else {
        None
    }
}

struct Headers<'a>(&'a HeaderMap);

impl Extractor for Headers<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|value| value.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(HeaderName::as_str).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_milliseconds_and_never_ignored() {
        let mut config = Config::default();
        let key = "OTEL_EXPORTER_OTLP_TIMEOUT";
        let timeout = |config: &Config| Target::from_config(config, "LOGS").map(|to| to.timeout);
        assert_eq!(timeout(&config).unwrap(), None);
        config.set(key, "1500");
        assert_eq!(timeout(&config).unwrap(), Some(Duration::from_millis(1500)));
        config.set("OTEL_EXPORTER_OTLP_LOGS_TIMEOUT", "20");
        assert_eq!(timeout(&config).unwrap(), Some(Duration::from_millis(20)));
        config.set("OTEL_EXPORTER_OTLP_LOGS_TIMEOUT", "");
        for bad in ["0", "-1", "10s"] {
            config.set(key, bad);
            let error = timeout(&config).unwrap_err().to_string();
            assert!(
                error.contains(key) && error.contains(&format!("'{bad}'")),
                "{error}"
            );
        }
    }
}
