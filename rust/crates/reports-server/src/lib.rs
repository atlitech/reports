//! The Reports HTTP server: `POST /convert` over the engine, or over tenants' renderers in gateway
//! mode, with authentication, admission, health, `OpenAPI`, and telemetry. It began as
//! the port of a .NET server; `docs/engine/server.md` describes the contract they share.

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
mod panics;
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

use std::time::Duration;

use reports_core::config::Config;
use tokio::signal::unix::{SignalKind, signal};
use tracing_appender::non_blocking::NonBlockingBuilder;
use tracing_subscriber::{
    Layer as _, filter::FilterFn, layer::SubscriberExt as _, util::SubscriberInitExt as _,
};

/// How long blocking work may hold the exit up, such as the look-up of a name whose servers are silent.
const BLOCKING_TIMEOUT: Duration = Duration::from_secs(1);

/// How long `tracing-appender` waits at most for the console to take the last lines.
const CONSOLE_TIMEOUT: Duration = Duration::from_millis(1100);

/// The longest an exit takes after `HostOptions:DrainDelay` and `HostOptions:ShutdownTimeout` are used up.
/// Nearly always it is a few milliseconds. A pod's grace period has to cover all three.
pub const EXIT_TIMEOUT: Duration = app::BROWSER_TIMEOUT
    .saturating_add(telemetry::EXPORT_TIMEOUT)
    .saturating_add(CONSOLE_TIMEOUT)
    .saturating_add(BLOCKING_TIMEOUT);

/// Runs the server until SIGTERM or SIGINT.
pub fn run(arguments: Vec<String>) -> Result<(), StartupError> {
    block_on(run_until_stopped(arguments))
}

/// Runs `work` on a runtime of its own. Blocking tasks cannot be cancelled, and dropping the runtime would
/// wait for them without a limit, so those that are left end with the process.
fn block_on<T>(work: impl Future<Output = Result<T, StartupError>>) -> Result<T, StartupError> {
    let runtime = tokio::runtime::Runtime::new().map_err(|error| {
        StartupError::Io(format!("Failed to start the runtime: {error}"), error)
    })?;
    let result = runtime.block_on(work);
    runtime.shutdown_timeout(BLOCKING_TIMEOUT);
    result
}

async fn run_until_stopped(arguments: Vec<String>) -> Result<(), StartupError> {
    std::sync::LazyLock::force(&telemetry::STARTED);
    let config = load(std::env::vars(), arguments)?;

    // Every line is kept: a full queue holds the writer up, as in .NET.
    let (console, _flush) = NonBlockingBuilder::default()
        .lossy(false)
        // The queue's room is allocated at the start: 4 MB with the default of 128,000 lines.
        .buffered_lines_limit(8192)
        .finish(std::io::stdout());
    let exporters = telemetry::Exporters::from_config(&config)?;
    install_subscriber(&config, console, exporters.as_ref())?;
    panics::log();

    if let Some(exporters) = &exporters {
        exporters.serve_metrics(&config).await?;
        pod::observe(&opentelemetry::global::meter("Atli.Reports.Server"));
    }
    let result = serve(&config, exporters.is_some()).await;
    if let Some(exporters) = exporters {
        exporters.shutdown().await;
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
    for key in ["ReportsEngine", "ReportsServer"]
        .iter()
        .flat_map(|section| config.unread(section))
    {
        tracing::warn!(
            target: "Atli.Reports.Server",
            event_id = 22,
            "The setting {key} has no effect: it is misspelled, unknown to this server, or not used with the other settings."
        );
    }
    tracing::info!(
        target: "Atli.Reports.Server",
        event_id = 21,
        "Reports server {} (Rust)",
        env!("CARGO_PKG_VERSION")
    );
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

#[cfg(test)]
mod tests {
    use std::{thread::sleep, time::Instant};

    use super::*;

    #[test]
    fn blocking_work_does_not_hold_the_exit_up() {
        let started = Instant::now();
        let result = block_on(async {
            let (sender, running) = tokio::sync::oneshot::channel();
            tokio::task::spawn_blocking(move || {
                let _ = sender.send(());
                sleep(Duration::from_secs(20));
            });
            running.await.unwrap();
            Ok(7)
        });
        assert_eq!(result.unwrap(), 7);
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
