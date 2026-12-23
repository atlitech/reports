//! The spans, log events, and metrics the engine publishes.

use std::collections::BTreeMap;

use opentelemetry::{InstrumentationScope, metrics::MeterProvider};
use opentelemetry_sdk::metrics::{
    InMemoryMetricExporter, SdkMeterProvider,
    data::{AggregatedMetrics, MetricData},
};
use reports_core::{PageOrientation, PaperSize, PdfOptions, TimeSpan};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use super::support::{Answer, Collector, FakeDevTools, PDF, TestEngine, eventually};
use crate::{NetworkMode, TELEMETRY_NAME, telemetry::Metrics};

const STAGES: [&str; 4] = [
    "atli.reports.page.open",
    "atli.reports.page.set_content",
    "atli.reports.page.wait",
    "atli.reports.pdf.print",
];

#[tokio::test]
async fn a_conversion_is_a_span_with_a_child_span_per_stage() {
    let (telemetry, _guard) = Collector::install();
    let browser = FakeDevTools::start().await;
    let script = browser.script();
    let engine = TestEngine::new(|options, _| {
        options.browser.executable_path = Some(script.path());
        options.browser.max_conversions_per_process = 1;
        options.network.mode = NetworkMode::Unrestricted;
    });
    let options = PdfOptions {
        paper_size: PaperSize::A4,
        orientation: PageOrientation::Landscape,
        generate_tagged_pdf: false,
        ..PdfOptions::default()
    };
    let root = tracing::info_span!("request");
    // The server creates the future inside the request's span but may run it in a task outside it.
    let (conversion, _chunks) = root.in_scope(|| {
        engine.begin(
            "<p>tenant-secret-4711 \u{1F680}</p>",
            options,
            CancellationToken::new(),
        )
    });
    conversion.await.unwrap();

    let conversion = telemetry.span("atli.reports.convert");
    assert_eq!(conversion.target, TELEMETRY_NAME);
    assert_eq!(conversion.parent, telemetry.span("request").id);
    assert_eq!(telemetry.children(&conversion), STAGES);
    assert!(!conversion.has_failed());
    for (field, value) in [
        ("atli.reports.html.length", "28"),
        ("atli.reports.pdf.paper_size", "a4"),
        ("atli.reports.pdf.orientation", "landscape"),
        ("atli.reports.pdf.tagged", "false"),
        ("atli.reports.pdf.wait_for_signal", "false"),
        ("atli.reports.pdf.size", "19"),
    ] {
        assert_eq!(conversion.field(field), value, "{field}");
    }
    assert!(!conversion.fields.contains_key("error.type"));
    assert_eq!(
        telemetry
            .span("atli.reports.page.wait")
            .field("atli.reports.page.wait_for"),
        "load"
    );

    // The conversion launched the browser, and its lease was the browser's last.
    let open = telemetry.span("atli.reports.page.open");
    assert_eq!(open.field("atli.reports.browser.generation"), "1");
    assert_eq!(telemetry.children(&open), ["atli.reports.browser.launch"]);
    let recycle: Vec<_> = telemetry
        .events_in(&open)
        .into_iter()
        .filter(|event| event.target == TELEMETRY_NAME)
        .collect();
    assert_eq!(recycle.len(), 1);
    assert_eq!(recycle[0].name, "atli.reports.browser.recycle");
    assert_eq!(
        recycle[0].field("atli.reports.browser.recycle.reason"),
        "max_conversions"
    );

    let print = telemetry.span("atli.reports.pdf.print");
    assert_eq!(telemetry.children(&print), ["atli.reports.pdf.stream"]);
    for span in [&print, &telemetry.span("atli.reports.pdf.stream")] {
        assert_eq!(span.field("atli.reports.pdf.size"), PDF.len().to_string());
    }

    // The replacement launches in the background, in a trace of its own.
    eventually("the replacement launches", || {
        engine.browsers().current().is_some()
    })
    .await;
    let launches = telemetry.spans("atli.reports.browser.launch");
    assert_eq!(launches.len(), 2);
    assert_eq!(launches[1].parent, None);
    assert_eq!(launches[1].field("atli.reports.browser.generation"), "2");
    assert!(
        launches[1]
            .field("atli.reports.browser.pid")
            .parse::<u32>()
            .unwrap()
            > 0
    );
    engine.shutdown().await;

    assert_eq!(telemetry.logs(300).len(), 2);
    assert_eq!(
        telemetry.logs(302)[0].name,
        "Recycling browser 1 because it served its maximum number of conversions"
    );
    assert_eq!(telemetry.logs(304).len(), 2);
    for recorded in telemetry.all() {
        assert!(!format!("{recorded:?}").contains("tenant-secret"));
        if recorded.id.is_some() {
            assert!(
                recorded.closed || recorded.name == "request",
                "{recorded:?}"
            );
        }
    }
}

#[tokio::test]
async fn failures_mark_the_conversion_and_the_stage_they_happened_in() {
    let (telemetry, _guard) = Collector::install();
    let browser = FakeDevTools::start().await;
    let script = browser.script();
    let engine = TestEngine::new(|options, _| {
        options.browser.executable_path = Some(script.path());
        options.network.mode = NetworkMode::Unrestricted;
    });

    browser.on("Page.printToPDF", |_| Answer::Error(-32000, "Nope"));
    let error = engine
        .convert("<p>x</p>", PdfOptions::default())
        .await
        .unwrap_err();
    let conversion = telemetry.span("atli.reports.convert");
    assert!(conversion.has_failed());
    assert_eq!(conversion.field("otel.status_description"), error.message);
    assert_eq!(conversion.field("error.type"), "RenderFailed");
    assert!(!conversion.fields.contains_key("atli.reports.pdf.size"));
    assert!(telemetry.span("atli.reports.pdf.print").has_failed());
    assert!(!telemetry.span("atli.reports.page.wait").has_failed());
    assert_eq!(
        telemetry.logs(900)[0].name,
        format!("Conversion failed (RenderFailed): {}", error.message)
    );
    browser.release("Page.printToPDF");

    let signal = PdfOptions {
        wait_for_signal: Some("ready".to_owned()),
        wait_timeout: TimeSpan::from_millis(50),
        ..PdfOptions::default()
    };
    engine.convert("<p>x</p>", signal).await.unwrap_err();
    let wait = telemetry.spans("atli.reports.page.wait").pop().unwrap();
    assert!(wait.has_failed());
    assert_eq!(wait.field("atli.reports.page.wait_for"), "signal");
    assert_eq!(
        telemetry.logs(1001)[0].name,
        "Signal 'ready' timed out after 00:00:00.0500000 during conversion"
    );

    // A defect also records its exception and is logged as an error.
    browser.on("IO.read", |_| {
        Answer::Result(serde_json::json!({"data": 5}))
    });
    engine
        .convert("<p>x</p>", PdfOptions::default())
        .await
        .unwrap_err();
    let print = telemetry.spans("atli.reports.pdf.print").pop().unwrap();
    assert!(
        telemetry
            .events_in(&print)
            .iter()
            .any(|event| event.name == "exception" && event.target == TELEMETRY_NAME)
    );
    assert_eq!(
        telemetry.logs(901)[0].name,
        "Conversion failed unexpectedly at stage 'PDF generation failed'"
    );

    engine
        .convert(" ", PdfOptions::default())
        .await
        .unwrap_err();
    let invalid = telemetry.spans("atli.reports.convert").pop().unwrap();
    assert_eq!(invalid.field("error.type"), "InvalidRequest");
    assert_eq!(telemetry.children(&invalid), [""; 0]);
    engine.shutdown().await;
}

#[tokio::test]
async fn only_a_conversion_that_waits_for_its_turn_has_a_queue_span() {
    let (telemetry, _guard) = Collector::install();
    let browser = FakeDevTools::start().await;
    let script = browser.script();
    let engine = TestEngine::new(|options, _| {
        options.browser.executable_path = Some(script.path());
        options.network.mode = NetworkMode::Unrestricted;
        options.concurrency.max_concurrent_conversions = 1;
    });
    let convert = || engine.convert("<p>x</p>", PdfOptions::default());
    let (first, second) = tokio::join!(
        convert().instrument(tracing::info_span!("first")),
        convert().instrument(tracing::info_span!("second"))
    );
    first.unwrap();
    second.unwrap();
    let queued = telemetry.span("atli.reports.queue.wait");
    assert!(!queued.has_failed());
    let waited = telemetry
        .spans("atli.reports.convert")
        .into_iter()
        .find(|conversion| conversion.id == queued.parent)
        .unwrap();
    assert_eq!(waited.parent, telemetry.span("second").id);
    engine.shutdown().await;
}

/// Every instrument's unit, and its values by outcome.
type Measured = BTreeMap<String, (String, Vec<(String, f64)>, Vec<f64>)>;

fn measure(exporter: &InMemoryMetricExporter, provider: &SdkMeterProvider) -> Measured {
    provider.force_flush().unwrap();
    let mut measured = Measured::new();
    let collections = exporter.get_finished_metrics().unwrap();
    let last = collections.last().unwrap();
    for metric in last.scope_metrics().flat_map(|scope| {
        assert_eq!(scope.scope().name(), TELEMETRY_NAME);
        assert_eq!(scope.scope().version(), Some(env!("CARGO_PKG_VERSION")));
        scope.metrics()
    }) {
        let mut values = Vec::new();
        let mut bounds = Vec::new();
        match metric.data() {
            AggregatedMetrics::F64(MetricData::Histogram(histogram)) => {
                for point in histogram.data_points() {
                    let outcome = point.attributes().map(|a| a.value.to_string()).collect();
                    #[expect(clippy::cast_precision_loss, reason = "a handful of conversions")]
                    values.push((outcome, point.count() as f64));
                    bounds = point.bounds().collect();
                }
            }
            #[expect(clippy::cast_precision_loss, reason = "a handful of conversions")]
            AggregatedMetrics::I64(MetricData::Sum(sum)) => {
                values.extend(sum.data_points().map(|p| (String::new(), p.value() as f64)));
            }
            #[expect(clippy::cast_precision_loss, reason = "a handful of conversions")]
            AggregatedMetrics::U64(MetricData::Sum(sum)) => {
                values.extend(sum.data_points().map(|point| {
                    let attributes = point.attributes().map(|a| a.value.to_string()).collect();
                    (attributes, point.value() as f64)
                }));
            }
            #[expect(clippy::cast_precision_loss, reason = "a handful of conversions")]
            AggregatedMetrics::U64(MetricData::Histogram(histogram)) => {
                for point in histogram.data_points() {
                    let attributes = point.attributes().map(|a| a.value.to_string()).collect();
                    values.push((attributes, point.count() as f64));
                    bounds = point.bounds().collect();
                }
            }
            other => panic!("unexpected data: {other:?}"),
        }
        values.sort_by(|a, b| a.0.cmp(&b.0));
        measured.insert(
            metric.name().to_owned(),
            (metric.unit().to_owned(), values, bounds),
        );
    }
    measured
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one run measured by every instrument"
)]
async fn conversions_and_browsers_are_measured() {
    let exporter = InMemoryMetricExporter::default();
    let provider = SdkMeterProvider::builder()
        .with_periodic_exporter(exporter.clone())
        .build();
    let metrics = Metrics::new(
        &provider.meter_with_scope(
            InstrumentationScope::builder(TELEMETRY_NAME)
                .with_version(env!("CARGO_PKG_VERSION"))
                .build(),
        ),
    );
    let browser = FakeDevTools::start().await;
    let script = browser.script();
    let engine = TestEngine::with_metrics(metrics, |options, _| {
        options.browser.executable_path = Some(script.path());
        options.browser.max_conversions_per_process = 2;
        options.concurrency.max_concurrent_conversions = 1;
        options.network.mode = NetworkMode::Unrestricted;
    });

    let convert = || engine.convert("<p>x</p>", PdfOptions::default());
    let (first, second) = tokio::join!(convert(), convert());
    first.unwrap();
    second.unwrap();
    engine
        .convert(" ", PdfOptions::default())
        .await
        .unwrap_err();
    // Dropped conversions count as cancelled.
    drop(Box::pin(engine.begin(
        "<p>x</p>",
        PdfOptions::default(),
        CancellationToken::new(),
    )));
    let (mut dropped, _chunks) =
        engine.begin("<p>x</p>", PdfOptions::default(), CancellationToken::new());
    assert!(futures_util::poll!(&mut dropped).is_pending());
    drop(dropped);
    eventually("the dropped conversion is cleaned up", || engine.is_idle()).await;
    eventually("the replacement is up", || {
        engine.browsers().current().is_some()
    })
    .await;
    engine.shutdown().await;

    let measured = measure(&exporter, &provider);
    let one = |value: f64| vec![(String::new(), value)];
    let (unit, outcomes, bounds) = &measured["atli.reports.conversion.duration"];
    assert_eq!(unit, "s");
    assert_eq!(
        *outcomes,
        [
            ("Canceled".to_owned(), 1.0),
            ("InvalidRequest".to_owned(), 1.0),
            ("success".to_owned(), 2.0)
        ]
    );
    assert_eq!(
        *bounds,
        [
            0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0, 15.0, 30.0,
            60.0, 120.0
        ]
    );
    let (unit, waits, bounds) = &measured["atli.reports.queue.wait"];
    assert_eq!((unit.as_str(), waits), ("s", &one(1.0)));
    assert_eq!(
        *bounds,
        [
            0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 15.0, 20.0, 30.0, 60.0
        ]
    );
    for (name, unit, value) in [
        ("atli.reports.conversion.active", "{conversion}", 0.0),
        ("atli.reports.queue.length", "{conversion}", 0.0),
        ("atli.reports.browser.launches", "{process}", 2.0),
    ] {
        let (measured_unit, values, _) = &measured[name];
        assert_eq!(
            (measured_unit.as_str(), values),
            (unit, &one(value)),
            "{name}"
        );
    }
    let (_, recycles, _) = &measured["atli.reports.browser.recycles"];
    assert_eq!(*recycles, [("max_conversions".to_owned(), 1.0)]);
    let (unit, launches, _) = &measured["atli.reports.browser.launch.duration"];
    assert_eq!(
        (unit.as_str(), launches),
        ("s", &vec![("success".to_owned(), 2.0)])
    );
    // The one that was dropped had reached a page or not; the two that finished went through every stage.
    let (unit, stages, _) = &measured["atli.reports.stage.duration"];
    assert_eq!(unit, "s");
    for stage in ["open", "content", "wait", "print", "stream", "close"] {
        assert!(
            stages
                .iter()
                .any(|(name, count)| name == stage && *count >= 2.0),
            "{stage}: {stages:?}"
        );
    }
    for size in ["atli.reports.html.size", "atli.reports.pdf.size"] {
        assert_eq!(measured[size].0, "By", "{size}");
    }
}
