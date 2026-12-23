//! The Reports HTTP server: `POST /convert` over the engine, or over tenants' renderers in gateway
//! mode, with authentication, admission, health, `OpenAPI`, and telemetry. The port of
//! `src/Atli.Reports.Server`; `docs/engine/server.md` describes the contract both share.

mod app;
mod body;
mod connection;
mod convert;
mod ending;
mod health;
mod http_service;
mod intake;
mod logging;
mod openapi;
mod options;
mod pod;
mod problems;
mod prometheus;
mod request;
mod security;
mod settings;
mod telemetry;

pub use app::{Overrides, Running, Server};
pub use security::MetadataSource;
pub use settings::{StartupError, load};

use reports_core::config::Config;
use tokio::signal::unix::{SignalKind, signal};
use tracing_appender::non_blocking::NonBlockingBuilder;
use tracing_subscriber::{
    Layer as _, filter::FilterFn, layer::SubscriberExt as _, util::SubscriberInitExt as _,
};

/// Runs the server until SIGTERM or SIGINT.
pub async fn run(arguments: Vec<String>) -> Result<(), StartupError> {
    std::sync::LazyLock::force(&telemetry::STARTED);
    let config = load(std::env::vars(), arguments)?;

    // Every line is kept: a full queue holds the writer up, as in .NET.
    let (console, _flush) = NonBlockingBuilder::default()
        .lossy(false)
        .finish(std::io::stdout());
    let exporters = telemetry::Exporters::from_config(&config)?;
    install_subscriber(&config, console, exporters.as_ref())?;

    if let Some(exporters) = &exporters {
        exporters.serve_metrics(&config).await?;
        pod::observe(&opentelemetry::global::meter("Atli.Reports.Server"));
    }
    let result = serve(&config, exporters.is_some()).await;
    if let Some(exporters) = exporters {
        // It waits for threads that need this runtime.
        let _ = tokio::task::spawn_blocking(move || exporters.shutdown()).await;
    }
    result
}

async fn serve(config: &Config, exporting: bool) -> Result<(), StartupError> {
    const LIFETIME: &str = "Microsoft.Hosting.Lifetime";
    let listen = |kind| {
        signal(kind).map_err(|error| {
            StartupError::Io(format!("Failed to listen for signals: {error}"), error)
        })
    };
    let mut terminate = listen(SignalKind::terminate())?;
    let mut interrupt = listen(SignalKind::interrupt())?;

    let server = Server::build(config, exporting, Overrides::default())?;
    let running = server.start().await?;
    if exporting {
        telemetry::started_listening();
    }
    tracing::info!(target: LIFETIME, "Application started. Press Ctrl+C to shut down.");
    tracing::info!(target: LIFETIME, "Hosting environment: {}", settings::environment(config));
    tracing::info!(target: LIFETIME, "Content root path: {}", settings::content_root(config).display());
    let mut told_to_stop = async || {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    };
    told_to_stop().await;
    tracing::info!(target: LIFETIME, "Application is shutting down...");
    // Whoever says it twice does not want to wait.
    running.drain(told_to_stop()).await;
    running.shutdown().await;
    Ok(())
}

/// Sends events to the console and, with exporters, spans and events to OTLP. Without them no
/// span is ever enabled, so spans cost the request path one load each.
fn install_subscriber(
    config: &Config,
    console: tracing_appender::non_blocking::NonBlocking,
    exporters: Option<&telemetry::Exporters>,
) -> Result<(), StartupError> {
    let levels = logging::Levels::from_config(config, "Console")?;
    let console = logging::ConsoleLayer::new(console)
        .with_filter(FilterFn::new(move |metadata| levels.enabled(metadata)));
    let exported = match exporters {
        None => None,
        Some(exporters) if !telemetry::Exporters::traces(config) => {
            opentelemetry::global::set_meter_provider(exporters.meter.clone());
            None
        }
        Some(exporters) => {
            opentelemetry::global::set_meter_provider(exporters.meter.clone());
            let of_request = |metadata: &tracing::Metadata<'_>| {
                let target = metadata.target();
                target == logging::SPAN_EVENTS
                    || (metadata.is_span() && target == telemetry::REQUESTS)
            };
            let traces = tracing_opentelemetry::layer()
                .with_tracer(exporters.tracer())
                .with_location(false)
                .with_threads(false)
                .with_target(false)
                .with_level(false)
                .with_tracked_inactivity(false)
                .with_filter(FilterFn::new(of_request));
            let levels = logging::Levels::from_config(config, "OpenTelemetry")?;
            // The exporter's own HTTP client must not log into the exporter.
            let logs = opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge::new(
                &exporters.logger,
            )
            .with_filter(FilterFn::new(move |metadata| {
                levels.enabled(metadata)
                    && metadata
                        .target()
                        .starts_with(|c: char| c.is_ascii_uppercase())
            }));
            Some(traces.and_then(logs))
        }
    };
    let subscriber = tracing_subscriber::registry().with(console);
    // Not an absent layer: that one wants every span, and then each request makes its spans for nobody.
    match exported {
        None => subscriber.try_init(),
        Some(exported) => subscriber.with(exported).try_init(),
    }
    .map_err(|error| StartupError::invalid(error.to_string()))
}
