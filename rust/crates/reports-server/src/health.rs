//! `/health/live`, `/health/ready`, and `/health/details`.

use std::{collections::BTreeMap, time::Instant};

use axum::{body::Body, response::Response};
use futures_util::future::join_all;
use http::{HeaderValue, StatusCode, header};
use reports_core::{HealthReport, HealthStatus};
use serde::Serialize;

use crate::{app::App, convert::Milliseconds};

#[derive(Serialize)]
struct Summary {
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    checks: Option<BTreeMap<&'static str, Entry>>,
}

#[derive(Serialize)]
struct Entry {
    status: &'static str,
    description: String,
}

pub(crate) fn live() -> Response {
    respond(HealthStatus::Healthy, None)
}

/// Runs every check. `details` adds their names and descriptions. A draining server is not ready,
/// whatever its checks would say.
pub(crate) async fn ready(app: &App, details: bool) -> Response {
    if app.is_draining() {
        let shutdown = Entry {
            status: HealthStatus::Unhealthy.as_str(),
            description: "The server is shutting down.".into(),
        };
        return respond(
            HealthStatus::Unhealthy,
            details.then(|| BTreeMap::from([("shutdown", shutdown)])),
        );
    }
    let reports = join_all(app.health.iter().map(|check| async {
        let started = Instant::now();
        let report = check.check().await;
        log(check.name(), &report, started);
        (check.name(), report)
    }))
    .await;
    let rank = |status: &HealthStatus| match status {
        HealthStatus::Healthy => 0,
        HealthStatus::Degraded => 1,
        HealthStatus::Unhealthy => 2,
    };
    let worst = reports
        .iter()
        .map(|(_, report)| report.status)
        .max_by_key(rank)
        .unwrap_or(HealthStatus::Healthy);
    let checks = details.then(|| {
        reports
            .into_iter()
            .map(|(name, report)| {
                let entry = Entry {
                    status: report.status.as_str(),
                    description: report.description,
                };
                (name, entry)
            })
            .collect()
    });
    respond(worst, checks)
}

fn log(name: &str, report: &HealthReport, started: Instant) {
    macro_rules! completed {
        ($level:ident) => {
            tracing::$level!(
                target: "Microsoft.Extensions.Diagnostics.HealthChecks.DefaultHealthCheckService",
                event_id = 103,
                "Health check {name} with status {} completed after {}ms with message '{}'",
                report.status.as_str(),
                Milliseconds(started.elapsed()),
                report.description
            )
        };
    }
    match report.status {
        HealthStatus::Healthy => completed!(debug),
        HealthStatus::Degraded => completed!(warn),
        HealthStatus::Unhealthy => completed!(error),
    }
}

fn respond(status: HealthStatus, checks: Option<BTreeMap<&'static str, Entry>>) -> Response {
    let summary = Summary {
        status: status.as_str(),
        checks,
    };
    let body = serde_json::to_vec(&summary).expect("strings always serialize");
    let mut response = Response::new(Body::from(body));
    if status == HealthStatus::Unhealthy {
        *response.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
    }
    let headers = response.headers_mut();
    for (name, value) in [
        (header::CONTENT_TYPE, "application/json; charset=utf-8"),
        (header::CACHE_CONTROL, "no-store, no-cache"),
        (header::PRAGMA, "no-cache"),
        (header::EXPIRES, "Thu, 01 Jan 1970 00:00:00 GMT"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}
