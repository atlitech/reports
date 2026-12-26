//! Conversions in a scripted browser: their steps, their errors, and above all what is left behind
//! when they are cancelled or dropped.

use std::time::Duration;

use reports_core::{
    ConversionError, ConversionErrorKind as Kind, PageOrientation, PaperSize, PdfOptions, TimeSpan,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::support::{Answer, Collector, FakeBrowser, FakeDevTools, PDF, TestEngine, eventually};
use crate::{BrowserOptions, EngineOptions, NetworkMode};

struct Setup {
    browser: FakeDevTools,
    engine: TestEngine,
    _script: FakeBrowser,
}

impl Setup {
    async fn new(configure: impl FnOnce(&mut EngineOptions)) -> Self {
        let browser = FakeDevTools::start().await;
        let script = browser.script();
        let engine = TestEngine::new(|options, _| {
            options.browser.executable_path = Some(script.path());
            options.network.mode = NetworkMode::Unrestricted;
            configure(options);
        });
        Self {
            browser,
            engine,
            _script: script,
        }
    }

    async fn convert(&self, options: PdfOptions) -> Result<Vec<u8>, ConversionError> {
        self.engine.convert("<p>x</p>", options).await
    }

    /// Waits until every slot and lease is free and only the page prepared for the next conversion
    /// is left in the browser, then checks that the browser still converts.
    async fn assert_clean(&self) {
        eventually("slots and leases are released", || self.engine.is_idle()).await;
        eventually("only the prepared page is left", || {
            self.browser.contexts() == 1
        })
        .await;
        assert_eq!(self.convert(PdfOptions::default()).await.unwrap(), PDF);
        assert_eq!(self.engine.browsers().launches(), 1);
        self.engine.shutdown().await;
    }
}

fn signal(name: &str, timeout: TimeSpan) -> PdfOptions {
    PdfOptions {
        wait_for_signal: Some(name.to_owned()),
        wait_timeout: timeout,
        ..PdfOptions::default()
    }
}

const MINUTE: TimeSpan = TimeSpan::from_secs(60);

const NONE_YET: &str = "No conversions yet.";
const ONE_FAILED: &str = "0/1 succeeded (0 %) — 1 consecutive failure(s)";

#[tokio::test]
async fn invalid_requests_open_no_page() {
    let setup = Setup::new(|_| {}).await;
    for (html, options, message) in [
        ("", PdfOptions::default(), "HTML content is required."),
        (
            " \n\u{a0}",
            PdfOptions::default(),
            "HTML content is required.",
        ),
        (
            "<p>x</p>",
            signal(" ", MINUTE),
            "The signal name must not be blank.",
        ),
        (
            "<p>x</p>",
            signal("ready", TimeSpan::from_secs(-1)),
            "The signal wait timeout must not be negative.",
        ),
    ] {
        let error = setup.engine.convert(html, options).await.unwrap_err();
        assert_eq!(error.kind, Kind::InvalidRequest);
        assert_eq!(error.message, message);
    }
    assert_eq!(setup.engine.browsers().launches(), 0);
    assert_eq!(setup.engine.conversions(), NONE_YET);
}

#[tokio::test]
async fn a_page_loads_before_it_prints() {
    let setup = Setup::new(|_| {}).await;
    assert_eq!(setup.convert(PdfOptions::default()).await.unwrap(), PDF);

    let first = setup
        .browser
        .commands()
        .into_iter()
        .find(|command| command.method == "Page.setDocumentContent")
        .unwrap();
    assert_eq!(first.params["html"], "<p>x</p>");
    let steps: Vec<_> = setup
        .browser
        .commands()
        .into_iter()
        .filter(|command| command.session == first.session)
        .map(|command| command.method)
        .collect();
    assert_eq!(
        steps,
        [
            "Page.enable",
            "Page.createIsolatedWorld",
            "Page.setDocumentContent",
            "Runtime.evaluate",
            "Page.printToPDF",
            "Runtime.evaluate",
            "IO.read",
            "IO.close"
        ]
    );
    assert_eq!(setup.engine.conversions(), "1/1 succeeded (100 %)");
    setup.assert_clean().await;
}

#[tokio::test]
async fn the_signal_is_enabled_before_the_content_is_set() {
    let setup = Setup::new(|_| {}).await;
    let options = signal("pdfReady", MINUTE);
    let (conversion, _chunks) = setup
        .engine
        .begin("<p>x</p>", options, CancellationToken::new());
    let conversion = tokio::spawn(conversion);
    let content = setup.browser.received("Page.setDocumentContent").await;
    for name in ["somebodyElses", "__atliReportsSignal"] {
        assert!(!conversion.is_finished());
        setup.browser.emit(&json!({
            "method": "Runtime.bindingCalled",
            "params": {"name": name, "payload": "ready"},
            "sessionId": content.session
        }));
    }
    assert_eq!(conversion.await.unwrap().unwrap(), PDF.len() as u64);

    let steps: Vec<_> = setup
        .browser
        .commands()
        .into_iter()
        .filter(|command| command.session == content.session)
        .collect();
    let methods: Vec<_> = steps.iter().map(|step| step.method.as_str()).collect();
    assert_eq!(
        methods[..8],
        [
            "Page.enable",
            "Page.createIsolatedWorld",
            "Runtime.enable",
            "Runtime.addBinding",
            "Page.addScriptToEvaluateOnNewDocument",
            "Page.setDocumentContent",
            "Runtime.evaluate",
            "Page.printToPDF"
        ]
    );
    assert_eq!(steps[4].params["runImmediately"], true);
    // What moves is taken to its end, but nothing is drawn or loaded that the document did not wait for.
    let settle = steps[6].params["expression"].as_str().unwrap();
    assert!(settle.contains("(0, false)\n"), "{settle}");
    setup.assert_clean().await;
}

#[tokio::test]
async fn a_signal_that_never_comes_is_a_signal_timeout() {
    let setup = Setup::new(|_| {}).await;
    let error = setup
        .convert(signal("pdfReady", TimeSpan::from_millis(200)))
        .await
        .unwrap_err();
    assert_eq!(error.kind, Kind::SignalTimeout);
    assert_eq!(
        error.message,
        "Timed out waiting for signal 'pdfReady' after 0.2s"
    );
    assert_eq!(setup.engine.conversions(), ONE_FAILED);
    setup.assert_clean().await;
}

#[tokio::test]
async fn nobody_waits_longer_for_a_signal_than_the_engine_allows() {
    let setup = Setup::new(|options| options.max_signal_wait = TimeSpan::from_millis(200)).await;
    for (asked, message) in [
        (MINUTE, "0.2s, the longest this server waits"),
        (TimeSpan::INFINITE, "0.2s, the longest this server waits"),
        (TimeSpan::from_millis(200), "0.2s"),
        (TimeSpan::from_millis(100), "0.1s"),
    ] {
        let error = setup.convert(signal("ready", asked)).await.unwrap_err();
        assert_eq!(error.kind, Kind::SignalTimeout);
        assert_eq!(
            error.message,
            format!("Timed out waiting for signal 'ready' after {message}")
        );
    }
    setup.assert_clean().await;
}

#[tokio::test]
async fn failures_have_the_kind_and_message_clients_know() {
    for (method, answer, kind, message) in [
        (
            "Page.printToPDF",
            Answer::Error(-32000, "Page range syntax error"),
            Kind::RenderFailed,
            "PDF generation failed: Page.printToPDF failed: Page range syntax error (-32000)",
        ),
        (
            "Page.printToPDF",
            Answer::Result(json!({"data": ""})),
            Kind::RenderFailed,
            "PDF generation failed: Page.printToPDF returned no PDF stream.",
        ),
        (
            "Page.printToPDF",
            Answer::Hold,
            Kind::Timeout,
            "PDF generation failed: The browser did not answer Page.printToPDF within 0.5s.",
        ),
        (
            "IO.read",
            Answer::Result(json!({"base64Encoded": true, "data": "?", "eof": true})),
            Kind::RenderFailed,
            "PDF generation failed",
        ),
        (
            "Runtime.evaluate",
            Answer::Error(-32000, "Execution context was destroyed."),
            Kind::RenderFailed,
            "Failed waiting for the page: Runtime.evaluate failed: Execution context was destroyed. (-32000)",
        ),
        (
            "Page.setDocumentContent",
            Answer::Error(-32602, "Invalid parameters"),
            Kind::RenderFailed,
            "Failed to set HTML content: Page.setDocumentContent failed: Invalid parameters (-32602)",
        ),
        (
            "Page.printToPDF",
            Answer::Error(-32602, "scale is outside of [0.1 - 2] range"),
            Kind::InvalidRequest,
            "PDF generation failed: Page.printToPDF failed: scale is outside of [0.1 - 2] range (-32602)",
        ),
        (
            "IO.read",
            Answer::Error(-32602, "Invalid stream handle"),
            Kind::RenderFailed,
            "PDF generation failed: IO.read failed: Invalid stream handle (-32602)",
        ),
    ] {
        let setup = Setup::new(|options| {
            options.browser.command_timeout = TimeSpan::from_millis(500);
        })
        .await;
        setup.browser.on(method, move |_| answer.clone());
        let error = setup.convert(PdfOptions::default()).await.unwrap_err();
        assert_eq!((error.kind, error.message.as_str()), (kind, message));
        let shown = if kind == Kind::InvalidRequest {
            NONE_YET
        } else {
            ONE_FAILED
        };
        assert_eq!(setup.engine.conversions(), shown);
        if method == "Runtime.evaluate" {
            assert_eq!(
                setup.browser.count(method),
                3,
                "each navigation is waited for"
            );
        }
        setup.browser.release(method);
        setup.assert_clean().await;
    }
}

#[tokio::test]
async fn a_navigation_during_the_load_wait_is_waited_for() {
    let setup = Setup::new(|_| {}).await;
    let mut navigations = 2;
    setup.browser.on("Runtime.evaluate", move |_| {
        if navigations == 0 {
            return Answer::Default;
        }
        navigations -= 1;
        Answer::Error(-32000, "Inspected target navigated or closed")
    });
    assert_eq!(setup.convert(PdfOptions::default()).await.unwrap(), PDF);
    // And once more after printing.
    assert_eq!(setup.browser.count("Runtime.evaluate"), 4);
    setup.assert_clean().await;
}

/// Starts a conversion in a page that says nothing by itself of how it loads. Returns the conversion and what
/// sends an event of the page.
async fn silent<'a>(
    setup: &'a Setup,
    html: &str,
) -> (
    tokio::task::JoinHandle<Result<u64, ConversionError>>,
    impl Fn(&str, serde_json::Value) + 'a,
) {
    let browser = &setup.browser;
    browser.on("Page.setDocumentContent", |_| Answer::Result(json!({})));
    let (conversion, chunks) =
        setup
            .engine
            .begin(html, PdfOptions::default(), CancellationToken::new());
    let conversion = tokio::spawn(async move {
        let _chunks = chunks;
        conversion.await
    });
    let session = browser.received("Page.setDocumentContent").await.session;
    let emit = move |event: &str, parameters: serde_json::Value| {
        let method = if event.contains('.') {
            event.to_owned()
        } else {
            format!("Page.{event}")
        };
        browser.emit(&json!({"method": method, "params": parameters, "sessionId": session}));
    };
    (conversion, emit)
}

/// The page's main frame, for the first page of a browser.
fn main_frame(setup: &Setup) -> String {
    let commands = setup.browser.commands();
    let content = commands
        .iter()
        .find(|command| command.method == "Page.setDocumentContent");
    content.unwrap().params["frameId"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn nothing_is_printed_while_something_loads() {
    let setup = Setup::new(|_| {}).await;
    let (conversion, emit) = silent(&setup, "<p>x</p>").await;
    let page = main_frame(&setup);
    let steps = [
        // The blank page's own.
        ("loadEventFired", json!({"timestamp": 1})),
        ("frameStoppedLoading", json!({"frameId": page})),
        ("documentOpened", json!({"frame": {"id": page}})),
        (
            "frameAttached",
            json!({"frameId": "a", "parentFrameId": page}),
        ),
        ("frameStartedLoading", json!({"frameId": "a"})),
        (
            "frameAttached",
            json!({"frameId": "b", "parentFrameId": page}),
        ),
        ("frameStartedLoading", json!({"frameId": "b"})),
        // The load event does not wait for frames that a script adds when it comes.
        ("loadEventFired", json!({"timestamp": 2})),
        ("frameStoppedLoading", json!({"frameId": "a"})),
    ];
    for (event, parameters) in steps {
        emit(event, parameters);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(setup.browser.count("Runtime.evaluate"), 0, "after {event}");
    }
    emit("frameDetached", json!({"frameId": "b", "reason": "remove"}));
    conversion.await.unwrap().unwrap();

    // Only the frame that is left is looked at, in a world of its own.
    let worlds: Vec<_> = setup
        .browser
        .commands()
        .into_iter()
        .filter(|command| command.method == "Page.createIsolatedWorld")
        .map(|command| command.params["frameId"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(worlds[..2], [page, "a".to_owned()]);
    setup.browser.release("Page.setDocumentContent");
    setup.assert_clean().await;
}

#[tokio::test]
async fn a_navigation_that_ends_without_a_document_is_an_end_too() {
    let setup = Setup::new(|_| {}).await;
    let (conversion, emit) = silent(&setup, "<script>location = 'a.zip'</script>").await;
    let page = main_frame(&setup);
    emit("documentOpened", json!({"frame": {"id": page}}));
    emit("frameStartedLoading", json!({"frameId": page}));
    emit("frameStoppedLoading", json!({"frameId": page}));
    conversion.await.unwrap().unwrap();
    setup.browser.release("Page.setDocumentContent");
    setup.assert_clean().await;
}

#[tokio::test]
async fn a_document_that_does_not_finish_loading_is_a_timeout() {
    let setup = Setup::new(|options| {
        options.browser.command_timeout = TimeSpan::from_millis(300);
    })
    .await;
    let (conversion, emit) = silent(&setup, "<p>x</p>").await;
    emit("documentOpened", json!({"frame": {"id": "page"}}));
    let error = conversion.await.unwrap().unwrap_err();
    assert_eq!(error.kind, Kind::Timeout);
    assert_eq!(
        error.message,
        "Failed waiting for the page: The document did not finish loading within 0.3s."
    );
    assert_eq!(setup.engine.conversions(), ONE_FAILED);
    setup.browser.release("Page.setDocumentContent");
    setup.assert_clean().await;
}

/// Without networking nothing can arrive late, so a load event that never comes is given up.
#[tokio::test]
async fn a_page_that_has_fallen_silent_is_printed_and_one_that_works_is_waited_for() {
    let setup = Setup::new(|options| options.network.mode = NetworkMode::Disabled).await;
    let (conversion, emit) = silent(&setup, "<script>1</script>").await;
    emit("documentOpened", json!({"frame": {"id": "page"}}));
    let request = json!({"requestId": "1", "request": {"url": "data:,x"}, "frameId": "page"});
    emit("Network.requestWillBeSent", request);
    let frame = json!({"frameId": "a"});
    for _ in 0..2 {
        emit("frameStartedLoading", frame.clone());
        tokio::time::sleep(Duration::from_millis(1100)).await;
        emit("frameStoppedLoading", frame.clone());
    }
    // An image that takes its time.
    tokio::time::sleep(Duration::from_millis(2300)).await;
    assert_eq!(setup.browser.count("Runtime.evaluate"), 0);

    // Now everything has arrived, but the page is too busy to say so, and something happens meanwhile.
    setup.browser.on("Runtime.evaluate", |_| Answer::Hold);
    emit("Network.loadingFinished", json!({"requestId": "1"}));
    let question = setup.browser.received("Runtime.evaluate").await;
    let question = question.params["expression"].as_str().unwrap();
    assert!(question.starts_with("0\n"), "{question}");
    emit("frameStartedLoading", frame.clone());
    emit("frameStoppedLoading", frame);
    tokio::time::sleep(Duration::from_millis(100)).await;
    setup.browser.release("Runtime.evaluate");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(setup.browser.count("Runtime.evaluate"), 1);
    conversion.await.unwrap().unwrap();
    setup.browser.release("Page.setDocumentContent");
    setup.assert_clean().await;
}

#[tokio::test]
async fn a_frame_that_loads_for_ever_does_not_hold_up_the_print() {
    let setup = Setup::new(|options| options.network.mode = NetworkMode::Disabled).await;
    let (conversion, emit) = silent(&setup, "<script>1</script>").await;
    emit("documentOpened", json!({"frame": {"id": "page"}}));
    let reload = async {
        loop {
            for event in ["frameStartedNavigating", "frameStartedLoading"] {
                emit(event, json!({"frameId": "a"}));
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    };
    tokio::select! {
        result = conversion => drop(result.unwrap().unwrap()),
        () = reload => {}
    }
    setup.browser.release("Page.setDocumentContent");
    setup.assert_clean().await;
}

/// What a static document loads is not known, and nothing can keep its load event from coming.
#[tokio::test]
async fn a_static_document_is_never_given_up() {
    let setup = Setup::new(|options| {
        options.network.mode = NetworkMode::Disabled;
        options.browser.command_timeout = TimeSpan::from_secs(3);
    })
    .await;
    let (conversion, emit) = silent(&setup, "<p>x</p>").await;
    emit("documentOpened", json!({"frame": {"id": "page"}}));
    assert_eq!(
        conversion.await.unwrap().unwrap_err().message,
        "Failed waiting for the page: The document did not finish loading within 3s."
    );
    setup.browser.release("Page.setDocumentContent");
    setup.assert_clean().await;
}

/// A page that removes an image cancels its request, which the browser then no longer knows.
#[tokio::test]
async fn a_request_that_the_page_has_given_up_is_no_violation() {
    for (message, denied) in [
        ("Invalid InterceptionId.", false),
        ("Invalid headers", true),
    ] {
        let setup = Setup::new(|options| options.network.mode = NetworkMode::Disabled).await;
        let (conversion, emit) = silent(&setup, "<script>1</script>").await;
        setup.browser.on("Fetch.continueRequest", move |_| {
            Answer::Error(-32602, message)
        });
        emit(
            "Fetch.requestPaused",
            json!({
                "requestId": "1", "request": {"url": "data:,x", "method": "GET"}, "resourceType": "Image"
            }),
        );
        setup.browser.received("Fetch.continueRequest").await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        emit("documentOpened", json!({"frame": {"id": "page"}}));
        emit("loadEventFired", json!({"timestamp": 1}));
        let result = conversion.await.unwrap();
        assert_eq!(
            result.err().map(|error| error.kind),
            denied.then_some(Kind::PolicyDenied)
        );
        setup.browser.release("Fetch.continueRequest");
        setup.browser.release("Page.setDocumentContent");
        setup.assert_clean().await;
    }
}

/// The page is closed in the background, which holds the slot for as long as it takes.
#[tokio::test]
async fn a_conversion_that_runs_out_of_time_does_not_wait_for_a_browser_that_hangs() {
    let setup = Setup::new(|options| {
        options.conversion_timeout = TimeSpan::from_millis(300);
        options.browser.command_timeout = TimeSpan::from_secs(4);
    })
    .await;
    setup.engine.browsers().warm_up().await.unwrap();
    for method in [
        "Page.printToPDF",
        "Target.disposeBrowserContext",
        "Browser.getVersion",
    ] {
        setup.browser.on(method, |_| Answer::Hold);
    }
    let started = std::time::Instant::now();
    let error = setup.convert(PdfOptions::default()).await.unwrap_err();
    assert_eq!(error.kind, Kind::Timeout);
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(setup.engine.limiter().active(), 1);
    for method in [
        "Page.printToPDF",
        "Browser.getVersion",
        "Target.disposeBrowserContext",
    ] {
        setup.browser.release(method);
    }
    setup.assert_clean().await;
}

#[tokio::test]
async fn a_prepared_page_that_has_crashed_is_replaced() {
    let setup = Setup::new(|_| {}).await;
    setup.engine.browsers().warm_up().await.unwrap();
    let prepared = setup.browser.received("Page.createIsolatedWorld").await;
    eventually("it is ready", || {
        setup.engine.browser().pending_commands() == 0
    })
    .await;
    setup.browser.emit(&json!({
        "method": "Inspector.targetCrashed", "params": {}, "sessionId": prepared.session
    }));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(setup.convert(PdfOptions::default()).await.unwrap(), PDF);
    setup.assert_clean().await;
}

/// The first request of a pod often comes while the browser is still being checked.
#[tokio::test]
async fn a_conversion_takes_the_page_that_a_check_opens() {
    let setup = Setup::new(|_| {}).await;
    setup.browser.on("Page.printToPDF", |_| Answer::Hold);
    setup.engine.browsers().warm_up().await.unwrap();
    setup.browser.received("Target.createBrowserContext").await;
    let (conversion, _chunks) =
        setup
            .engine
            .begin("<p>x</p>", PdfOptions::default(), CancellationToken::new());
    let conversion = tokio::spawn(conversion);
    setup.browser.received("Page.printToPDF").await;
    assert_eq!(setup.browser.count("Target.createBrowserContext"), 1);
    setup.browser.release("Page.printToPDF");
    conversion.await.unwrap().unwrap();
    setup.assert_clean().await;
}

#[tokio::test]
async fn a_browser_that_hangs_while_a_document_loads_is_replaced() {
    let setup = Setup::new(|options| {
        options.browser.command_timeout = TimeSpan::from_millis(300);
    })
    .await;
    let (conversion, _emit) = silent(&setup, "<p>x</p>").await;
    setup.browser.on("Browser.getVersion", |_| Answer::Hold);
    let error = conversion.await.unwrap().unwrap_err();
    assert_eq!(error.kind, Kind::BrowserUnavailable);
    assert_eq!(
        error.message,
        "Failed waiting for the page: The browser stopped answering."
    );
    setup.browser.forget("Browser.getVersion");
    setup.browser.release("Page.setDocumentContent");
    assert_eq!(setup.convert(PdfOptions::default()).await.unwrap(), PDF);
    assert_eq!(setup.engine.browsers().launches(), 2);
    setup.engine.shutdown().await;
}

#[tokio::test]
async fn whatever_an_animation_starts_when_it_ends_is_ended_too_but_not_for_ever() {
    // How often the page says that it has ended something, and how often it is asked then.
    for (endings, asked) in [(0, 1), (1, 2), (3, 4), (usize::MAX, 11)] {
        let setup = Setup::new(|_| {}).await;
        let mut left = endings;
        setup.browser.on("Runtime.evaluate", move |_| {
            let ended = left > 0;
            left = left.saturating_sub(1);
            Answer::Result(json!({"result": {"type": "boolean", "value": ended}}))
        });
        let html = "<script>1</script>";
        setup
            .engine
            .convert(html, PdfOptions::default())
            .await
            .unwrap();
        let scripts: Vec<_> = setup
            .browser
            .commands()
            .into_iter()
            .filter(|command| command.method == "Runtime.evaluate")
            .map(|command| command.params["expression"].as_str().unwrap().to_owned())
            .collect();
        // The last one is asked after printing.
        assert_eq!(scripts.len(), asked + 1);
        for script in &scripts[..asked] {
            assert!(script.contains("(2, true)\n"), "{script}");
        }
        setup.browser.release("Runtime.evaluate");
        setup.assert_clean().await;
    }
}

#[tokio::test]
async fn an_error_in_the_engines_own_script_is_a_defect() {
    let setup = Setup::new(|_| {}).await;
    setup.browser.on("Runtime.evaluate", |_| {
        Answer::Result(json!({"exceptionDetails": {
            "text": "Uncaught", "exception": {"description": "TypeError: broken"}
        }}))
    });
    let error = setup.convert(PdfOptions::default()).await.unwrap_err();
    assert_eq!(error.kind, Kind::RenderFailed);
    assert_eq!(error.message, "Failed waiting for the page");
    setup.browser.release("Runtime.evaluate");
    setup.assert_clean().await;
}

#[tokio::test]
async fn a_request_reported_after_the_pdf_still_denies_the_conversion() {
    let setup = Setup::new(|options| options.network.mode = NetworkMode::Disabled).await;
    let mut asked = 0;
    setup.browser.on("Runtime.evaluate", move |_| {
        asked += 1;
        if asked == 1 {
            Answer::Default
        } else {
            Answer::Hold
        }
    });
    let (conversion, mut chunks) =
        setup
            .engine
            .begin("<p>x</p>", PdfOptions::default(), CancellationToken::new());
    let conversion = tokio::spawn(conversion);
    let read = setup.browser.received("IO.read").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(chunks.try_recv().is_err(), "the page has not answered yet");
    setup.browser.emit(&json!({
        "method": "Fetch.requestPaused",
        "params": {
            "requestId": "late",
            "request": {"url": "https://example.com/", "method": "GET", "headers": {}},
            "resourceType": "Fetch"
        },
        "sessionId": read.session
    }));
    assert_eq!(
        conversion.await.unwrap().unwrap_err().kind,
        Kind::PolicyDenied
    );
    assert!(chunks.recv().await.is_none(), "nothing was sent");
    setup.browser.release("Runtime.evaluate");
    setup.assert_clean().await;
}

#[tokio::test]
async fn a_crashed_page_fails_at_once() {
    let setup = Setup::new(|options| options.browser.max_process_memory = Some(0)).await;
    setup.browser.on("Page.printToPDF", |_| Answer::Hold);
    let (conversion, _chunks) =
        setup
            .engine
            .begin("<p>x</p>", PdfOptions::default(), CancellationToken::new());
    let conversion = tokio::spawn(conversion);
    let print = setup.browser.received("Page.printToPDF").await;
    setup.browser.emit(&json!({
        "method": "Inspector.targetCrashed", "params": {}, "sessionId": print.session
    }));
    let error = conversion.await.unwrap().unwrap_err();
    assert_eq!(error.kind, Kind::RenderFailed);
    assert_eq!(
        error.message,
        "PDF generation failed: The page crashed or was closed while it was rendering."
    );
    setup.browser.release("Page.printToPDF");
    setup.assert_clean().await;
}

#[tokio::test]
async fn a_lost_connection_fails_the_conversion_and_the_next_one_gets_a_new_browser() {
    let setup = Setup::new(|_| {}).await;
    setup.browser.on("Page.printToPDF", |_| Answer::Hold);
    let (conversion, _chunks) =
        setup
            .engine
            .begin("<p>x</p>", PdfOptions::default(), CancellationToken::new());
    let conversion = tokio::spawn(conversion);
    setup.browser.received("Page.printToPDF").await;
    setup.browser.abort();
    let error = conversion.await.unwrap().unwrap_err();
    assert_eq!(error.kind, Kind::BrowserUnavailable);
    assert_eq!(
        error.message,
        "PDF generation failed: The DevTools connection to the browser was lost."
    );
    setup.browser.release("Page.printToPDF");
    assert_eq!(setup.convert(PdfOptions::default()).await.unwrap(), PDF);
    assert_eq!(setup.engine.browsers().launches(), 2);
    eventually("everything is released", || setup.engine.is_idle()).await;
    setup.engine.shutdown().await;
}

#[tokio::test]
async fn a_browser_that_dies_before_the_page_opens_is_replaced_once() {
    let setup = Setup::new(|_| {}).await;
    setup.browser.on("Target.createTarget", |_| Answer::Hold);
    let kill = async {
        setup.browser.received("Target.createTarget").await;
        setup.browser.forget("Target.createTarget");
        setup.browser.abort();
    };
    let (pdf, ()) = tokio::join!(setup.convert(PdfOptions::default()), kill);
    assert_eq!(pdf.unwrap(), PDF);
    assert_eq!(setup.engine.browsers().launches(), 2);
    setup.engine.shutdown().await;
}

#[tokio::test]
async fn a_page_that_could_not_be_prepared_is_opened_again() {
    let setup = Setup::new(|_| {}).await;
    let mut targets = 0;
    setup.browser.on("Target.createTarget", move |_| {
        targets += 1;
        // The second one is the page prepared for the second conversion.
        if targets == 2 {
            Answer::Error(-32000, "Failed to open a new tab")
        } else {
            Answer::Default
        }
    });
    for _ in 0..2 {
        assert_eq!(setup.convert(PdfOptions::default()).await.unwrap(), PDF);
    }
    setup.assert_clean().await;
}

#[tokio::test]
async fn a_long_pdf_is_read_one_chunk_ahead() {
    let setup = Setup::new(|_| {}).await;
    let mut reads = 0;
    setup.browser.on("IO.read", move |_| {
        reads += 1;
        Answer::Result(json!({
            "base64Encoded": true,
            "data": base64_simd::STANDARD.encode_to_string([reads; 1000]),
            "eof": reads == 6
        }))
    });
    let (conversion, mut chunks) =
        setup
            .engine
            .begin("<p>x</p>", PdfOptions::default(), CancellationToken::new());
    let conversion = tokio::spawn(conversion);
    // The channel holds one chunk, the conversion waits to send the second, and the third is read
    // ahead. Nothing more is requested until the client reads.
    eventually("reads stop", || setup.browser.count("IO.read") == 3).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(setup.browser.count("IO.read"), 3);
    assert_eq!(
        setup.browser.received("IO.read").await.params["size"],
        1024 * 1024
    );

    let mut pdf = Vec::new();
    while let Some(chunk) = chunks.recv().await {
        pdf.extend_from_slice(&chunk);
    }
    let expected: Vec<u8> = (1..=6).flat_map(|read| [read; 1000]).collect();
    assert_eq!(pdf, expected);
    assert_eq!(conversion.await.unwrap().unwrap(), 6000);
    assert_eq!(setup.browser.count("IO.close"), 1);
    setup.engine.shutdown().await;
}

#[tokio::test]
async fn a_full_queue_is_busy_and_does_not_count_as_a_failure() {
    let setup = Setup::new(|options| {
        options.concurrency.max_concurrent_conversions = 1;
        options.concurrency.max_queue_length = 0;
    })
    .await;
    setup.browser.on("Page.printToPDF", |_| Answer::Hold);
    let first = setup.convert(PdfOptions::default());
    let second = async {
        setup.browser.received("Page.printToPDF").await;
        let error = setup.convert(PdfOptions::default()).await.unwrap_err();
        setup.browser.release("Page.printToPDF");
        error
    };
    let (first, second) = tokio::join!(first, second);
    assert_eq!(first.unwrap(), PDF);
    assert_eq!(second.kind, Kind::Busy);
    assert_eq!(
        second.message,
        "The engine is busy: 1 conversions are running and 0 are waiting, the most allowed."
    );
    assert_eq!(setup.engine.conversions(), "1/1 succeeded (100 %)");
    setup.assert_clean().await;
}

#[tokio::test]
async fn the_conversion_timeout_covers_printing_and_the_wait_for_a_turn() {
    let (telemetry, _guard) = Collector::install();
    let setup = Setup::new(|options| {
        options.concurrency.max_concurrent_conversions = 1;
        options.conversion_timeout = TimeSpan::from_secs(2);
    })
    .await;
    setup.engine.browsers().warm_up().await.unwrap();
    setup.browser.on("Page.printToPDF", |_| Answer::Hold);
    let (printing, queued) = tokio::join!(
        setup.convert(PdfOptions::default()),
        setup.convert(PdfOptions::default())
    );
    for error in [printing.unwrap_err(), queued.unwrap_err()] {
        assert_eq!(error.kind, Kind::Timeout);
        assert_eq!(
            error.message,
            "The conversion did not finish within the conversion timeout of 2s."
        );
    }
    assert_eq!(
        setup.engine.conversions(),
        "0/2 succeeded (0 %) — 2 consecutive failure(s)"
    );
    // The stage shows as cancelled, and .NET logs nothing for it either.
    let print = telemetry.span("atli.reports.pdf.print");
    assert_eq!(
        print.field("otel.status_description"),
        "The conversion was canceled."
    );
    assert!(telemetry.span("atli.reports.queue.wait").has_failed());
    assert!(telemetry.logs(900).is_empty());
    setup.browser.release("Page.printToPDF");
    setup.assert_clean().await;
}

#[tokio::test]
async fn a_cancelled_token_opens_no_page() {
    let setup = Setup::new(|_| {}).await;
    let cancel = CancellationToken::new();
    cancel.cancel();
    let error = setup
        .engine
        .convert_until("<p>x</p>", PdfOptions::default(), cancel)
        .await
        .unwrap_err();
    assert_eq!(error.kind, Kind::Canceled);
    assert_eq!(setup.engine.browsers().launches(), 0);
}

/// How a conversion ends early.
#[derive(Debug, Clone, Copy, PartialEq)]
enum End {
    Cancel,
    DropFuture,
    CloseSink,
}

/// Every command a conversion waits for, in order. The first three open the page.
const STEPS: [&str; 9] = [
    "Target.createBrowserContext",
    "Target.createTarget",
    "Target.attachToTarget",
    "Page.addScriptToEvaluateOnNewDocument",
    "Page.setDocumentContent",
    "Runtime.evaluate",
    "Page.printToPDF",
    "IO.read",
    "Target.disposeBrowserContext",
];

#[tokio::test]
async fn a_conversion_can_end_early_at_every_step_without_leaving_anything_behind() {
    for end in [End::Cancel, End::DropFuture, End::CloseSink] {
        for step in STEPS {
            let setup = Setup::new(|_| {}).await;
            setup.browser.on(step, |_| Answer::Hold);
            let options = if step == "Page.addScriptToEvaluateOnNewDocument" {
                signal("ready", MINUTE)
            } else {
                PdfOptions::default()
            };
            let cancel = CancellationToken::new();
            let (conversion, chunks) = setup.engine.begin("<p>x</p>", options, cancel.clone());
            let mut conversion = Box::pin(conversion);
            let mut chunks = Some(chunks);
            tokio::select! {
                result = &mut conversion => panic!("{end:?} at {step}: {result:?}"),
                _ = setup.browser.received(step) => {}
            }

            match end {
                End::Cancel => cancel.cancel(),
                End::DropFuture => {}
                End::CloseSink => drop(chunks.take()),
            }
            if end == End::DropFuture {
                drop(conversion);
                // While the browser still has its page, the conversion still counts. A page that is
                // only being opened disposes of itself once it is there.
                let has_page = usize::from(
                    !step.starts_with("Target.") || step.ends_with("disposeBrowserContext"),
                );
                assert_eq!(setup.engine.limiter().active(), has_page, "{step}");
                setup.browser.release(step);
            } else {
                // Gives up at once, but returns only when the page is gone.
                let release = async {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    setup.browser.release(step);
                };
                let (result, ()) = tokio::join!(conversion, release);
                if step == "Target.disposeBrowserContext" {
                    assert_eq!(result.unwrap(), PDF.len() as u64, "it was done already");
                } else {
                    let error = result.unwrap_err();
                    assert_eq!(error.kind, Kind::Canceled, "{end:?} at {step}");
                    assert_eq!(error.message, "The conversion was canceled.");
                    assert_eq!(setup.engine.conversions(), NONE_YET);
                }
            }
            if step == "IO.read" {
                eventually("the stream is closed", || {
                    setup.browser.count("IO.close") == 1
                })
                .await;
            }
            setup.assert_clean().await;
        }
    }
}

#[tokio::test]
async fn a_conversion_can_end_early_while_its_client_does_not_read() {
    for end in [End::Cancel, End::DropFuture, End::CloseSink] {
        let setup = Setup::new(|_| {}).await;
        setup.browser.on("IO.read", |_| {
            Answer::Result(json!({"base64Encoded": true, "data": "AAAA", "eof": false}))
        });
        let cancel = CancellationToken::new();
        let (conversion, chunks) =
            setup
                .engine
                .begin("<p>x</p>", PdfOptions::default(), cancel.clone());
        let mut conversion = Box::pin(conversion);
        tokio::select! {
            result = &mut conversion => panic!("{result:?}"),
            () = eventually("reads stop", || setup.browser.count("IO.read") == 3) => {}
        }
        match end {
            End::Cancel => cancel.cancel(),
            End::DropFuture => {}
            End::CloseSink => drop(chunks),
        }
        if end == End::DropFuture {
            drop(conversion);
        } else {
            assert_eq!(conversion.await.unwrap_err().kind, Kind::Canceled);
        }
        eventually("the stream is closed", || {
            setup.browser.count("IO.close") == 1
        })
        .await;
        setup.browser.release("IO.read");
        setup.assert_clean().await;
    }
}

#[tokio::test]
async fn a_conversion_can_be_dropped_while_its_document_is_half_sent() {
    let setup = Setup::new(|_| {}).await;
    assert_eq!(setup.convert(PdfOptions::default()).await.unwrap(), PDF);
    eventually("the next page is prepared", || {
        setup.browser.contexts() == 1 && setup.engine.browser().pending_commands() == 0
    })
    .await;

    setup.browser.pause_reading();
    let html = "<p>\"é\"</p>\n".repeat(1024 * 1024);
    let (conversion, _chunks) =
        setup
            .engine
            .begin(&html, PdfOptions::default(), CancellationToken::new());
    assert!(
        tokio::time::timeout(Duration::from_millis(500), conversion)
            .await
            .is_err()
    );
    assert_eq!(setup.engine.limiter().active(), 1);

    setup.browser.resume_reading();
    let content = setup.browser.received("Page.setDocumentContent").await;
    eventually("the whole document arrives", || {
        setup.browser.count("Page.setDocumentContent") == 2
    })
    .await;
    assert_ne!(content.params["html"], "");
    assert!(
        setup
            .browser
            .commands()
            .iter()
            .any(|command| command.params["html"] == html)
    );
    setup.assert_clean().await;
}

#[tokio::test]
async fn a_queued_conversion_can_end_early() {
    for end in [End::Cancel, End::DropFuture, End::CloseSink] {
        let setup = Setup::new(|options| {
            options.concurrency.max_concurrent_conversions = 1;
        })
        .await;
        setup.browser.on("Page.printToPDF", |_| Answer::Hold);
        let (running, _running_chunks) =
            setup
                .engine
                .begin("<p>x</p>", PdfOptions::default(), CancellationToken::new());
        let running = tokio::spawn(running);
        setup.browser.received("Page.printToPDF").await;

        let cancel = CancellationToken::new();
        let (queued, chunks) =
            setup
                .engine
                .begin("<p>x</p>", PdfOptions::default(), cancel.clone());
        let mut queued = Box::pin(queued);
        tokio::select! {
            result = &mut queued => panic!("{result:?}"),
            () = eventually("it is queued", || setup.engine.limiter().queued() == 1) => {}
        }
        match end {
            End::Cancel => cancel.cancel(),
            End::DropFuture => {}
            End::CloseSink => drop(chunks),
        }
        if end == End::DropFuture {
            drop(queued);
        } else {
            assert_eq!(queued.await.unwrap_err().kind, Kind::Canceled);
        }
        assert_eq!(setup.engine.limiter().queued(), 0);
        assert_eq!(setup.engine.limiter().active(), 1);
        setup.browser.release("Page.printToPDF");
        assert!(running.await.unwrap().is_ok());
        setup.assert_clean().await;
    }
}

#[tokio::test]
async fn a_future_that_is_never_polled_does_nothing() {
    let setup = Setup::new(|_| {}).await;
    drop(
        setup
            .engine
            .begin("<p>x</p>", PdfOptions::default(), CancellationToken::new()),
    );
    assert!(setup.engine.is_idle());
    assert_eq!(setup.engine.browsers().launches(), 0);
}

#[tokio::test]
async fn options_reach_the_browser() {
    let setup = Setup::new(|_| {}).await;
    let options = PdfOptions {
        paper_size: PaperSize::A4,
        orientation: PageOrientation::Landscape,
        page_ranges: Some("1-2".to_owned()),
        ..PdfOptions::default()
    };
    setup.convert(options).await.unwrap();
    let print = setup.browser.received("Page.printToPDF").await;
    assert_eq!(print.params["paperWidth"], 8.27);
    assert_eq!(print.params["landscape"], true);
    assert_eq!(print.params["pageRanges"], "1-2");
    setup.engine.shutdown().await;
}

#[tokio::test]
async fn a_restricted_page_gets_a_proxy_and_judges_every_request() {
    let setup = Setup::new(|options| options.network.mode = NetworkMode::Disabled).await;
    setup.browser.on("Runtime.evaluate", |_| Answer::Hold);
    let (conversion, _chunks) =
        setup
            .engine
            .begin("<p>x</p>", PdfOptions::default(), CancellationToken::new());
    let conversion = tokio::spawn(conversion);
    let evaluate = setup.browser.received("Runtime.evaluate").await;
    let context = &setup.browser.commands()[0];
    assert_eq!(context.params["proxyBypassList"], "<-loopback>");
    let proxy = context.params["proxyServer"].as_str().unwrap();
    assert!(proxy.starts_with("http://127.0.0.1:"));
    for method in ["Page.enable", "Network.enable", "Fetch.enable"] {
        assert!(setup.browser.count(method) >= 1, "{method}");
    }

    let paused = |id: &str, url: &str| {
        json!({
            "method": "Fetch.requestPaused",
            "params": {
                "requestId": id,
                "request": {"url": url, "method": "GET", "headers": {}},
                "resourceType": "Image"
            },
            "sessionId": evaluate.session
        })
    };
    setup
        .browser
        .emit(&paused("inline", "data:image/png;base64,AAAA"));
    let resumed = setup.browser.received("Fetch.continueRequest").await;
    assert_eq!(resumed.params["requestId"], "inline");
    assert!(!conversion.is_finished());

    setup
        .browser
        .emit(&paused("external", "https://example.com/secret-token.png"));
    let error = conversion.await.unwrap().unwrap_err();
    assert_eq!(error.kind, Kind::PolicyDenied);
    assert_eq!(
        error.message,
        "The document requested an external resource or navigation denied by the rendering network policy."
    );
    assert_eq!(setup.engine.conversions(), NONE_YET);
    setup.browser.release("Runtime.evaluate");
    setup.assert_clean().await;
}

/// Whatever a document asks for, its requests cannot fill the memory while the browser answers none.
#[tokio::test]
async fn requests_under_way_have_a_limit() {
    const LIMIT: usize = 10_000;
    let setup = Setup::new(|options| options.network.mode = NetworkMode::Disabled).await;
    setup.browser.on("Fetch.continueRequest", |_| Answer::Hold);
    let (conversion, _chunks) = setup.engine.begin(
        "<p>x</p>",
        signal("ready", MINUTE),
        CancellationToken::new(),
    );
    let conversion = tokio::spawn(conversion);
    let page = setup.browser.received("Page.setDocumentContent").await;
    let ask = |id: usize| {
        setup.browser.emit(&json!({
            "method": "Fetch.requestPaused",
            "params": {
                "requestId": id.to_string(),
                "request": {"url": "data:,x", "method": "GET", "headers": {}},
                "resourceType": "Image"
            },
            "sessionId": page.session
        }));
    };
    (0..LIMIT).for_each(ask);
    eventually("the browser has every answer", || {
        setup.browser.count("Fetch.continueRequest") == LIMIT
    })
    .await;
    assert!(!conversion.is_finished());

    ask(LIMIT);
    let error = conversion.await.unwrap().unwrap_err();
    assert_eq!(error.kind, Kind::PolicyDenied);
    assert_eq!(
        error.message,
        "The document has more than 10000 requests under way at once."
    );
    setup.assert_clean().await;
}

#[tokio::test]
async fn a_connection_to_the_proxy_denies_the_conversion() {
    let setup = Setup::new(|options| options.network.mode = NetworkMode::Disabled).await;
    let (conversion, _chunks) = setup.engine.begin(
        "<p>x</p>",
        signal("ready", MINUTE),
        CancellationToken::new(),
    );
    let conversion = tokio::spawn(conversion);
    setup.browser.received("Page.setDocumentContent").await;
    let context = &setup.browser.commands()[0];
    let proxy = context.params["proxyServer"].as_str().unwrap();
    let proxy = proxy.strip_prefix("http://").unwrap();
    // A worker's request would arrive here.
    let _worker = tokio::net::TcpStream::connect(proxy).await.unwrap();
    assert_eq!(
        conversion.await.unwrap().unwrap_err().kind,
        Kind::PolicyDenied
    );
    setup.assert_clean().await;
}

#[test]
fn an_engine_rejects_invalid_options() {
    let options = EngineOptions {
        browser: BrowserOptions {
            command_timeout: TimeSpan::ZERO,
            ..BrowserOptions::default()
        },
        ..EngineOptions::default()
    };
    assert!(crate::Engine::new(options).is_err());
}

/// The commands of the first conversion's page, up to the document.
async fn preparation(setup: &Setup, html: &str, options: PdfOptions) -> Vec<String> {
    let (conversion, _chunks) = setup.engine.begin(html, options, CancellationToken::new());
    let conversion = tokio::spawn(conversion);
    let content = setup.browser.received("Page.setDocumentContent").await;
    let methods = setup
        .browser
        .commands()
        .into_iter()
        .filter(|command| command.session == content.session)
        .map(|command| command.method)
        .take_while(|method| method != "Page.setDocumentContent")
        .collect();
    conversion.abort();
    methods
}

#[tokio::test]
async fn only_a_static_document_without_networking_goes_without_frames_and_network_events() {
    const PREPARED: [&str; 5] = [
        "Page.enable",
        "Network.enable",
        "Fetch.enable",
        "Page.createIsolatedWorld",
        "Browser.getWindowForTarget",
    ];
    const STILL: [&str; 3] = [
        "Debugger.enable",
        "Network.disable",
        "Browser.setWindowBounds",
    ];
    for (mode, html, options, expected) in [
        (
            NetworkMode::Disabled,
            "<p>x</p>",
            PdfOptions::default(),
            [&PREPARED[..], &STILL].concat(),
        ),
        (
            NetworkMode::Disabled,
            "<script>1</script>",
            PdfOptions::default(),
            PREPARED.to_vec(),
        ),
        (
            NetworkMode::Disabled,
            "<p>x</p>",
            signal("ready", MINUTE),
            [
                &PREPARED[..],
                &[
                    "Runtime.enable",
                    "Runtime.addBinding",
                    "Page.addScriptToEvaluateOnNewDocument",
                ],
            ]
            .concat(),
        ),
        (
            NetworkMode::AllowList,
            "<p>x</p>",
            PdfOptions::default(),
            PREPARED[..4].to_vec(),
        ),
        (
            NetworkMode::Unrestricted,
            "<p>x</p>",
            PdfOptions::default(),
            vec![PREPARED[0], PREPARED[3]],
        ),
    ] {
        let setup = Setup::new(|options| {
            options.network.mode = mode;
            options
                .network
                .allowed_origins
                .push("https://example.com".to_owned());
        })
        .await;
        let steps = preparation(&setup, html, options).await;
        assert_eq!(steps, expected, "{mode:?} {html}");
        if steps.len() > PREPARED.len() && html == "<p>x</p>" && steps[5] == STILL[0] {
            let bounds = setup.browser.received("Browser.setWindowBounds").await;
            assert_eq!(bounds.params["bounds"]["windowState"], "minimized");
            assert!(bounds.params["windowId"].is_i64());
        }
        setup.engine.shutdown().await;
    }
}

#[tokio::test]
async fn a_script_in_a_document_taken_for_static_fails_the_conversion() {
    for (event, url, fails) in [
        // The engine's own, by the name it gave it.
        ("Debugger.scriptParsed", None, false),
        // A `javascript:` URL has no name.
        ("Debugger.scriptParsed", Some(""), true),
        ("Debugger.scriptParsed", Some("about:blank"), true),
        ("Debugger.scriptParsed", Some("reports-engine-0"), true),
        (
            "Debugger.scriptFailedToParse",
            Some("data:text/javascript,("),
            true,
        ),
    ] {
        let setup = Setup::new(|options| options.network.mode = NetworkMode::Disabled).await;
        setup.browser.on("Runtime.evaluate", |_| Answer::Hold);
        let (conversion, _chunks) =
            setup
                .engine
                .begin("<p>x</p>", PdfOptions::default(), CancellationToken::new());
        let conversion = tokio::spawn(conversion);
        let evaluate = setup.browser.received("Runtime.evaluate").await;
        let script = evaluate.params["expression"].as_str().unwrap();
        let (_, own_name) = script.rsplit_once("\n//# sourceURL=").unwrap();
        let url = url.unwrap_or(own_name);
        setup.browser.emit(&json!({
            "method": event, "params": {"scriptId": "3", "url": url}, "sessionId": evaluate.session
        }));
        setup.browser.release("Runtime.evaluate");
        let result = conversion.await.unwrap();
        if fails {
            let error = result.unwrap_err();
            assert_eq!(error.kind, Kind::RenderFailed);
            assert_eq!(error.message, "Failed waiting for the page");
        } else {
            result.unwrap();
        }
        setup.assert_clean().await;
    }
}

#[tokio::test]
async fn the_next_page_is_prepared_when_a_conversion_ends() {
    let setup = Setup::new(|options| options.concurrency.max_concurrent_conversions = 2).await;
    // Warming up ends a lease as well, so the first conversion finds a page.
    setup.engine.browsers().warm_up().await.unwrap();
    eventually("a page is prepared", || setup.browser.contexts() == 1).await;
    setup.browser.on("Page.printToPDF", |_| Answer::Hold);
    let (conversion, _chunks) =
        setup
            .engine
            .begin("<p>x</p>", PdfOptions::default(), CancellationToken::new());
    let conversion = tokio::spawn(conversion);
    setup.browser.received("Page.printToPDF").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(setup.browser.count("Target.createBrowserContext"), 1);

    setup.browser.release("Page.printToPDF");
    conversion.await.unwrap().unwrap();
    eventually("the next one is", || {
        setup.browser.count("Page.enable") == 2
    })
    .await;
    // After the old page is gone.
    let methods = setup.browser.methods();
    let last = |method: &str| methods.iter().rposition(|known| known == method).unwrap();
    assert!(last("Target.disposeBrowserContext") < last("Target.createBrowserContext"));
    setup.assert_clean().await;
}

#[tokio::test]
async fn the_next_page_is_prepared_while_a_scripted_one_waits() {
    let setup = Setup::new(|_| {}).await;
    setup.engine.browsers().warm_up().await.unwrap();
    eventually("a page is prepared", || setup.browser.contexts() == 1).await;
    setup.browser.on("Runtime.callFunctionOn", |_| Answer::Hold);
    setup.browser.on("Runtime.evaluate", |_| Answer::Hold);
    let (conversion, _chunks) = setup.engine.begin(
        "<script>1</script>",
        PdfOptions::default(),
        CancellationToken::new(),
    );
    let conversion = tokio::spawn(conversion);
    setup.browser.received("Page.setDocumentContent").await;
    eventually("the next one is", || setup.browser.contexts() == 2).await;
    assert!(!conversion.is_finished());
    assert_eq!(setup.browser.count("Page.printToPDF"), 0);

    setup.browser.release("Runtime.callFunctionOn");
    setup.browser.release("Runtime.evaluate");
    conversion.await.unwrap().unwrap();
    eventually("its own page is gone", || setup.browser.contexts() == 1).await;
    // The end of the conversion opened no third.
    assert_eq!(setup.browser.count("Target.createBrowserContext"), 2);
    setup.assert_clean().await;
}

#[tokio::test]
async fn a_dialog_is_dismissed() {
    let setup = Setup::new(|_| {}).await;
    setup.browser.on("Runtime.evaluate", |_| Answer::Hold);
    let (conversion, _chunks) =
        setup
            .engine
            .begin("<p>x</p>", PdfOptions::default(), CancellationToken::new());
    let conversion = tokio::spawn(conversion);
    let evaluate = setup.browser.received("Runtime.evaluate").await;
    setup.browser.emit(&json!({
        "method": "Page.javascriptDialogOpening",
        "params": {"url": "about:blank", "message": "hi", "type": "alert"},
        "sessionId": evaluate.session
    }));
    let dismissed = setup.browser.received("Page.handleJavaScriptDialog").await;
    assert_eq!(dismissed.session, evaluate.session);
    assert_eq!(dismissed.params, json!({"accept": false}));
    setup.browser.release("Runtime.evaluate");
    conversion.await.unwrap().unwrap();
    setup.assert_clean().await;
}

#[tokio::test]
async fn a_page_that_crashes_while_printing_says_so_and_names_its_memory_limit() {
    for (limit, message) in [
        (
            None,
            "PDF generation failed: The page crashed or was closed while it was rendering.",
        ),
        (
            Some(400 * 1024 * 1024),
            "PDF generation failed: The page crashed or was closed while it was rendering. \
             It may have needed more than the 400 MiB of memory a document can have.",
        ),
    ] {
        if limit.is_some() && !cfg!(target_os = "linux") {
            // No other system limits it.
            continue;
        }
        let setup =
            Setup::new(|options| options.browser.max_process_memory = limit.or(Some(0))).await;
        setup.browser.on("Page.printToPDF", |_| Answer::Hold);
        let (conversion, _chunks) =
            setup
                .engine
                .begin("<p>x</p>", PdfOptions::default(), CancellationToken::new());
        let conversion = tokio::spawn(conversion);
        let print = setup.browser.received("Page.printToPDF").await;
        // Chromium sends the error first.
        setup.browser.emit(&json!({
            "id": print.id, "error": {"code": -32000, "message": "Printing failed"},
            "sessionId": print.session
        }));
        setup.browser.emit(&json!({
            "method": "Inspector.targetCrashed", "params": {}, "sessionId": print.session
        }));
        let error = conversion.await.unwrap().unwrap_err();
        assert_eq!(
            (error.kind, error.message.as_str()),
            (Kind::RenderFailed, message)
        );
        setup.browser.forget("Page.printToPDF");
        setup.assert_clean().await;
    }
}

#[tokio::test]
async fn a_read_that_fails_halfway_is_a_failed_rendering() {
    let setup = Setup::new(|_| {}).await;
    let mut reads = 0;
    setup.browser.on("IO.read", move |_| {
        reads += 1;
        if reads == 1 {
            Answer::Result(json!({"base64Encoded": true, "data": "AAAA", "eof": false}))
        } else {
            Answer::Error(-32000, "Read failed")
        }
    });
    let (conversion, mut chunks) =
        setup
            .engine
            .begin("<p>x</p>", PdfOptions::default(), CancellationToken::new());
    let (result, chunk) = tokio::join!(conversion, chunks.recv());
    assert_eq!(chunk.unwrap().len(), 3);
    assert_eq!(result.unwrap_err().kind, Kind::RenderFailed);
    setup.browser.release("IO.read");
    setup.assert_clean().await;
}

#[tokio::test]
async fn a_browser_that_hangs_is_replaced() {
    // While it prints, the conversion is lost. While it opens the page, there is still time for another
    // browser.
    for (method, lost) in [
        ("Page.printToPDF", true),
        ("Target.createBrowserContext", false),
    ] {
        let setup = Setup::new(|options| {
            options.browser.command_timeout = TimeSpan::from_millis(300);
        })
        .await;
        for (method, times) in [(method, 1), ("Browser.getVersion", 2)] {
            let mut asked = 0;
            setup.browser.on(method, move |_| {
                asked += 1;
                if asked > times {
                    Answer::Default
                } else {
                    Answer::Hold
                }
            });
        }
        let result = setup.convert(PdfOptions::default()).await;
        if lost {
            let error = result.unwrap_err();
            assert_eq!(error.kind, Kind::BrowserUnavailable);
            assert_eq!(
                error.message,
                "PDF generation failed: The browser stopped answering."
            );
            assert_eq!(setup.engine.conversions(), ONE_FAILED);
        } else {
            assert_eq!(result.unwrap(), PDF);
        }
        assert_eq!(setup.convert(PdfOptions::default()).await.unwrap(), PDF);
        assert_eq!(setup.engine.browsers().launches(), 2);
        setup.engine.shutdown().await;
    }
}

#[tokio::test]
async fn failures_of_documents_leave_the_engine_ready() {
    let setup = Setup::new(|options| {
        options.browser.command_timeout = TimeSpan::from_millis(100);
    })
    .await;
    for answer in [Answer::Error(-32000, "Printing failed"), Answer::Hold] {
        setup.browser.on("Page.printToPDF", move |_| answer.clone());
        for _ in 0..5 {
            setup.convert(PdfOptions::default()).await.unwrap_err();
        }
    }
    let health = setup.engine.health("conversion_health").await;
    assert_eq!(health.status, reports_core::HealthStatus::Healthy);
    assert_eq!(
        health.description,
        "0/10 succeeded (0 %) — 10 consecutive failure(s)"
    );
    assert_eq!(setup.engine.browsers().launches(), 1);
    setup.engine.shutdown().await;
}

#[tokio::test]
async fn a_callers_conversion_does_not_wait_for_all_of_anothers() {
    let setup = Setup::new(|options| options.concurrency.max_concurrent_conversions = 1).await;
    setup.browser.on("Page.printToPDF", |_| Answer::Hold);
    let mut conversions = Vec::new();
    for (caller, html) in [("a", "a1"), ("a", "a2"), ("a", "a3"), ("b", "b1")] {
        let (conversion, chunks) = setup.engine.begin_for(
            caller,
            html,
            PdfOptions::default(),
            CancellationToken::new(),
        );
        conversions.push((tokio::spawn(conversion), chunks));
        eventually("it waits for its turn", || {
            setup.engine.limiter().queued() + 1 == conversions.len()
        })
        .await;
    }
    setup.browser.received("Page.printToPDF").await;
    setup.browser.release("Page.printToPDF");
    for (conversion, _chunks) in conversions {
        conversion.await.unwrap().unwrap();
    }
    let order: Vec<_> = setup
        .browser
        .commands()
        .into_iter()
        .filter_map(|command| command.params["html"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(order, ["a1", "b1", "a2", "a3"]);
    setup.engine.shutdown().await;
}
