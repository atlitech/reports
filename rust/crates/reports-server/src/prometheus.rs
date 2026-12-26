//! `GET /metrics` in Prometheus's text format, on a port of its own. `OTEL_METRICS_EXPORTER=prometheus`
//! switches it on in place of the OTLP export of metrics.

use std::{
    fmt::{Display, Write as _},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use axum::{Router, extract::State, response::IntoResponse, routing::get};
use http::{StatusCode, header};
use opentelemetry::KeyValue;
use opentelemetry_sdk::{
    error::OTelSdkResult,
    metrics::{
        PeriodicReader, SdkMeterProvider, Temporality,
        data::{AggregatedMetrics, MetricData, ResourceMetrics},
        exporter::PushMetricExporter,
    },
};
use tokio::net::TcpListener;

/// Keeps what was collected last, as text. A scrape collects by flushing the reader.
#[derive(Clone, Default)]
pub(crate) struct TextExporter(Arc<Mutex<String>>);

impl TextExporter {
    /// A reader that collects when it is flushed, and else practically never.
    pub(crate) fn reader(&self) -> PeriodicReader<Self> {
        PeriodicReader::builder(self.clone())
            .with_interval(Duration::from_hours(24))
            .build()
    }
}

#[expect(clippy::unused_async_trait_impl, reason = "the trait asks for it")]
impl PushMetricExporter for TextExporter {
    async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = render(metrics);
        Ok(())
    }

    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }

    fn shutdown_with_timeout(&self, _: Duration) -> OTelSdkResult {
        Ok(())
    }

    fn temporality(&self) -> Temporality {
        Temporality::Cumulative
    }
}

/// Answers scrapes on `listener` until it is dropped.
pub(crate) async fn serve(listener: TcpListener, meter: SdkMeterProvider, text: TextExporter) {
    let router = Router::new()
        .route("/metrics", get(scrape))
        .with_state((meter, text));
    let _ = axum::serve(listener, router).await;
}

async fn scrape(
    State((meter, text)): State<(SdkMeterProvider, TextExporter)>,
) -> impl IntoResponse + use<> {
    // Collecting reads /proc and waits for the reader's thread.
    let collected = tokio::task::spawn_blocking(move || {
        meter.force_flush()?;
        Ok::<_, opentelemetry_sdk::error::OTelSdkError>(
            text.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        )
    })
    .await;
    match collected {
        Ok(Ok(text)) => (
            StatusCode::OK,
            [(
                header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            )],
            text,
        ),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            String::new(),
        ),
    }
}

fn render(metrics: &ResourceMetrics) -> String {
    let mut text = String::with_capacity(16 << 10);
    // Which server this is, as OpenTelemetry tells Prometheus: its name, version, and so on.
    text.push_str("# HELP target_info The server's own attributes.\n# TYPE target_info gauge\n");
    let attributes: Vec<_> = metrics
        .resource()
        .iter()
        .map(|(key, value)| KeyValue::new(key.clone(), value.clone()))
        .collect();
    sample(&mut text, "target_info", "", attributes.iter(), None, 1);
    for metric in metrics
        .scope_metrics()
        .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
    {
        let name = name_of(metric.name(), metric.unit());
        let description = metric
            .description()
            .replace('\\', "\\\\")
            .replace('\n', "\\n");
        match metric.data() {
            AggregatedMetrics::F64(data) => write_metric(&mut text, &name, &description, data),
            AggregatedMetrics::U64(data) => write_metric(&mut text, &name, &description, data),
            AggregatedMetrics::I64(data) => write_metric(&mut text, &name, &description, data),
        }
    }
    text
}

/// The name by OpenTelemetry's rules for Prometheus, except for `_total`, which only counters get.
fn name_of(name: &str, unit: &str) -> String {
    let mut name = name.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
    let suffix = match unit {
        "s" => "_seconds",
        "By" => "_bytes",
        _ => "",
    };
    if !name.ends_with(suffix) {
        name.push_str(suffix);
    }
    name
}

fn write_metric<T: Display + Copy>(
    text: &mut String,
    name: &str,
    description: &str,
    data: &MetricData<T>,
) {
    // Writing to a string cannot fail.
    match data {
        MetricData::Gauge(gauge) => {
            let _ = writeln!(text, "# HELP {name} {description}\n# TYPE {name} gauge");
            for point in gauge.data_points() {
                sample(text, name, "", point.attributes(), None, point.value());
            }
        }
        MetricData::Sum(sum) => {
            let (kind, suffix) = if sum.is_monotonic() {
                ("counter", "_total")
            } else {
                ("gauge", "")
            };
            let _ = writeln!(
                text,
                "# HELP {name}{suffix} {description}\n# TYPE {name}{suffix} {kind}"
            );
            for point in sum.data_points() {
                sample(text, name, suffix, point.attributes(), None, point.value());
            }
        }
        MetricData::Histogram(histogram) => {
            let _ = writeln!(text, "# HELP {name} {description}\n# TYPE {name} histogram");
            for point in histogram.data_points() {
                let mut below = 0;
                let bounds = point.bounds().map(|bound| bound.to_string());
                for (bound, count) in bounds.chain(["+Inf".to_owned()]).zip(point.bucket_counts()) {
                    below += count;
                    sample(
                        text,
                        name,
                        "_bucket",
                        point.attributes(),
                        Some(&bound),
                        below,
                    );
                }
                sample(text, name, "_sum", point.attributes(), None, point.sum());
                sample(
                    text,
                    name,
                    "_count",
                    point.attributes(),
                    None,
                    point.count(),
                );
            }
        }
        // The server configures none.
        MetricData::ExponentialHistogram(_) => {}
    }
}

fn sample<'a>(
    text: &mut String,
    name: &str,
    suffix: &str,
    attributes: impl Iterator<Item = &'a KeyValue>,
    bound: Option<&str>,
    value: impl Display,
) {
    text.push_str(name);
    text.push_str(suffix);
    let mut separator = '{';
    let mut label = |text: &mut String, key: &str, value: &str| {
        let key = key.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
        let value = value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n");
        let _ = write!(text, "{separator}{key}=\"{value}\"");
        separator = ',';
    };
    for attribute in attributes {
        label(text, attribute.key.as_str(), &attribute.value.as_str());
    }
    if let Some(bound) = bound {
        label(text, "le", bound);
    }
    if separator == ',' {
        text.push('}');
    }
    let _ = writeln!(text, " {value}");
}

#[cfg(test)]
mod tests {
    use opentelemetry::metrics::MeterProvider as _;

    use super::*;

    #[test]
    fn metrics_are_rendered_in_the_text_format() {
        let text = TextExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(text.reader())
            .with_resource(
                opentelemetry_sdk::Resource::builder_empty()
                    .with_attribute(KeyValue::new("service.name", "reports"))
                    .build(),
            )
            .build();
        let meter = provider.meter("test");
        let attributes = [KeyValue::new("process.type", "a\"b\\c")];
        meter
            .u64_counter("a.count")
            .with_unit("{thing}")
            .build()
            .add(3, &attributes);
        meter.i64_up_down_counter("a.level").build().add(-2, &[]);
        let histogram = meter
            .f64_histogram("a.wait")
            .with_unit("s")
            .with_description("Waits.")
            .with_boundaries(vec![0.5, 1.0])
            .build();
        histogram.record(0.25, &[]);
        histogram.record(0.75, &[]);
        histogram.record(9.0, &[]);
        provider.force_flush().unwrap();
        let text = text.0.lock().unwrap().clone();
        for expected in [
            "# TYPE target_info gauge\ntarget_info{service_name=\"reports\"} 1\n",
            "# TYPE a_count_total counter\na_count_total{process_type=\"a\\\"b\\\\c\"} 3\n",
            "# TYPE a_level gauge\na_level -2\n",
            "# HELP a_wait_seconds Waits.\n# TYPE a_wait_seconds histogram\na_wait_seconds_bucket{le=\"0.5\"} 1\n\
             a_wait_seconds_bucket{le=\"1\"} 2\na_wait_seconds_bucket{le=\"+Inf\"} 3\na_wait_seconds_sum 10\na_wait_seconds_count 3\n",
        ] {
            assert!(text.contains(expected), "{expected}\n---\n{text}");
        }
    }
}
