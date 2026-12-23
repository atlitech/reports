use std::{sync::Arc, time::Instant};

use reports_core::{
    BoxFuture, ConversionError, ConvertRequest, Converter, HealthCheck, PdfSink,
    config::ConfigError,
};
use tokio_util::sync::CancellationToken;

use crate::{
    EngineOptions,
    browser::{BrowserManager, delete_leftover_profiles},
    conversion::{HtmlToPdf, Job},
    health::{BrowserHealthCheck, ConversionHealthCheck},
    limiter::Limiter,
    options::Tuning,
    telemetry::{Metrics, category::HOSTED_SERVICE, conversion_span},
};

/// Converts HTML to PDF in one long-lived browser that all conversions share.
///
/// Call [`shutdown`](Self::shutdown) before dropping it: that is what drains running conversions and
/// waits for the browser to be gone.
pub struct Engine {
    options: Arc<EngineOptions>,
    converter: Arc<HtmlToPdf>,
}

impl Engine {
    /// Creates an engine. Nothing runs until the first conversion or [`start`](Self::start).
    pub fn new(options: EngineOptions) -> Result<Arc<Self>, ConfigError> {
        Self::with_tuning(options, Tuning::default(), Metrics::global())
    }

    pub(crate) fn with_tuning(
        options: EngineOptions,
        tuning: Tuning,
        metrics: Metrics,
    ) -> Result<Arc<Self>, ConfigError> {
        options.validate()?;
        let options = Arc::new(options);
        let metrics = Arc::new(metrics);
        let converter = Arc::new(HtmlToPdf {
            browsers: BrowserManager::new(Arc::clone(&options), tuning, Arc::clone(&metrics)),
            limiter: Limiter::new(&options.concurrency, Arc::clone(&metrics)),
            page_memory: options.memory_limits().page,
            tracker: Arc::default(),
            metrics,
            timeout: options.conversion_timeout,
            max_signal_wait: options.max_signal_wait,
        });
        Ok(Arc::new(Self { options, converter }))
    }

    /// Deletes what an earlier run left behind, and launches the browser if the options ask for that. A
    /// failed launch is not an error: the health check reports it, and the engine retries in the
    /// background.
    pub async fn start(&self) {
        // Nothing has to wait for it.
        drop(tokio::task::spawn_blocking(|| {
            delete_leftover_profiles(&std::env::temp_dir());
        }));
        if self.options.browser.warm_up_on_startup
            && let Err(error) = self.converter.browsers.warm_up().await
        {
            tracing::warn!(
                target: HOSTED_SERVICE,
                event_id = 307,
                exception = %error,
                "Warming up the browser failed; the engine retries the launch in the background"
            );
        }
    }

    /// Stops accepting conversions, waits up to the shutdown timeout for running ones, and closes
    /// every browser. Dropping the future does not stop the shutdown.
    pub async fn shutdown(&self) {
        self.converter.browsers.shut_down().await;
    }

    /// `browser` (whether the browser starts and opens pages), for readiness, and `conversion_health` (how
    /// recent conversions went), for whoever wants to know.
    pub fn health_checks(self: &Arc<Self>) -> Vec<Arc<dyn HealthCheck>> {
        vec![
            Arc::new(BrowserHealthCheck::new(
                Arc::clone(&self.converter.browsers),
                Arc::clone(&self.options),
            )),
            Arc::new(ConversionHealthCheck::new(Arc::clone(
                &self.converter.tracker,
            ))),
        ]
    }
}

impl Converter for Engine {
    fn convert(
        &self,
        request: ConvertRequest,
        sink: PdfSink,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<u64, ConversionError>> {
        // Here rather than on the first poll, which may happen in a task without the caller's span.
        let job = Job {
            span: conversion_span(&request.html, &request.options),
            started: Instant::now(),
            request,
            sink,
            cancel,
        };
        Box::pin(Arc::clone(&self.converter).convert(job))
    }
}

#[cfg(test)]
impl Engine {
    pub(crate) fn browsers(&self) -> &Arc<BrowserManager> {
        &self.converter.browsers
    }

    pub(crate) fn limiter(&self) -> &Limiter {
        &self.converter.limiter
    }

    pub(crate) fn tracker(&self) -> &crate::health::ConversionTracker {
        &self.converter.tracker
    }
}
