use std::{sync::Arc, time::Instant};

use reports_core::{
    ConversionError, ConversionErrorKind, ConvertRequest, PdfOptions, PdfSink, TimeSpan,
};
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, Span};

use crate::{
    browser::{BrowserLease, BrowserManager},
    document::{Life, has_other_scripts, life},
    error::{EngineError, canceled, conversion_timeout, signal_timeout},
    health::ConversionTracker,
    limiter::{Admission, Limiter, Permit},
    options::MEBIBYTE,
    page::IsolatedPage,
    telemetry::{self, Metrics, StageClock, category::CONVERTER, engine_span},
};

const OPEN_STAGE: &str = "Failed to open a browser page";
const SIGNAL_STAGE: &str = "Failed to register the signal";
const CONTENT_STAGE: &str = "Failed to set HTML content";
const WAIT_STAGE: &str = "Failed waiting for the page";
const PRINT_STAGE: &str = "PDF generation failed";

/// Converts HTML to PDF in the engine's browser, one isolated page per conversion.
pub(crate) struct HtmlToPdf {
    pub(crate) browsers: Arc<BrowserManager>,
    pub(crate) limiter: Arc<Limiter>,
    pub(crate) tracker: Arc<ConversionTracker>,
    pub(crate) metrics: Arc<Metrics>,
    /// The most memory a page's process may map, in bytes.
    pub(crate) page_memory: Option<u64>,
    pub(crate) timeout: TimeSpan,
    /// The longest a conversion may wait for its signal.
    pub(crate) max_signal_wait: TimeSpan,
}

/// One conversion's surroundings.
pub(crate) struct Job {
    pub(crate) request: ConvertRequest,
    pub(crate) sink: PdfSink,
    pub(crate) cancel: CancellationToken,
    /// The conversion's span.
    pub(crate) span: Span,
    pub(crate) started: Instant,
}

/// Why a conversion stops before its work is done.
#[derive(Clone, Copy)]
enum Stop {
    /// The caller cancelled it, or nobody reads the PDF any more.
    Canceled,
    /// It ran out of the conversion timeout.
    Deadline,
}

/// What a conversion holds and how far it got, kept outside the work so that it survives the work
/// being dropped.
struct Progress {
    stage: &'static str,
    /// The span of the current stage.
    span: Span,
    clock: StageClock,
    held: Held,
}

impl Progress {
    /// Ends the last stage and closes the page, which is not part of it. Whoever stopped the conversion does
    /// not wait for that: the browser may have stopped answering.
    async fn finish(&mut self, wait: bool) {
        self.span = Span::none();
        self.clock.enter("close");
        if let Some(released) = self.held.release()
            && wait
        {
            let _ = released.await;
        }
    }
}

/// A conversion's page, browser lease, and slot, given back in that order: a page still counts against
/// the limit while the browser disposes of it.
struct Held {
    page: Option<(IsolatedPage, BrowserLease)>,
    permit: Option<Permit>,
}

impl Held {
    /// Gives everything back in a task of its own, which finishes even if nobody waits for it.
    fn release(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let permit = self.permit.take();
        let (page, lease) = self.page.take()?;
        // Outside a runtime there is nothing to run the cleanup on, and dropping the page does what
        // is still possible.
        let runtime = Handle::try_current().ok()?;
        Some(runtime.spawn(async move {
            page.close().await;
            drop(lease);
            drop(permit);
        }))
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        drop(self.release());
    }
}

/// Records the outcome of a conversion, including one whose future is dropped.
struct Outcome {
    metrics: Arc<Metrics>,
    span: Span,
    started: Instant,
    recorded: bool,
}

impl Outcome {
    fn record(&mut self, error: Option<&ConversionError>) {
        self.recorded = true;
        self.metrics
            .conversion_finished(self.started.elapsed(), error.map(|error| error.kind));
        if let Some(error) = error {
            telemetry::conversion_failed(&self.span, error);
        }
    }
}

impl Drop for Outcome {
    fn drop(&mut self) {
        if !self.recorded {
            self.record(Some(&canceled()));
        }
    }
}

impl HtmlToPdf {
    pub(crate) async fn convert(self: Arc<Self>, job: Job) -> Result<u64, ConversionError> {
        let mut outcome = Outcome {
            metrics: Arc::clone(&self.metrics),
            span: job.span.clone(),
            started: job.started,
            recorded: false,
        };
        let result = match validate(&job.request) {
            Err(error) => Err(error),
            Ok(()) if job.cancel.is_cancelled() => Err(canceled()),
            Ok(()) => {
                let span = job.span.clone();
                let result = self.run(job).instrument(span).await;
                self.track(result.as_ref().err());
                result
            }
        };
        outcome.record(result.as_ref().err());
        result
    }

    async fn run(&self, job: Job) -> Result<u64, ConversionError> {
        let Job {
            request,
            sink,
            cancel,
            span: conversion,
            started,
        } = job;
        // Counted from the call, not from the first poll.
        let deadline = self
            .timeout
            .limit()
            .map(|limit| tokio::time::Instant::from_std(started) + limit);
        let stopped = async {
            let deadline = async {
                match deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                () = cancel.cancelled() => Stop::Canceled,
                () = sink.closed() => Stop::Canceled,
                () = deadline => Stop::Deadline,
            }
        };
        let mut stopped = std::pin::pin!(stopped);

        let permit = match self.limiter.admit(&request.caller) {
            Err(error) => return Err(error.to_conversion_error(OPEN_STAGE)),
            Ok(Admission::Granted(permit)) => permit,
            Ok(Admission::Queued(waiting)) => {
                // Only a conversion that has to wait for its turn gets a queue span.
                let span = engine_span!(parent: conversion.id(), "atli.reports.queue.wait");
                let turn = tokio::select! {
                    biased;
                    turn = waiting.turn() => {
                        turn.map_err(|error| error.to_conversion_error(OPEN_STAGE))
                    }
                    stop = &mut stopped => Err(self.stopped(stop, &span)),
                };
                match turn {
                    Ok(permit) => permit,
                    Err(error) if error.kind == ConversionErrorKind::Busy => {
                        telemetry::failed(&span, &error.message);
                        return Err(error);
                    }
                    Err(error) => return Err(error),
                }
            }
        };

        let mut progress = Progress {
            stage: OPEN_STAGE,
            span: engine_span!(
                parent: conversion.id(),
                "atli.reports.page.open",
                atli.reports.browser.generation = tracing::field::Empty,
            ),
            clock: StageClock::new(Arc::clone(&self.metrics)),
            held: Held {
                page: None,
                permit: Some(permit),
            },
        };
        self.metrics.html_received(request.html.len());
        progress.clock.enter("open");
        // Stopping drops the work wherever it is; what it holds is in `progress`.
        let worked = tokio::select! {
            biased;
            worked = self.work(request, &sink, &conversion, &mut progress) => Ok(worked),
            stop = &mut stopped => Err(stop),
        };
        let is_stopped = worked.is_err();
        if is_stopped && progress.held.page.is_none() {
            // It waited too long for its turn, or the browser takes too long to open a page.
            self.browsers.check_soon();
        }
        let result = match worked {
            Ok(Ok(size)) => Ok(size),
            Err(stop) => Err(self.stopped(stop, &progress.span)),
            Ok(Err(Failure::Engine(error))) => {
                // Whatever broke while the conversion was being stopped broke because of that.
                let stop = if cancel.is_cancelled() || sink.is_closed() {
                    Some(Stop::Canceled)
                } else if deadline.is_some_and(|at| at <= tokio::time::Instant::now()) {
                    Some(Stop::Deadline)
                } else {
                    None
                };
                Err(match stop {
                    Some(stop) => self.stopped(stop, &progress.span),
                    None => self.failed(&error, progress.stage, &progress.span),
                })
            }
            Ok(Err(Failure::SignalTimeout(error))) => {
                telemetry::failed(&progress.span, &error.message);
                Err(error)
            }
        };

        progress.finish(!is_stopped).await;
        result
    }

    /// Takes the conversion from an open slot to the last byte of the PDF.
    async fn work(
        &self,
        request: ConvertRequest,
        sink: &PdfSink,
        conversion: &Span,
        progress: &mut Progress,
    ) -> Result<u64, Failure> {
        let ConvertRequest { html, options, .. } = request;
        let page = self
            .browsers
            .open_page()
            .instrument(progress.span.clone())
            .await?;
        let (page, lease) = &*progress.held.page.insert(page);
        let signal = options
            .wait_for_signal
            .as_deref()
            .map(|name| Signal::new(name, options.wait_timeout, self.max_signal_wait));

        progress.span = engine_span!(parent: conversion.id(), "atli.reports.page.set_content");
        progress.clock.enter("content");
        if let Some(Signal { name, .. }) = signal {
            progress.stage = SIGNAL_STAGE;
            tracing::debug!(
                target: CONVERTER,
                event_id = 1000,
                "Signal wait requested for '{name}'"
            );
            page.enable_signal(name)
                .instrument(progress.span.clone())
                .await?;
        }
        progress.stage = CONTENT_STAGE;
        let life = life(&html, &options);
        let other_scripts = has_other_scripts(&html);
        if let Some(window) = page.window()
            && life == Life::None
        {
            page.hold_still(window)
                .instrument(progress.span.clone())
                .await?;
        }
        page.set_content(html)
            .instrument(progress.span.clone())
            .await?;

        progress.stage = WAIT_STAGE;
        progress.clock.enter("wait");
        progress.span = engine_span!(
            parent: conversion.id(),
            "atli.reports.page.wait",
            atli.reports.page.wait_for = if signal.is_some() { "signal" } else { "load" },
        );
        if life == Life::Scripts {
            // It waits for frames, which takes time and hardly any CPU: enough of it to open a page in.
            lease.prepare_next();
        }
        wait(page, signal, life, other_scripts)
            .instrument(progress.span.clone())
            .await?;

        progress.stage = PRINT_STAGE;
        progress.clock.enter("print");
        progress.span = engine_span!(
            parent: conversion.id(),
            "atli.reports.pdf.print",
            atli.reports.pdf.size = tracing::field::Empty,
        );
        let size = page
            .print(&options, sink, signal.is_none(), || {
                progress.clock.enter("stream");
            })
            .instrument(progress.span.clone())
            .await?;
        self.metrics.pdf_written(size);
        for span in [&progress.span, conversion] {
            span.record("atli.reports.pdf.size", telemetry::integer(size));
        }
        Ok(size)
    }

    /// The error of a conversion that was stopped, which its last stage shows as cancelled.
    fn stopped(&self, stop: Stop, stage: &Span) -> ConversionError {
        let error = canceled();
        telemetry::failed(stage, &error.message);
        match stop {
            Stop::Canceled => error,
            Stop::Deadline => conversion_timeout(self.timeout),
        }
    }

    /// Counts how the conversion went. That says nothing about the browser, or one caller could take the
    /// server from all others with bad documents: `BrowserManager` judges it by the pages it opens.
    fn track(&self, error: Option<&ConversionError>) {
        use ConversionErrorKind as Kind;
        match error.map(|error| error.kind) {
            None => self.tracker.record(true),
            Some(Kind::Busy | Kind::Canceled | Kind::InvalidRequest | Kind::PolicyDenied) => {}
            Some(_) => self.tracker.record(false),
        }
    }

    /// The error of a conversion that failed in `stage`.
    fn failed(&self, error: &EngineError, stage: &'static str, span: &Span) -> ConversionError {
        let mut converted = report_failure(error, stage, span);
        // Chromium reports a page that ran out of memory like any other crash.
        if let (EngineError::TargetCrashed, Some(limit)) = (error, self.page_memory) {
            converted.message = format!(
                "{} It may have needed more than the {} MiB of memory a document can have.",
                converted.message,
                limit / MEBIBYTE
            );
        }
        converted
    }
}

enum Failure {
    Engine(EngineError),
    SignalTimeout(ConversionError),
}

impl From<EngineError> for Failure {
    fn from(error: EngineError) -> Self {
        Self::Engine(error)
    }
}

/// The signal a document gives when its content is there.
#[derive(Clone, Copy)]
struct Signal<'a> {
    name: &'a str,
    limit: TimeSpan,
    /// Whether the document asked for more time than it gets.
    is_cut: bool,
}

impl<'a> Signal<'a> {
    fn new(name: &'a str, asked: TimeSpan, most: TimeSpan) -> Self {
        let is_cut = match (asked.limit(), most.limit()) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some(asked), Some(most)) => asked > most,
        };
        Self {
            name,
            limit: if is_cut { most } else { asked },
            is_cut,
        }
    }
}

/// Waits for the signal if there is one, else until the document has loaded. In either case, what moves in
/// it is taken to its end: a signal says that the content is there, not which frame of a fade to print.
async fn wait(
    page: &IsolatedPage,
    signal: Option<Signal<'_>>,
    life: Life,
    other_scripts: bool,
) -> Result<(), Failure> {
    let Some(Signal {
        name,
        limit,
        is_cut,
    }) = signal
    else {
        return Ok(page.settle(true, life, other_scripts).await?);
    };
    if page.wait_for_signal(limit).await? {
        return Ok(page.settle(false, life, other_scripts).await?);
    }
    tracing::warn!(
        target: CONVERTER,
        event_id = 1001,
        "Signal '{name}' timed out after {limit} during conversion"
    );
    Err(Failure::SignalTimeout(signal_timeout(name, limit, is_cut)))
}

fn validate(request: &ConvertRequest) -> Result<(), ConversionError> {
    let ConvertRequest { html, options, .. } = request;
    let PdfOptions {
        wait_for_signal,
        wait_timeout,
        ..
    } = options;
    let is_blank = |text: &str| text.chars().all(char::is_whitespace);
    let problem = if is_blank(html) {
        "HTML content is required."
    } else if wait_for_signal.as_deref().is_some_and(is_blank) {
        "The signal name must not be blank."
    } else if wait_for_signal.is_some() && wait_timeout.is_negative() {
        "The signal wait timeout must not be negative."
    } else {
        return Ok(());
    };
    Err(ConversionError::new(
        ConversionErrorKind::InvalidRequest,
        problem,
    ))
}

/// Logs a failure and marks the stage it happened in.
fn report_failure(error: &EngineError, stage: &'static str, span: &Span) -> ConversionError {
    let expected = error.is_expected();
    let converted = error.to_conversion_error(stage);
    telemetry::failed(span, &converted.message);
    if expected {
        if converted.kind != ConversionErrorKind::Canceled {
            tracing::warn!(
                target: CONVERTER,
                event_id = 900,
                "Conversion failed ({}): {}",
                converted.kind,
                converted.message
            );
        }
    } else {
        telemetry::exception(span, error);
        tracing::error!(
            target: CONVERTER,
            event_id = 901,
            exception = %error,
            "Conversion failed unexpectedly at stage '{stage}'"
        );
    }
    converted
}
