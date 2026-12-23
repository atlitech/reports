//! Browsers that cannot start, and the engine's lifecycle around them. No Chrome is involved.

use std::time::{Duration, Instant};

use reports_core::{ConversionErrorKind as Kind, HealthStatus, PdfOptions, TimeSpan};
use tokio_util::sync::CancellationToken;
use tracing::Level;

use super::support::{
    Answer, Collector, FakeBrowser, FakeDevTools, LONG, NO_USABLE_SANDBOX, PDF, TestEngine,
    eventually, processes_mentioning,
};
use crate::{
    BrowserOptions, BrowserTransport, EngineOptions, NetworkMode,
    browser::{BrowserProcess, FailureKind},
    error::{EngineError, SANDBOX_REMEDY},
    options::{MemoryLimits, Tuning},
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
    let limits = MemoryLimits::default();
    BrowserProcess::launch(&options, limits, true, &CancellationToken::new()).await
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
    let limits = MemoryLimits::default();
    let error = BrowserProcess::launch(&options, limits, false, &CancellationToken::new())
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
    assert_eq!(failure.kind, FailureKind::Launch);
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
    assert!(status.failed_attempts >= 4 && status.retrying);
    let retries: Vec<_> = telemetry.logs(309)[..4]
        .iter()
        .map(|log| log.name.clone())
        .collect();
    assert_eq!(
        retries,
        [
            "Trying the browser again in 00:00:00.0500000 (attempt 2)",
            "Trying the browser again in 00:00:00.1000000 (attempt 3)",
            "Trying the browser again in 00:00:00.2000000 (attempt 4)",
            "Trying the browser again in 00:00:00.2000000 (attempt 5)",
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
            .ends_with("failed attempt(s); the engine can convert again")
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

#[tokio::test]
async fn only_old_profiles_that_nobody_has_locked_are_left_over() {
    use crate::browser::delete_leftover_profiles;

    let directory = tempfile::Builder::new()
        .prefix("rustexp-engine-")
        .tempdir()
        .unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(60);
    let profiles = ["old", "used", "new"].map(|name| format!("reports-engine-profile-{name}"));
    // The .NET engine's, a renderer's, and somebody else's.
    let others = ["atli-reports-old", "atli-reports-renderer-1", "other"].map(str::to_owned);
    for name in profiles.iter().chain(&others) {
        let path = directory.path().join(name);
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("Local State"), "{}").unwrap();
        if !name.ends_with("new") {
            std::fs::File::open(&path)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
    }
    let file = directory.path().join("reports-engine-profile-file");
    std::fs::write(&file, "").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let left = || {
        let mut left: Vec<_> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| !others.contains(name))
            .collect();
        left.sort();
        left
    };

    let used = std::fs::File::open(directory.path().join(&profiles[1])).unwrap();
    used.lock().unwrap();
    delete_leftover_profiles(directory.path());
    assert_eq!(
        left(),
        ["file", "new", "used"].map(|name| format!("reports-engine-profile-{name}"))
    );
    drop(used);
    // A process that another test starts at this moment has a copy of the lock for as long.
    eventually("the used one is deleted too", || {
        delete_leftover_profiles(directory.path());
        left() == ["file", "new"].map(|name| format!("reports-engine-profile-{name}"))
    })
    .await;
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 5);
}

#[tokio::test]
async fn a_browsers_profile_is_locked_while_it_lives() {
    let fake = FakeBrowser::new("echo 'DevTools listening on ws://127.0.0.1:1/' >&2; sleep 600");
    let process = launch(&fake).await.unwrap();
    let profile = std::fs::File::open(process.profile_directory()).unwrap();
    assert!(profile.try_lock().is_err());
    process.dispose().await;
    drop(process);
    // A process that another test starts at this moment has a copy of the lock for as long.
    eventually("it is unlocked", || profile.try_lock().is_ok()).await;
}

/// A scripted browser and an engine that retries quickly.
async fn quick(
    configure: impl FnOnce(&mut EngineOptions),
) -> (FakeDevTools, FakeBrowser, TestEngine) {
    let browser = FakeDevTools::start().await;
    let script = browser.script();
    let engine = TestEngine::new(|options, tuning| {
        options.browser.executable_path = Some(script.path());
        options.network.mode = NetworkMode::Unrestricted;
        tuning.launch_retry_delay = TimeSpan::from_millis(20);
        tuning.max_launch_retry_delay = TimeSpan::from_millis(50);
        configure(options);
    });
    (browser, script, engine)
}

/// Waits until so many pages have been opened in all.
async fn opens_pages(browser: &FakeDevTools, count: usize) {
    // The last thing a new page is told.
    eventually("the pages are open", || {
        browser.count("Page.createIsolatedWorld") == count
    })
    .await;
}

async fn is_ready(engine: &TestEngine) -> bool {
    engine.health("browser").await.status == HealthStatus::Healthy
}

async fn becomes_ready(engine: &TestEngine, ready: bool) {
    let started = Instant::now();
    while is_ready(engine).await != ready {
        assert!(started.elapsed() < LONG, "it never became {ready}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn an_engine_whose_browser_opens_no_page_is_unready_until_it_does() {
    let (browser, _script, engine) = quick(|_| {}).await;
    engine.pdf("<p>x</p>").await;
    opens_pages(&browser, 2).await;
    browser.on("Target.createTarget", |_| {
        Answer::Error(-32000, "Failed to open a new tab")
    });
    // The one that was prepared.
    engine.pdf("<p>x</p>").await;
    let error = engine
        .convert("<p>x</p>", PdfOptions::default())
        .await
        .unwrap_err();
    assert_eq!(error.kind, Kind::RenderFailed);
    let health = engine.health("browser").await;
    assert_eq!(health.status, HealthStatus::Unhealthy);
    assert!(
        health
            .description
            .starts_with("The browser does not open a page ("),
        "{}",
        health.description
    );
    assert!(health.description.ends_with(
        "; retrying in the background. Target.createTarget failed: Failed to open a new tab (-32000)"
    ));
    // Perhaps another one does.
    eventually("the browser is replaced", || {
        engine.browsers().launches() >= 3
    })
    .await;
    assert!(!is_ready(&engine).await);

    // Nobody asks for a conversion any more.
    browser.release("Target.createTarget");
    becomes_ready(&engine, true).await;
    eventually("the checks end", || !engine.browsers().status().retrying).await;
    let launches = engine.browsers().launches();
    engine.pdf("<p>x</p>").await;
    assert_eq!(engine.browsers().launches(), launches);
    engine.shutdown().await;
}

#[tokio::test]
async fn a_page_that_fails_once_does_not_cost_the_browser() {
    let (browser, _script, engine) = quick(|_| {}).await;
    let mut has_failed = false;
    browser.on("Target.createTarget", move |_| {
        if std::mem::replace(&mut has_failed, true) {
            Answer::Default
        } else {
            Answer::Error(-32000, "Failed to open a new tab")
        }
    });
    engine.browsers().warm_up().await.unwrap();
    becomes_ready(&engine, false).await;
    becomes_ready(&engine, true).await;
    assert_eq!(engine.browsers().launches(), 1);
    engine.shutdown().await;
}

#[tokio::test]
async fn an_engine_whose_first_page_hangs_is_not_ready_for_long() {
    let (browser, _script, engine) = quick(|_| {}).await;
    browser.on("Target.createTarget", |_| Answer::Hold);
    engine.browsers().warm_up().await.unwrap();
    assert!(is_ready(&engine).await);
    becomes_ready(&engine, false).await;
    browser.release("Target.createTarget");
    becomes_ready(&engine, true).await;
    assert_eq!(engine.browsers().launches(), 1);
    engine.shutdown().await;
}

#[tokio::test]
async fn a_page_that_does_not_open_in_a_conversions_time_is_the_browsers_failure() {
    let (browser, _script, engine) = quick(|options| {
        options.browser.command_timeout = TimeSpan::from_millis(400);
        options.conversion_timeout = TimeSpan::from_millis(200);
    })
    .await;
    engine.browsers().warm_up().await.unwrap();
    opens_pages(&browser, 1).await;
    engine.browsers().open_page().await.unwrap().0.close().await;
    browser.on("Target.createTarget", |_| Answer::Hold);
    let error = engine
        .convert("<p>x</p>", PdfOptions::default())
        .await
        .unwrap_err();
    assert_eq!(error.kind, Kind::Timeout);
    becomes_ready(&engine, false).await;
    browser.forget("Target.createTarget");
    becomes_ready(&engine, true).await;
    engine.shutdown().await;
}

#[tokio::test]
async fn a_browser_that_soon_dies_by_itself_is_a_failed_launch() {
    let browser = FakeDevTools::start().await;
    let dying = format!(
        "echo 'DevTools listening on {}' >&2; sleep 0.2; exit 1",
        browser.address()
    );
    let fake = FakeBrowser::new(&dying);
    let engine = engine(&fake, |tuning| {
        tuning.launch_retry_delay = TimeSpan::from_millis(200);
        tuning.max_launch_retry_delay = TimeSpan::from_secs(60);
    });
    engine.start().await;
    // It opens a page each time, but that is not enough.
    opens_pages(&browser, 1).await;
    assert!(is_ready(&engine).await);
    let mut attempts = Vec::new();
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(4) {
        let status = engine.browsers().status();
        if status.failure.is_some() && attempts.last() != Some(&status.failed_attempts) {
            attempts.push(status.failed_attempts);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // After 0.2, 0.4, 0.8, and 1.6 seconds, and what each launch takes.
    assert!(attempts.starts_with(&[1, 2, 3]), "{attempts:?}");
    assert!(fake.profiles().len() <= 5, "{}", fake.profiles().len());

    fake.replace(&dying.replace("sleep 0.2; exit 1", "exec sleep 600"));
    becomes_ready(&engine, true).await;
    engine.shutdown().await;
}

#[tokio::test]
async fn a_conversion_that_ends_before_its_dead_browser_is_noticed_leaves_the_engine_ready() {
    let (_browser, _script, engine) = quick(|_| {}).await;
    let (page, lease) = engine.browsers().open_page().await.unwrap();
    // Nothing else runs until the lease is gone, so the conversion is the first to know.
    engine.browsers().current().unwrap().disconnect();
    drop((page, lease));
    eventually("another browser works", || {
        assert!(engine.browsers().status().failure.is_none());
        engine.browsers().launches() == 2 && !engine.browsers().status().retrying
    })
    .await;
    assert!(is_ready(&engine).await);
    engine.shutdown().await;
}

#[tokio::test]
async fn a_document_that_kills_the_browser_during_a_check_leaves_the_engine_ready() {
    let (browser, _script, engine) = quick(|_| {}).await;
    let (page, lease) = engine.browsers().open_page().await.unwrap();
    browser.on("Target.createTarget", |_| Answer::Hold);
    engine.browsers().check_soon();
    eventually("the check opens a page", || {
        browser.count("Target.createTarget") == 2
    })
    .await;
    browser.forget("Target.createTarget");
    browser.abort();
    drop((page, lease));
    eventually("another browser works", || {
        assert!(engine.browsers().status().failure.is_none());
        engine.browsers().launches() == 2 && !engine.browsers().status().retrying
    })
    .await;
    engine.shutdown().await;
}

#[tokio::test]
async fn a_recycled_browser_that_opens_no_page_says_nothing_about_the_next_one() {
    let (browser, _script, engine) = quick(|options| {
        options.browser.max_conversions_per_process = 1;
        options.browser.command_timeout = TimeSpan::from_millis(600);
    })
    .await;
    let mut first = true;
    browser.on("Target.createTarget", move |_| {
        if std::mem::take(&mut first) {
            Answer::Hold
        } else {
            Answer::Default
        }
    });
    let is_over = std::cell::Cell::new(false);
    let old = async {
        let result = engine.convert("<p>x</p>", PdfOptions::default()).await;
        is_over.set(true);
        result
    };
    let stays_ready = async {
        while !is_over.get() {
            assert!(engine.browsers().status().failure.is_none());
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let (failed, ()) = tokio::join!(old, stays_ready);
    assert_eq!(failed.unwrap_err().kind, Kind::Timeout);
    assert!(engine.browsers().status().failure.is_none());
    engine.shutdown().await;
}

#[tokio::test]
async fn a_new_browser_has_an_idle_time_of_its_own() {
    let (browser, _script, engine) = quick(|options| {
        options.browser.max_conversions_per_process = 2;
        options.browser.idle_timeout = TimeSpan::from_millis(800);
    })
    .await;
    engine.pdf("<p>x</p>").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    // The second conversion is the browser's last, and holds it longer than the next one is watched.
    browser.on("Page.printToPDF", |_| Answer::Hold);
    let next = async {
        eventually("the next browser runs", || {
            let current = engine.browsers().current();
            current.is_some_and(|browser| browser.generation() == 2)
        })
        .await;
        tokio::time::sleep(Duration::from_millis(550)).await;
        assert!(engine.browsers().current().is_some(), "closed too early");
        // Nobody has used it, and it closes all the same.
        eventually("it closes", || engine.browsers().current().is_none()).await;
        browser.release("Page.printToPDF");
    };
    tokio::join!(engine.pdf("<p>x</p>"), next);
    engine.shutdown().await;
}

#[tokio::test]
async fn documents_that_kill_the_browser_leave_the_engine_ready_if_another_one_works() {
    let (browser, script, engine) = quick(|_| {}).await;
    let kill = async |died: usize| {
        browser.on("Page.printToPDF", |_| Answer::Hold);
        let abort = async {
            eventually("it prints", || browser.count("Page.printToPDF") == died).await;
            browser.forget("Page.printToPDF");
            browser.abort();
        };
        let (result, ()) = tokio::join!(engine.convert("<p>x</p>", PdfOptions::default()), abort);
        assert_eq!(result.unwrap_err().kind, Kind::BrowserUnavailable);
    };
    for died in 1..=5 {
        kill(died).await;
        // The next one is there without another conversion.
        eventually("the next browser has opened a page", || {
            assert!(engine.browsers().status().failure.is_none());
            engine.browsers().current().is_some_and(|browser| {
                browser.generation() as usize == died + 1 && browser.pending_commands() == 0
            }) && !engine.browsers().status().retrying
        })
        .await;
    }
    assert_eq!(
        engine.conversions(),
        "0/5 succeeded (0 %) — 5 consecutive failure(s)"
    );
    assert!(is_ready(&engine).await);

    // It is not if none starts any more, which nobody has to ask for either.
    script.replace("echo 'missing library' >&2; exit 127");
    kill(6).await;
    becomes_ready(&engine, false).await;
    let works = browser.script();
    std::fs::copy(works.path(), script.directory().join("new.sh")).unwrap();
    std::fs::rename(script.directory().join("new.sh"), script.path()).unwrap();
    becomes_ready(&engine, true).await;
    engine.shutdown().await;
}
