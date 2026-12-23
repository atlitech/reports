//! The settings in `deploy/kubernetes/reports.yaml` start a server, and fit each other and the pod's own.

use std::time::Duration;

use reports_core::{TimeSpan, config::Config};
use reports_engine::EngineOptions;
use reports_server::{Overrides, Server};

const MANIFEST: &str = include_str!("../../../../deploy/kubernetes/reports.yaml");

/// What follows `key:` in the first line of the manifest that starts with it and is no comment.
fn value(key: &str) -> &'static str {
    let mut lines = MANIFEST.lines().map(str::trim_start);
    let found = lines.find_map(|line| line.strip_prefix(key)?.strip_prefix(':'));
    let found = found.unwrap_or_else(|| panic!("the manifest has no {key}"));
    found.trim().trim_matches('"')
}

fn settings() -> Config {
    let mut lines = MANIFEST.lines().map(str::trim_start);
    let mut variables = Vec::new();
    while let Some(line) = lines.next() {
        if let Some(name) = line.strip_prefix("- name: ")
            && name.contains("__")
        {
            let value = lines.next().and_then(|line| line.strip_prefix("value: "));
            let value = value.unwrap_or_else(|| panic!("{name} has no value"));
            variables.push((name.to_owned(), value.trim_matches('"').to_owned()));
        }
    }
    let mut config = reports_server::load(variables, Vec::new()).unwrap();
    config.set("ReportsServer:Authentication:Mode", "None");
    config
}

#[tokio::test]
async fn the_manifest_starts_a_server() {
    Server::build(&settings(), false, Overrides::default()).unwrap();
}

#[test]
fn the_times_in_the_manifest_fit_each_other() {
    let config = settings();
    let engine = EngineOptions::from_config(&config).unwrap();
    let time = |key: &str, default| {
        let time: TimeSpan = config.parse_or(key, TimeSpan::from_secs(default)).unwrap();
        time.limit().unwrap()
    };
    let queue = engine.concurrency.queue_timeout.limit().unwrap();
    let conversion = engine.conversion_timeout.limit().unwrap();
    let request = time("ReportsServer:Limits:RequestTimeout", 90);
    let (drain, shutdown) = (
        time("HostOptions:DrainDelay", 0),
        time("HostOptions:ShutdownTimeout", 80),
    );
    assert!(engine.max_signal_wait.limit().unwrap() < queue);
    assert!(queue < conversion && conversion < request);
    // A conversion that has begun may finish.
    assert!(conversion < shutdown);
    let grace = value("terminationGracePeriodSeconds").parse().unwrap();
    // Otherwise Kubernetes kills the server while it closes the browser or sends its last telemetry.
    assert!(drain + shutdown + reports_server::EXIT_TIMEOUT < Duration::from_secs(grace));
}

#[test]
fn a_caller_may_fill_a_pod_and_chrome_opens_no_port() {
    let config = settings();
    let engine = EngineOptions::from_config(&config).unwrap();
    let transport = config.get("ReportsEngine:Browser:Transport");
    assert_eq!(transport, Some("Pipe"));
    let concurrency = &engine.concurrency;
    let per_caller = "ReportsServer:Limits:MaxConcurrentRequestsPerCaller";
    // The queue has to be what refuses: not every client retries the 429 of this limit.
    let pod = concurrency.max_concurrent_conversions + concurrency.max_queue_length;
    assert!(config.parse::<i32>(per_caller).unwrap().unwrap() > pod);
}
