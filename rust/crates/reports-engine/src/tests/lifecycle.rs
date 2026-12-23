//! Browsers that cannot start, and the engine's lifecycle around them. No Chrome is involved.

use std::time::{Duration, Instant};

use reports_core::{ConversionErrorKind as Kind, HealthStatus, PdfOptions, TimeSpan};
use tokio_util::sync::CancellationToken;
use tracing::Level;

use super::support::{
    Answer, Collector, FakeBrowser, FakeDevTools, NO_USABLE_SANDBOX, PDF, TestEngine, eventually,
    processes_mentioning,
};
use crate::{
    BrowserOptions, BrowserTransport, NetworkMode,
    browser::BrowserProcess,
    error::{EngineError, SANDBOX_REMEDY},
    options::Tuning,
};

const HOUR: TimeSpan = TimeSpan::from_secs(3600);

fn engine(fake: &FakeBrowser, tune: impl FnOnce(&mut Tuning)) -> TestEngine {
    TestEngine::new(|options, tuning| {
        options.browser.executable_path = Some(fake.path());
        options.browser.warm_up_on_startup = true;
        tuning.launch_retry_delay = HOUR;
        tune(tuning);
    })
}

async fn launch(fake: &FakeBrowser) -> Result<BrowserProcess, EngineError> {
    let options = BrowserOptions {
        executable_path: Some(fake.path()),
        transport: BrowserTransport::WebSocket,
        ..BrowserOptions::default()
    };
    BrowserProcess::launch(&options, None, true, &CancellationToken::new()).await
}

fn no_usable_sandbox() -> FakeBrowser {
    FakeBrowser::new(&format!("echo '{NO_USABLE_SANDBOX}' >&2; exit 133"))
}

#[tokio::test]
async fn a_browser_that_never_reports_its_endpoint_is_killed_and_cleaned_up() {
    // The grandchild would outlive a kill that reached only the script.
    let fake = FakeBrowser::new("echo starting; sleep 601 & while true; do sleep 1; done");
    let engine = TestEngine::new(|options, _| {
        options.browser.executable_path = Some(fake.path());
        options.browser.startup_timeout = TimeSpan::from_secs(3);
    });
    let error = engine
        .convert("<p>x</p>", PdfOptions::default())
        .await
        .unwrap_err();
    assert_eq!(error.kind, Kind::BrowserUnavailable);
    assert_eq!(
        error.message,
        "Failed to open a browser page: The browser did not report its DevTools endpoint within 3s. Browser output: starting"
    );
    let profile = &fake.profiles()[0];
    assert!(!profile.exists());
    assert_eq!(processes_mentioning(profile.to_str().unwrap()), [""; 0]);
    engine.shutdown().await;
}

#[tokio::test]
async fn the_whole_process_group_is_killed() {
    let fake = FakeBrowser::new(
        r#"sleep 602 & echo $! > "$(dirname "$0")/child"
           echo 'DevTools listening on ws://127.0.0.1:1/' >&2; wait"#,
    );
    let process = launch(&fake).await.unwrap();
    assert_eq!(process.endpoint(), "ws://127.0.0.1:1/");
    let child = std::fs::read_to_string(fake.directory().join("child")).unwrap();
    let is_running = || {
        let status = std::process::Command::new("kill")
            .args(["-0", child.trim()])
            .stderr(std::process::Stdio::null())
            .status();
        status.unwrap().success()
    };
    assert!(is_running());
    process.dispose().await;
    assert!(process.has_exited());
    assert!(!process.profile_directory().exists());
    eventually("the child is gone", || !is_running()).await;
}

#[tokio::test]
async fn a_browser_dropped_without_disposal_is_still_killed() {
    let fake = FakeBrowser::new(
        "echo 'DevTools listening on ws://127.0.0.1:1/' >&2; while true; do sleep 1; done",
    );
    let process = launch(&fake).await.unwrap();
    let profile = process.profile_directory().to_owned();
    drop(process);
    eventually("it is gone", || {
        !profile.exists() && processes_mentioning(profile.to_str().unwrap()).is_empty()
    })
    .await;
}

#[test]
fn a_disposal_the_runtime_interrupts_is_finished() {
    let fake = FakeBrowser::new(
        "echo 'DevTools listening on ws://127.0.0.1:1/' >&2; while true; do sleep 1; done",
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let process = runtime.block_on(async {
        let process = launch(&fake).await.unwrap();
        assert!(futures_util::poll!(Box::pin(process.dispose())).is_pending());
        process
    });
    drop(runtime);
    let profile = process.profile_directory().to_owned();
    assert!(profile.exists());
    drop(process);
    assert!(!profile.exists());
    // The signal has been sent, but dying takes a moment.
    while !processes_mentioning(profile.to_str().unwrap()).is_empty() {
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[tokio::test]
async fn a_browser_that_exits_at_once_is_reported_with_its_output() {
    let (telemetry, _guard) = Collector::install();
    let fake = FakeBrowser::new("echo 'Missing X server or $DISPLAY' >&2; exit 3");
    let engine = engine(&fake, |_| {});
    let error = engine
        .convert("<p>x</p>", PdfOptions::default())
        .await
        .unwrap_err();
    assert_eq!(error.kind, Kind::BrowserUnavailable);
    let reason = "The browser exited with code 3 before it reported its DevTools endpoint. \
                  Browser output: Missing X server or $DISPLAY";
    assert_eq!(
        error.message,
        format!("Failed to open a browser page: {reason}")
    );
    assert!(!fake.profiles()[0].exists());

    let open = telemetry.span("atli.reports.page.open");
    assert!(open.has_failed());
    let launch = telemetry.span("atli.reports.browser.launch");
    assert_eq!(launch.parent, open.id);
    assert!(launch.has_failed());
    assert_eq!(launch.field("otel.status_description"), reason);
    assert_eq!(
        launch.field("error.type"),
        "Atli.Reports.Engine.Chromium.BrowserUnavailableException"
    );
    let events = telemetry.events_in(&launch);
    let exception = events.iter().find(|event| event.name == "exception");
    assert_eq!(exception.unwrap().field("exception.message"), reason);
    engine.shutdown().await;
}

#[tokio::test]
async fn a_killed_browser_reports_the_exit_code_of_its_signal() {
    let fake = FakeBrowser::new("kill -9 $$");
    let error = launch(&fake).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "The browser exited with code 137 before it reported its DevTools endpoint."
    );
}

#[tokio::test]
async fn an_executable_that_is_missing_or_not_executable_is_reported() {
    let engine = TestEngine::new(|options, _| {
        options.browser.executable_path = Some("/nowhere/chrome".into());
    });
    let expected = "The browser executable '/nowhere/chrome' does not exist.";
    let health = engine.health("browser").await;
    assert_eq!(
        (health.status, health.description.as_str()),
        (HealthStatus::Unhealthy, expected)
    );
    let error = engine
        .convert("<p>x</p>", PdfOptions::default())
        .await
        .unwrap_err();
    assert_eq!(
        error.message,
        format!("Failed to open a browser page: {expected}")
    );
    engine.shutdown().await;

    let fake = FakeBrowser::new("");
    let file = fake.directory().join("arguments.txt");
    std::fs::write(&file, "").unwrap();
    let options = BrowserOptions {
        executable_path: Some(file.clone()),
        ..BrowserOptions::default()
    };
    let error = BrowserProcess::launch(&options, None, false, &CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "The browser process could not be started: An error occurred trying to start process \
             '{}' with working directory '{}'. Permission denied",
            file.display(),
            std::env::current_dir().unwrap().display()
        )
    );
}

#[tokio::test]
async fn a_failed_sandbox_starts_with_the_remedy_and_keeps_the_output() {
    let error = launch(&no_usable_sandbox()).await.unwrap_err();
    let message = error.to_string();
    let EngineError::SandboxUnavailable { detail } = error else {
        panic!("{error}");
    };
    assert_eq!(message, format!("{SANDBOX_REMEDY} {detail}"));
    assert!(
        detail.starts_with(
            "The browser exited with code 133 before it reported its DevTools endpoint."
        )
    );
    assert!(detail.contains("No usable sandbox!"));
}

#[tokio::test]
async fn conversions_and_the_health_check_report_the_remedy_whole() {
    let fake = no_usable_sandbox();
    let engine = engine(&fake, |_| {});
    let error = engine
        .convert("<p>x</p>", PdfOptions::default())
        .await
        .unwrap_err();
    assert_eq!(error.kind, Kind::BrowserUnavailable);
    assert!(error.message.contains(SANDBOX_REMEDY));

    let health = engine.health("browser").await;
    assert_eq!(health.status, HealthStatus::Unhealthy);
    let start = format!(
        "The browser failed to start (1 failed launch(es) in a row); retrying in the background. \
         {SANDBOX_REMEDY} The browser exited with code 133"
    );
    assert!(
        health.description.starts_with(&start),
        "{}",
        health.description
    );
    assert!(health.description.contains("No usable sandbox!"));
    assert_eq!(health.description.matches(SANDBOX_REMEDY).count(), 1);

    // Another failure replaces it.
    fake.replace("echo 'missing library' >&2; exit 127");
    let error = engine
        .convert("<p>x</p>", PdfOptions::default())
        .await
        .unwrap_err();
    assert!(!error.message.contains(SANDBOX_REMEDY));
    let status = engine.browsers().status();
    let failure = status.failure.unwrap();
    assert!(!failure.sandbox_unavailable);
    assert!(failure.reason.contains("exited with code 127"));
    engine.shutdown().await;
    assert_eq!(
        engine.health("browser").await.description,
        "The reports engine is shutting down."
    );
}

#[tokio::test]
async fn a_failed_warm_up_is_retried_with_backoff_until_the_browser_starts() {
    let (telemetry, _guard) = Collector::install();
    let fake = FakeBrowser::new("echo 'missing library' >&2; exit 127");
    let engine = engine(&fake, |tuning| {
        tuning.launch_retry_delay = TimeSpan::from_millis(50);
        tuning.max_launch_retry_delay = TimeSpan::from_millis(200);
    });
    engine.start().await;
    eventually("it keeps retrying", || telemetry.logs(309).len() >= 4).await;

    let status = engine.browsers().status();
    assert!(status.failed_launches >= 4 && status.retrying);
    let retries: Vec<_> = telemetry.logs(309)[..4]
        .iter()
        .map(|log| log.name.clone())
        .collect();
    assert_eq!(
        retries,
        [
            "Retrying the browser launch in 00:00:00.0500000 (attempt 2)",
            "Retrying the browser launch in 00:00:00.1000000 (attempt 3)",
            "Retrying the browser launch in 00:00:00.2000000 (attempt 4)",
            "Retrying the browser launch in 00:00:00.2000000 (attempt 5)",
        ]
    );
    assert_eq!(telemetry.logs(307).len(), 1, "warm-up failed once");
    let failure = &telemetry.logs(301)[0];
    assert_eq!(failure.level, Level::ERROR);
    assert_eq!(failure.name, "Browser 1 failed to start (attempt 1)");
    assert!(failure.field("exception").contains("missing library"));
    for (index, launch) in telemetry.spans("atli.reports.browser.launch")[..4]
        .iter()
        .enumerate()
    {
        assert_eq!(
            launch.field("atli.reports.browser.launch.attempt"),
            (index + 1).to_string()
        );
        assert_eq!(launch.parent, None);
    }

    let browser = FakeDevTools::start().await;
    fake.replace(&format!(
        "echo 'DevTools listening on {}' >&2; exec sleep 600",
        browser.address()
    ));
    eventually("a retry succeeds", || engine.browsers().current().is_some()).await;
    eventually("the loop ends", || !engine.browsers().status().retrying).await;
    assert!(
        telemetry.logs(310)[0]
            .name
            .ends_with("failed launch(es); the engine can convert again")
    );
    let running = engine.browser();
    assert_eq!(
        engine.health("browser").await.description,
        format!(
            "Browser {} is running (process {}).",
            running.generation(),
            running.process_id()
        )
    );
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retries_and_conversions_never_launch_two_browsers_at_once() {
    // mkdir is atomic: a second launch while one is starting finds the directory there.
    let fake = FakeBrowser::new(
        r#"here="$(dirname "$0")"
           mkdir "$here/starting" 2>/dev/null || echo overlap >> "$here/overlaps"
           sleep 0.1
           rmdir "$here/starting"
           exit 3"#,
    );
    let engine = engine(&fake, |tuning| {
        tuning.launch_retry_delay = TimeSpan::from_millis(10);
        tuning.max_launch_retry_delay = TimeSpan::from_millis(10);
    });
    engine.start().await;
    let convert = || async {
        for _ in 0..5 {
            let error = engine.convert("<p>x</p>", PdfOptions::default()).await;
            assert_eq!(error.unwrap_err().kind, Kind::BrowserUnavailable);
        }
    };
    tokio::join!(convert(), convert(), convert());
    assert!(fake.profiles().len() >= 5);
    assert!(!fake.directory().join("overlaps").exists());
    engine.shutdown().await;
}

#[tokio::test]
async fn shutdown_stops_the_retries() {
    let fake = FakeBrowser::new("exit 3");
    let engine = engine(&fake, |tuning| {
        tuning.launch_retry_delay = TimeSpan::from_millis(20);
        tuning.max_launch_retry_delay = TimeSpan::from_millis(20);
    });
    engine.start().await;
    eventually("it retries", || fake.profiles().len() >= 3).await;
    engine.shutdown().await;
    let launches = fake.profiles().len();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fake.profiles().len(), launches);
    assert!(!engine.browsers().status().retrying);
}

#[tokio::test]
async fn shutdown_does_not_wait_out_the_retry_delay() {
    let fake = FakeBrowser::new("exit 3");
    let engine = engine(&fake, |_| {});
    engine.start().await;
    assert!(engine.browsers().status().retrying);
    let started = Instant::now();
    engine.shutdown().await;
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(!engine.browsers().status().retrying);
    assert_eq!(fake.profiles().len(), 1);
}

#[tokio::test]
async fn shutdown_interrupts_a_launch() {
    let fake = FakeBrowser::new("while true; do sleep 1; done");
    let engine = engine(&fake, |_| {});
    let conversion = engine.convert("<p>x</p>", PdfOptions::default());
    let shutdown = async {
        eventually("the browser is starting", || fake.profiles().len() == 1).await;
        let started = Instant::now();
        engine.shutdown().await;
        assert!(started.elapsed() < Duration::from_secs(5));
    };
    let (error, ()) = tokio::join!(conversion, shutdown);
    let error = error.unwrap_err();
    assert_eq!(error.kind, Kind::BrowserUnavailable);
    assert_eq!(
        error.message,
        "Failed to open a browser page: The reports engine is shutting down."
    );
    assert!(!fake.profiles()[0].exists());
    assert!(engine.browsers().status().failure.is_none());
}

#[tokio::test]
async fn shutdown_drains_running_conversions() {
    let (telemetry, _guard) = Collector::install();
    for finishes in [true, false] {
        let browser = FakeDevTools::start().await;
        browser.on("Page.printToPDF", |_| Answer::Hold);
        let script = browser.script();
        let engine = TestEngine::new(|options, _| {
            options.browser.executable_path = Some(script.path());
            options.browser.shutdown_timeout = if finishes {
                TimeSpan::from_secs(30)
            } else {
                TimeSpan::from_millis(200)
            };
            options.network.mode = NetworkMode::Unrestricted;
            options.concurrency.max_concurrent_conversions = 2;
        });
        let conversion = engine.convert("<p>x</p>", PdfOptions::default());
        let shutdown = async {
            browser.received("Page.printToPDF").await;
            // The first caller giving up does not stop the shutdown.
            let mut first = Box::pin(engine.shutdown());
            assert!(futures_util::poll!(&mut first).is_pending());
            drop(first);
            let late = engine.convert("<p>x</p>", PdfOptions::default()).await;
            assert_eq!(late.unwrap_err().kind, Kind::BrowserUnavailable);
            if finishes {
                browser.release("Page.printToPDF");
            }
            engine.shutdown().await;
        };
        let (result, ()) = tokio::join!(conversion, shutdown);
        if finishes {
            assert_eq!(result.unwrap(), PDF);
            assert!(telemetry.logs(306).is_empty());
        } else {
            assert_eq!(result.unwrap_err().kind, Kind::BrowserUnavailable);
            assert_eq!(
                telemetry.logs(306)[0].name,
                "Shutdown stopped waiting for 1 running conversion(s); closing the browser"
            );
        }
        assert!(!script.profiles()[0].exists());
    }
}

#[tokio::test]
async fn an_old_browser_is_replaced_when_a_conversion_starts() {
    let (telemetry, _guard) = Collector::install();
    let browser = FakeDevTools::start().await;
    let script = browser.script();
    let engine = TestEngine::new(|options, _| {
        options.browser.executable_path = Some(script.path());
        options.browser.max_process_lifetime = TimeSpan::from_millis(300);
        options.network.mode = NetworkMode::Unrestricted;
    });
    engine.pdf("<p>x</p>").await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(engine.browsers().launches(), 1);
    engine.pdf("<p>x</p>").await;
    assert_eq!(engine.browsers().launches(), 2);
    assert_eq!(
        telemetry.logs(302)[0].name,
        "Recycling browser 1 because it reached its maximum lifetime"
    );
    engine.shutdown().await;
    assert!(script.profiles().iter().all(|profile| !profile.exists()));
}

#[tokio::test]
async fn an_unused_browser_is_closed_when_idle() {
    let (telemetry, _guard) = Collector::install();
    let browser = FakeDevTools::start().await;
    let script = browser.script();
    let engine = TestEngine::new(|options, _| {
        options.browser.executable_path = Some(script.path());
        options.browser.idle_timeout = TimeSpan::from_millis(400);
        options.network.mode = NetworkMode::Unrestricted;
    });
    // Each conversion starts a new idle period.
    for _ in 0..3 {
        engine.pdf("<p>x</p>").await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(engine.browsers().launches(), 1);
    eventually("it closes", || engine.browsers().current().is_none()).await;
    assert_eq!(
        telemetry.logs(308)[0].name,
        "Closing browser 1: no conversions for 00:00:00.4000000"
    );
    let health = engine.health("browser").await;
    assert_eq!(health.status, HealthStatus::Healthy);
    assert_eq!(
        health.description,
        format!(
            "Not running; the next conversion starts {}.",
            script.path().display()
        )
    );
    engine.pdf("<p>x</p>").await;
    assert_eq!(engine.browsers().launches(), 2);
    engine.shutdown().await;
}

#[test]
fn only_old_profiles_that_nobody_uses_are_left_over() {
    use crate::browser::delete_profiles_except;

    let directory = tempfile::Builder::new()
        .prefix("rustexp-engine-")
        .tempdir()
        .unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(60);
    for name in [
        "atli-reports-old",
        "atli-reports-used",
        "atli-reports-new",
        "other",
    ] {
        let path = directory.path().join(name);
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("Local State"), "{}").unwrap();
        if name != "atli-reports-new" {
            std::fs::File::open(&path)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
    }
    let file = directory.path().join("atli-reports-file");
    std::fs::write(&file, "").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(old)
        .unwrap();

    delete_profiles_except(directory.path(), |name| name == "atli-reports-used");
    let mut left: Vec<_> = std::fs::read_dir(directory.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(
        left,
        [
            "atli-reports-file",
            "atli-reports-new",
            "atli-reports-used",
            "other"
        ]
    );
}
