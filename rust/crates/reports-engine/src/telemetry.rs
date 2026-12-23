use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use opentelemetry::{
    InstrumentationScope, KeyValue,
    metrics::{Counter, Histogram, Meter, UpDownCounter},
};
use reports_core::{ConversionError, ConversionErrorKind, PageOrientation, PaperSize, PdfOptions};
use tracing::{Span, field::Empty};

use crate::{error::EngineError, format::double};

/// The name of the engine's activity source and meter, and the target of its spans.
pub const TELEMETRY_NAME: &str = "Atli.Reports.Engine";

/// Logger categories, the targets of the engine's log events.
pub(crate) mod category {
    pub(crate) const BROWSER_MANAGER: &str = "Atli.Reports.Engine.Chromium.Browser.BrowserManager";
    pub(crate) const BROWSER_INSTANCE: &str =
        "Atli.Reports.Engine.Chromium.Browser.BrowserInstance";
    pub(crate) const BROWSER_PROCESS: &str = "Atli.Reports.Engine.Chromium.Browser.BrowserProcess";
    pub(crate) const CONNECTION: &str =
        "Atli.Reports.Engine.Chromium.Connection.DevToolsConnection";
    pub(crate) const CONVERTER: &str = "Atli.Reports.Engine.Conversion.HtmlToPdfConverter";
    pub(crate) const HOSTED_SERVICE: &str =
        "Atli.Reports.Engine.Hosting.ReportsEngineHostedService";
}

/// Starts a span with the fields every engine span can end with.
macro_rules! engine_span {
    (parent: $parent:expr, $name:literal $(, $($fields:tt)*)?) => {
        tracing::info_span!(
            target: $crate::telemetry::TELEMETRY_NAME,
            parent: $parent,
            $name,
            otel.status_code = tracing::field::Empty,
            otel.status_description = tracing::field::Empty,
            $($($fields)*)?
        )
    };
}
pub(crate) use engine_span;

/// Starts the span of one conversion, a child of the caller's.
pub(crate) fn conversion_span(html: &str, options: &PdfOptions) -> Span {
    let span = engine_span!(
        parent: Span::current().id(),
        "atli.reports.convert",
        "error.type" = Empty,
        atli.reports.html.length = Empty,
        atli.reports.pdf.paper_size = Empty,
        atli.reports.pdf.orientation = Empty,
        atli.reports.pdf.wait_for_signal = options.wait_for_signal.is_some(),
        atli.reports.pdf.tagged = options.generate_tagged_pdf,
        atli.reports.pdf.size = Empty,
    );
    if !span.is_disabled() {
        span.record("atli.reports.html.length", integer(utf16_length(html)));
        span.record(
            "atli.reports.pdf.paper_size",
            describe_paper_size(options.paper_size),
        );
        span.record(
            "atli.reports.pdf.orientation",
            match options.orientation {
                PageOrientation::Landscape => "landscape",
                PageOrientation::Portrait => "portrait",
            },
        );
    }
    span
}

/// Records a failed conversion on its span.
pub(crate) fn conversion_failed(span: &Span, error: &ConversionError) {
    span.record("error.type", error.kind.as_str());
    failed(span, &error.message);
}

/// Gives a span the error status.
pub(crate) fn failed(span: &Span, message: &str) {
    span.record("otel.status_code", "ERROR");
    span.record("otel.status_description", message);
}

/// Adds the OpenTelemetry `exception` event to a span.
pub(crate) fn exception(span: &Span, error: &EngineError) {
    tracing::info!(
        target: TELEMETRY_NAME,
        parent: span,
        {
            "exception.type" = error.type_name(),
            "exception.message" = %error,
        },
        "exception"
    );
}

/// A count as a span attribute. Only `i64` arrives as a number: the OpenTelemetry layer turns unsigned
/// integers into text.
pub(crate) fn integer(count: u64) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

/// .NET counts UTF-16 code units: one per character, two outside the basic plane.
fn utf16_length(text: &str) -> u64 {
    text.bytes()
        .map(|byte| u64::from(byte & 0xC0 != 0x80) + u64::from(byte >= 0xF0))
        .sum()
}

/// A paper size's common name, or else its dimensions in inches (`8x10in`).
fn describe_paper_size(size: PaperSize) -> String {
    match size {
        PaperSize::LETTER => "letter".to_owned(),
        PaperSize::A4 => "a4".to_owned(),
        PaperSize::LEGAL => "legal".to_owned(),
        PaperSize::A3 => "a3".to_owned(),
        _ => format!("{}x{}in", double(size.width), double(size.height)),
    }
}

/// In seconds: from 10 ms, where a simple document converts, to two minutes.
const CONVERSION_DURATION_BUCKETS: [f64; 17] = [
    0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0, 15.0, 30.0, 60.0,
    120.0,
];

/// In seconds: from 5 ms, a slot freed almost at once, to a minute.
const QUEUE_WAIT_BUCKETS: [f64; 15] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 15.0, 20.0, 30.0, 60.0,
];

/// In seconds. A stage takes milliseconds of a simple document and a minute of one that times out.
const STAGE_BUCKETS: [f64; 14] = [
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 10.0, 30.0, 60.0,
];

/// In bytes, by fours: a one-page invoice is about 70 KB, and 64 MiB is over the default request limit.
const SIZE_BUCKETS: [f64; 8] = [
    4096.0,
    16_384.0,
    65_536.0,
    262_144.0,
    1_048_576.0,
    4_194_304.0,
    16_777_216.0,
    67_108_864.0,
];

/// Bytes of `DevTools` messages this process has sent and received. Plain counters, because a conversion
/// has dozens of messages and an instrument costs more than an atomic addition.
pub(crate) static DEVTOOLS_SENT: AtomicU64 = AtomicU64::new(0);
pub(crate) static DEVTOOLS_RECEIVED: AtomicU64 = AtomicU64::new(0);

/// The stages of a conversion as a metric. They follow each other without gaps, so with the wait in the
/// queue they add up to the conversion.
#[derive(Debug)]
pub(crate) struct StageClock {
    metrics: Arc<Metrics>,
    current: Option<(&'static str, Instant)>,
}

impl StageClock {
    pub(crate) const fn new(metrics: Arc<Metrics>) -> Self {
        Self {
            metrics,
            current: None,
        }
    }

    /// Ends the current stage, however it went, and starts `stage`.
    pub(crate) fn enter(&mut self, stage: &'static str) {
        let now = Instant::now();
        self.end(now);
        self.current = Some((stage, now));
    }

    fn end(&mut self, now: Instant) {
        if let Some((stage, since)) = self.current.take() {
            self.metrics.stage_duration.record(
                (now - since).as_secs_f64(),
                &[KeyValue::new("stage", stage)],
            );
        }
    }
}

impl Drop for StageClock {
    fn drop(&mut self) {
        self.end(Instant::now());
    }
}

#[derive(Debug)]
pub(crate) struct Metrics {
    stage_duration: Histogram<f64>,
    html_size: Histogram<u64>,
    pdf_size: Histogram<u64>,
    rejections: Counter<u64>,
    launch_duration: Histogram<f64>,
    conversion_duration: Histogram<f64>,
    active_conversions: UpDownCounter<i64>,
    queue_length: UpDownCounter<i64>,
    queue_wait: Histogram<f64>,
    browser_launches: Counter<u64>,
    browser_crashes: Counter<u64>,
    browser_recycles: Counter<u64>,
    browser_failures: Counter<u64>,
}

impl Metrics {
    /// The engine's instruments on the global meter provider.
    pub(crate) fn global() -> Self {
        Self::new(&opentelemetry::global::meter_with_scope(
            InstrumentationScope::builder(TELEMETRY_NAME)
                .with_version(env!("CARGO_PKG_VERSION"))
                .build(),
        ))
    }

    pub(crate) fn new(meter: &Meter) -> Self {
        meter
            .u64_observable_counter("atli.reports.devtools.io")
            .with_unit("By")
            .with_description("Bytes of DevTools messages to and from the browser.")
            .with_callback(|observer| {
                for (counter, direction) in [
                    (&DEVTOOLS_SENT, "transmit"),
                    (&DEVTOOLS_RECEIVED, "receive"),
                ] {
                    observer.observe(
                        counter.load(Ordering::Relaxed),
                        &[KeyValue::new("network.io.direction", direction)],
                    );
                }
            })
            .build();
        let size = |name, description| {
            meter
                .u64_histogram(name)
                .with_unit("By")
                .with_description(description)
                .with_boundaries(SIZE_BUCKETS.to_vec())
                .build()
        };
        Self {
            stage_duration: meter
                .f64_histogram("atli.reports.stage.duration")
                .with_unit("s")
                .with_description("Duration of each stage of a conversion after the queue.")
                .with_boundaries(STAGE_BUCKETS.to_vec())
                .build(),
            html_size: size(
                "atli.reports.html.size",
                "Size of the HTML of conversions that got a slot.",
            ),
            pdf_size: size(
                "atli.reports.pdf.size",
                "Size of the PDFs of successful conversions.",
            ),
            rejections: meter
                .u64_counter("atli.reports.queue.rejections")
                .with_unit("{conversion}")
                .with_description(
                    "Conversions refused because the queue was full or the wait too long.",
                )
                .build(),
            launch_duration: meter
                .f64_histogram("atli.reports.browser.launch.duration")
                .with_unit("s")
                .with_description("Time to start a browser and connect to it, or to fail.")
                .with_boundaries(vec![0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0])
                .build(),
            conversion_duration: meter
                .f64_histogram("atli.reports.conversion.duration")
                .with_unit("s")
                .with_description(
                    "Duration of finished conversions, including the wait in the queue.",
                )
                .with_boundaries(CONVERSION_DURATION_BUCKETS.to_vec())
                .build(),
            active_conversions: meter
                .i64_up_down_counter("atli.reports.conversion.active")
                .with_unit("{conversion}")
                .with_description("Conversions holding a slot.")
                .build(),
            queue_length: meter
                .i64_up_down_counter("atli.reports.queue.length")
                .with_unit("{conversion}")
                .with_description("Conversions waiting for a slot.")
                .build(),
            queue_wait: meter
                .f64_histogram("atli.reports.queue.wait")
                .with_unit("s")
                .with_description("Time conversions waited for a slot.")
                .with_boundaries(QUEUE_WAIT_BUCKETS.to_vec())
                .build(),
            browser_launches: meter
                .u64_counter("atli.reports.browser.launches")
                .with_unit("{process}")
                .with_description("Browser processes started.")
                .build(),
            browser_crashes: meter
                .u64_counter("atli.reports.browser.crashes")
                .with_unit("{process}")
                .with_description("Browser processes that exited or disconnected unexpectedly.")
                .build(),
            browser_recycles: meter
                .u64_counter("atli.reports.browser.recycles")
                .with_unit("{process}")
                .with_description(
                    "Browser processes replaced because of their age or conversion count.",
                )
                .build(),
            browser_failures: meter
                .u64_counter("atli.reports.browser.failures")
                .with_unit("{failure}")
                .with_description("Attempts in which no browser started or opened a page.")
                .build(),
        }
    }

    pub(crate) fn conversion_finished(
        &self,
        duration: Duration,
        error: Option<ConversionErrorKind>,
    ) {
        let outcome = error.map_or("success", ConversionErrorKind::as_str);
        self.conversion_duration
            .record(duration.as_secs_f64(), &[KeyValue::new("outcome", outcome)]);
    }

    pub(crate) fn html_received(&self, bytes: usize) {
        self.html_size.record(bytes as u64, &[]);
    }

    pub(crate) fn pdf_written(&self, bytes: u64) {
        self.pdf_size.record(bytes, &[]);
    }

    /// `reason` is `queue_full` or `queue_timeout`.
    pub(crate) fn rejected(&self, reason: &'static str) {
        self.rejections.add(1, &[KeyValue::new("reason", reason)]);
    }

    pub(crate) fn launch_finished(&self, duration: Duration, outcome: &'static str) {
        self.launch_duration
            .record(duration.as_secs_f64(), &[KeyValue::new("outcome", outcome)]);
    }

    pub(crate) fn slot_taken(&self) {
        self.active_conversions.add(1, &[]);
    }

    pub(crate) fn slot_released(&self) {
        self.active_conversions.add(-1, &[]);
    }

    pub(crate) fn enqueued(&self) {
        self.queue_length.add(1, &[]);
    }

    pub(crate) fn dequeued(&self, waited: Duration) {
        self.queue_length.add(-1, &[]);
        self.queue_wait.record(waited.as_secs_f64(), &[]);
    }

    pub(crate) fn browser_launched(&self) {
        self.browser_launches.add(1, &[]);
    }

    pub(crate) fn browser_crashed(&self) {
        self.browser_crashes.add(1, &[]);
    }

    pub(crate) fn browser_failed(&self, reason: &'static str) {
        self.browser_failures
            .add(1, &[KeyValue::new("reason", reason)]);
    }

    pub(crate) fn browser_recycled(&self, reason: &'static str) {
        self.browser_recycles
            .add(1, &[KeyValue::new("reason", reason)]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paper_sizes_are_named_or_measured() {
        for (width, height, expected) in [
            (8.5, 11.0, "letter"),
            (8.27, 11.69, "a4"),
            (8.5, 14.0, "legal"),
            (11.69, 16.54, "a3"),
            (8.0, 10.0, "8x10in"),
        ] {
            assert_eq!(describe_paper_size(PaperSize { width, height }), expected);
        }
    }

    #[test]
    fn html_length_counts_utf16_units() {
        for text in ["", "<p>x</p>", "é\u{2028}中", "a\u{1F680}b"] {
            assert_eq!(utf16_length(text), text.encode_utf16().count() as u64);
        }
    }
}
