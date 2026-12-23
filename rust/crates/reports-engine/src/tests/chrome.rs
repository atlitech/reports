//! Conversions in the Chrome or Chromium installed on the machine. Skipped, with a notice, where
//! there is none. One test at a time: several start browsers of their own, and starting them in
//! parallel is slow enough to blur the outcomes.

use std::{path::Path, process::Command, time::Duration};

use reports_core::{
    ConversionErrorKind as Kind, HealthStatus, PageOrientation, PaperSize, PdfOptions, TimeSpan,
};
use tokio::sync::{Mutex, MutexGuard};
use tokio_util::sync::CancellationToken;

use super::support::{
    HttpServer, LONG, TestEngine, count_pages, eventually, is_pdf, processes_mentioning, title,
};
use crate::{
    BrowserKind, BrowserOptions, BrowserTransport, NetworkMode,
    browser::{BrowserProcess, find},
    devtools::Connection,
    error::EngineError,
};

async fn chrome() -> Option<MutexGuard<'static, ()>> {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::const_new(());
    if find(BrowserKind::Chrome).is_none() {
        eprintln!("SKIPPED: no Chrome or Chromium is installed.");
        return None;
    }
    Some(ONE_AT_A_TIME.lock().await)
}

macro_rules! need_chrome {
    () => {
        let Some(_chrome) = chrome().await else {
            return;
        };
    };
}

fn signal(name: &str) -> PdfOptions {
    PdfOptions {
        wait_for_signal: Some(name.to_owned()),
        ..PdfOptions::default()
    }
}

fn unrestricted() -> TestEngine {
    TestEngine::new(|options, _| options.network.mode = NetworkMode::Unrestricted)
}

fn is_running(process_id: u32) -> bool {
    Command::new("kill")
        .args(["-0", &process_id.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

async fn assert_gone(process_id: u32, profile: &Path) {
    eventually("the browser and its profile are gone", || {
        !is_running(process_id)
            && !profile.exists()
            && processes_mentioning(profile.to_str().unwrap()).is_empty()
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn documents_become_pdfs() {
    need_chrome!();
    let engine = TestEngine::new(|_, _| {});
    let html = "<!DOCTYPE html><html><body><h1>Heading</h1><table><tr><td>Cell</td></tr></table></body></html>";
    let has_structure = |pdf: &[u8]| {
        let marker = b"/StructTreeRoot";
        pdf.windows(marker.len()).any(|bytes| bytes == marker)
    };
    let tagged = engine.pdf(html).await;
    assert!(is_pdf(&tagged) && has_structure(&tagged));
    let options = PdfOptions {
        generate_tagged_pdf: false,
        paper_size: PaperSize::A4,
        orientation: PageOrientation::Landscape,
        ..PdfOptions::default()
    };
    let untagged = engine.pdf_with(html, options).await;
    assert!(is_pdf(&untagged) && !has_structure(&untagged));

    // Conversions share one browser process.
    assert_eq!(engine.browsers().launches(), 1);
    let browser = engine.browser();
    let health = engine.health("browser").await;
    assert_eq!(health.status, HealthStatus::Healthy);
    assert_eq!(
        health.description,
        format!("Browser 1 is running (process {}).", browser.process_id())
    );
    assert_eq!(
        engine.health("conversion_health").await.description,
        "2/2 succeeded (100 %)"
    );

    let profile = browser.profile_directory().to_owned();
    assert_ne!(processes_mentioning(profile.to_str().unwrap()), [""; 0]);
    engine.shutdown().await;
    assert!(!profile.exists() && !is_running(browser.process_id()));
    assert_eq!(processes_mentioning(profile.to_str().unwrap()), [""; 0]);
    let late = engine.convert("<p>Late</p>", PdfOptions::default()).await;
    assert_eq!(late.unwrap_err().kind, Kind::BrowserUnavailable);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signals_decide_when_to_print_and_leave_the_document_alone() {
    need_chrome!();
    let engine = TestEngine::new(|_, _| {});
    let pdf = engine
        .pdf_with(
            r#"<!DOCTYPE html><html><head><title>Loading</title></head><body><script>
              setTimeout(function () { document.title = "Ready"; window.pdfReady(); }, 100);
            </script></body></html>"#,
            signal("pdfReady"),
        )
        .await;
    assert_eq!(title(&pdf).as_deref(), Some("Ready"));

    // The page signals only in standards mode, and as soon as its first script runs.
    let standards = "<!DOCTYPE html><html><body><script>if (document.compatMode === 'CSS1Compat') window.done();</script></body></html>";
    assert!(is_pdf(&engine.pdf_with(standards, signal("done")).await));
    let mode = "<!DOCTYPE html><html><head><title>x</title></head><body><script>document.title = document.compatMode;</script></body></html>";
    assert_eq!(
        title(&engine.pdf(mode).await).as_deref(),
        Some("CSS1Compat")
    );

    let never = PdfOptions {
        wait_timeout: TimeSpan::from_millis(500),
        ..signal("pdfReady")
    };
    let error = engine.convert("<p>Never</p>", never).await.unwrap_err();
    assert_eq!(error.kind, Kind::SignalTimeout);

    let cancel = CancellationToken::new();
    let canceled = engine.convert_until("<p>Never</p>", signal("pdfReady"), cancel.clone());
    let (result, ()) = tokio::join!(canceled, async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        cancel.cancel();
    });
    assert_eq!(result.unwrap_err().kind, Kind::Canceled);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loading_and_navigation_are_waited_for() {
    need_chrome!();
    let engine = unrestricted();
    let server = HttpServer::start().await;
    server.map_slow(
        "/slow.svg",
        "image/svg+xml",
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"/>"#,
        Duration::from_millis(700),
    );
    let html = format!(
        "<!DOCTYPE html><html><head><title>loading</title></head><body><img src=\"{}/slow.svg\">\
         <script>window.addEventListener('load', function () {{ document.title = 'loaded'; }});</script>\
         </body></html>",
        server.base_url()
    );
    assert_eq!(title(&engine.pdf(&html).await).as_deref(), Some("loaded"));

    // The signal exists in the document the page navigates to as well.
    server.map(
        "/next",
        "text/html",
        "<!DOCTYPE html><html><head><title>next</title></head><body><script>window.pdfReady();</script></body></html>",
    );
    let html = format!(
        "<script>location.href = '{}/next';</script>",
        server.base_url()
    );
    let pdf = engine.pdf_with(&html, signal("pdfReady")).await;
    assert_eq!(title(&pdf).as_deref(), Some("next"));
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn options_the_browser_rejects_fail_the_conversion_and_write_nothing() {
    need_chrome!();
    let engine = TestEngine::new(|_, _| {});
    let options = PdfOptions {
        page_ranges: Some("not-a-range".to_owned()),
        ..PdfOptions::default()
    };
    let error = engine.convert("<p>x</p>", options).await.unwrap_err();
    assert_eq!(error.kind, Kind::RenderFailed);
    assert!(
        error
            .message
            .starts_with("PDF generation failed: Page.printToPDF failed: "),
        "{}",
        error.message
    );
    for scale in [9.0, f64::NAN] {
        let options = PdfOptions {
            scale,
            ..PdfOptions::default()
        };
        let error = engine.convert("<p>x</p>", options).await.unwrap_err();
        assert_eq!(error.kind, Kind::InvalidRequest, "{error}");
        assert!(error.message.contains("scale"), "{error}");
    }
    engine.shutdown().await;
}

/// The PDF without what differs from one printing to the next.
fn undated(pdf: &[u8]) -> String {
    let text: String = pdf.iter().copied().map(char::from).collect();
    regex_lite::Regex::new(r"/(Creation|Mod)Date \([^)]*\)")
        .unwrap()
        .replace_all(&text, "")
        .into_owned()
}

/// An engine whose pages draw no frames for static documents, and one whose pages always do. Neither lets
/// a document load anything.
fn still_and_drawn() -> (TestEngine, TestEngine) {
    let drawn = TestEngine::new(|options, _| {
        options.network.mode = NetworkMode::AllowList;
        options
            .network
            .allowed_origins
            .push("https://example.com".to_owned());
    });
    (TestEngine::new(|_, _| {}), drawn)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn static_documents_print_the_same_without_frames() {
    need_chrome!();
    let (still, drawn) = still_and_drawn();
    let rows = "<tr><td>Item</td><td>1.25</td></tr>".repeat(300);
    let paragraph = "Lorem ipsum dolor sit amet, consectetur adipiscing elit. ".repeat(30);
    for html in [
        "<p>x</p>".to_owned(),
        noisy_document(),
        format!(
            "<!DOCTYPE html><style>td{{border:1px solid}}thead{{display:table-header-group}}</style><table><thead><tr><th>a<th>b</thead>{rows}</table>"
        ),
        format!(
            "<!DOCTYPE html><style>@page{{size:A5}}article{{columns:2}}section{{content-visibility:auto}}</style><article>{paragraph}</article><section>{paragraph}</section>"
        ),
        noisy_document().replace("<img", "<p style='height:2000px'>gap</p><img loading=lazy decoding=async"),
        "<svg width=200 height=100><filter id=b><feGaussianBlur stdDeviation=4 /></filter><circle cx=50 cy=50 r=30 filter='url(#b)'/></svg>\
         <div style='width:90px;height:90px;box-shadow:2px 2px 9px;background:linear-gradient(red,blue);transform:rotate(9deg)'></div>"
            .to_owned(),
        "<form><input value=text><input type=checkbox checked><select><option>a</select></form><details open><summary>s</summary>text</details>".to_owned(),
    ] {
        let (still, drawn) = tokio::join!(still.pdf(&html), drawn.pdf(&html));
        assert!(
            undated(&still) == undated(&drawn),
            "{}",
            &html[..html.len().min(200)]
        );
    }
    still.shutdown().await;
    drawn.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_still_page_reaches_the_network_as_little_as_any_other() {
    need_chrome!();
    let (still, drawn) = still_and_drawn();
    let server = HttpServer::start().await;
    let base = server.base_url();
    let gap = "<p style='height:9000px'>gap</p>";
    for html in [
        format!("<img src='{base}/image'>"),
        format!("{gap}<img loading=lazy src='{base}/lazy'>"),
        format!("<picture><source srcset='{base}/source'><img></picture>"),
        format!("<style>@import url({base}/import);</style>x"),
        format!("<style>body{{background:url({base}/background)}}</style>x"),
        format!("<style>@media print{{body{{background:url({base}/print)}}}}</style>x"),
        format!(
            "<style>@font-face{{font-family:f;src:url({base}/font)}}p{{font-family:f}}</style><p>x"
        ),
        format!("<body background='{base}/body'>x"),
        format!(
            "<svg><image href='{base}/svg-image' width=9 height=9 /><use href='{base}/use#a'/></svg>"
        ),
        format!("<svg><rect width=9 height=9 filter='url({base}/filter#a)'/></svg>"),
        format!("<form><input type=image src='{base}/input'></form>"),
    ] {
        let (still, drawn) = tokio::join!(
            still.convert(&html, PdfOptions::default()),
            drawn.convert(&html, PdfOptions::default())
        );
        assert_eq!(server.requests().len(), 0, "{html}");
        let [still, drawn] = [still, drawn].map(|result| result.map(drop));
        assert_eq!(still, drawn, "{html}");
        let still = still.err().map(|error| error.kind);
        // Chromium never asks for a filter from elsewhere.
        let expected = (!html.contains("filter")).then_some(Kind::PolicyDenied);
        assert_eq!(still, expected, "{html}");
    }
    still.shutdown().await;
    drawn.shutdown().await;
}

/// What happens if `is_static` misses something: the document gets nowhere and fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_script_in_a_still_page_fails_it_and_reaches_nothing() {
    need_chrome!();
    let engine = TestEngine::new(|_, _| {});
    let server = HttpServer::start().await;
    let base = server.base_url();
    let sockets = base.replace("http://", "ws://");
    for html in [
        format!("<script>new WebSocket('{sockets}/socket')</script>"),
        format!("<script>fetch('{base}/fetch')</script>"),
        format!("<script>navigator.sendBeacon('{base}/beacon', 'x')</script>"),
        format!("<script>window.open('{base}/popup')</script>"),
        format!("<img src=data:, onerror=\"new WebSocket('{sockets}/handler')\">"),
        "<svg onload=1></svg>".to_owned(),
        "<script>(</script>".to_owned(),
        "<svg><animate attributeName=x dur=1ms onbegin=1></svg>".to_owned(),
    ] {
        let (page, lease) = engine.browsers().open_page().await.unwrap();
        page.hold_still(page.window().unwrap()).await.unwrap();
        let loaded = async {
            page.set_content(html.clone()).await?;
            page.wait_for_load().await
        };
        let loaded = loaded.await;
        // Both are the answer to a broken rule; which is first depends on the document.
        assert!(
            matches!(
                loaded,
                Err(EngineError::Unexpected(_) | EngineError::PolicyDenied)
            ),
            "{html}: {loaded:?}"
        );
        page.close().await;
        drop(lease);
        assert_eq!(server.requests().len(), 0, "{html}");
    }
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dialogs_do_not_block_the_page() {
    need_chrome!();
    for mode in [NetworkMode::Disabled, NetworkMode::Unrestricted] {
        let engine = TestEngine::new(|options, _| options.network.mode = mode);
        let html = "<title>x</title><script>alert('hi'); \
                    document.title = [confirm('really?'), prompt('what?')].join();</script>";
        assert_eq!(title(&engine.pdf(html).await).as_deref(), Some("false,"));
        engine.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_endless_script_times_out_and_only_a_stopped_browser_is_replaced() {
    need_chrome!();
    let engine = TestEngine::new(|options, _| {
        options.browser.command_timeout = TimeSpan::from_secs(3);
        options.concurrency.max_concurrent_conversions = 3;
    });
    engine.pdf("<p>Start</p>").await;
    let endless = || engine.convert("<script>for (;;);</script>", PdfOptions::default());
    let (first, second, other) = tokio::join!(endless(), endless(), engine.pdf("<p>Other</p>"));
    assert!(is_pdf(&other));
    for error in [first.unwrap_err(), second.unwrap_err()] {
        assert_eq!(error.kind, Kind::Timeout, "{error}");
    }
    assert!(is_pdf(&engine.pdf("<p>After</p>").await));
    assert_eq!(engine.browsers().launches(), 1);
    assert_eq!(engine.tracker().health().consecutive_failures, 0);

    let browser = engine.browser();
    let stopped = Command::new("kill")
        .args(["-STOP", &browser.process_id().to_string()])
        .status();
    assert!(stopped.unwrap().success());
    let started = std::time::Instant::now();
    // If its page was still being opened, the conversion goes to the new browser.
    match engine.convert("<p>x</p>", PdfOptions::default()).await {
        Ok(pdf) => assert!(is_pdf(&pdf)),
        Err(error) => assert_eq!(error.kind, Kind::BrowserUnavailable, "{error}"),
    }
    assert!(started.elapsed() < Duration::from_secs(20));
    assert!(is_pdf(&engine.pdf("<p>Replaced</p>").await));
    assert_eq!(engine.browsers().launches(), 2);
    assert_gone(browser.process_id(), browser.profile_directory()).await;
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_of_hundreds_of_megabytes_harms_only_its_document() {
    need_chrome!();
    // Over a WebSocket everybody on the connection is lost with it.
    let engine = TestEngine::new(|options, _| {
        options.browser.transport = BrowserTransport::Pipe;
        options.browser.max_process_memory = Some(0);
        options.concurrency.max_concurrent_conversions = 2;
    });
    engine.pdf("<p>Start</p>").await;
    let greedy = "<title>greedy</title><script>\
                  fetch('data:,' + 'x'.repeat(200e6)).catch(() => 0);</script>";
    let modest = "<title>modest</title><script>setTimeout(() => done(), 3000)</script>";
    let (greedy, modest) = tokio::join!(
        engine.convert(greedy, signal("never")),
        engine.pdf_with(modest, signal("done"))
    );
    let error = greedy.unwrap_err();
    assert_eq!(error.kind, Kind::RenderFailed);
    assert!(
        error.message.ends_with("a message of more than 64 MiB."),
        "{error}"
    );
    assert_eq!(title(&modest).as_deref(), Some("modest"));
    assert_eq!(engine.browsers().launches(), 1);
    engine.shutdown().await;
}

/// A document that takes all the memory it can get ends itself, and nothing else. Linux only.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_document_that_needs_too_much_memory_fails_alone() {
    const LIMIT: i64 = 400 * 1024 * 1024;
    need_chrome!();
    let engine = TestEngine::new(|options, _| {
        // As the share of a container can be. Applied as it is, it would crash every page.
        options.browser.max_process_memory = Some(LIMIT + 4096);
        options.concurrency.max_concurrent_conversions = 2;
    });
    engine.pdf("<p>Start</p>").await;
    let browser = engine.browser();
    eventually("the next page is there", || {
        !processes_mentioning("--type=renderer").is_empty()
    })
    .await;
    let limits: Vec<_> = processes_mentioning("--type=")
        .into_iter()
        .filter_map(|process| {
            let id = process.split_whitespace().next()?;
            let limits = std::fs::read_to_string(format!("/proc/{id}/limits")).ok()?;
            let data = limits.lines().find(|line| line.starts_with("Max data"))?;
            Some((process.clone(), data.contains(&LIMIT.to_string())))
        })
        .collect();
    for (process, limited) in &limits {
        let of_page = process.contains("--type=renderer")
            || (process.contains("--type=zygote") && !process.contains("--no-zygote-sandbox"));
        assert_eq!(*limited, of_page, "{process}");
    }
    assert!(
        limits
            .iter()
            .any(|(process, _)| process.contains("--type=renderer"))
    );

    let greedy =
        "<body><script>for (;;) document.body.append(document.createElement('p'))</script>";
    let modest = "<title>modest</title><script>setTimeout(() => done(), 3000)</script>";
    let table = format!(
        "<table>{}</table>",
        "<tr><td>a<td>b<td>c</tr>".repeat(100_000)
    );
    let (greedy, modest) = tokio::join!(
        engine.convert(greedy, signal("never")),
        engine.pdf_with(modest, signal("done"))
    );
    assert_eq!(title(&modest).as_deref(), Some("modest"));
    let table = engine.convert(&table, PdfOptions::default()).await;
    for error in [greedy.unwrap_err(), table.unwrap_err()] {
        assert_eq!(error.kind, Kind::RenderFailed);
        assert!(
            error.message.ends_with(
                "It may have needed more than the 400 MiB of memory a document can have."
            ),
            "{error}"
        );
    }
    assert!(is_pdf(&engine.pdf(&noisy_document()).await));
    assert_eq!(engine.browsers().launches(), 1);
    assert_eq!(engine.browser().process_id(), browser.process_id());
    engine.shutdown().await;
}

/// A document of more than 1 MB with a bitmap of noise, which compresses badly.
fn noisy_document() -> String {
    const SIDE: u32 = 600;
    let pixels = SIDE * SIDE * 3;
    let mut bitmap = Vec::from(*b"BM");
    for value in [54 + pixels, 0, 54, 40, SIDE, SIDE] {
        bitmap.extend(value.to_le_bytes());
    }
    bitmap.extend([1, 0, 24, 0]);
    for value in [0, pixels, 0, 0, 0, 0_u32] {
        bitmap.extend(value.to_le_bytes());
    }
    let mut noise = 42_u32;
    bitmap.extend((0..pixels).map(|_| {
        noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        noise.to_be_bytes()[0]
    }));
    format!(
        "<!DOCTYPE html><html><body><h1>Large</h1><img style=\"width:6in\" src=\"data:image/bmp;base64,{}\"></body></html>",
        base64_simd::STANDARD.encode_to_string(bitmap)
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn large_documents_and_many_pages_stream_through() {
    need_chrome!();
    let engine = TestEngine::new(|_, tuning| tuning.pdf_read_chunk_size = 16 * 1024);
    let html = noisy_document();
    assert!(html.len() > 1024 * 1024);
    let pdf = engine.pdf(&html).await;
    assert!(is_pdf(&pdf) && pdf.len() > 500 * 1024);

    let paragraph = "Lorem ipsum dolor sit amet, consectetur adipiscing elit. ".repeat(40);
    let pages = format!("<section><p>{paragraph}</p></section>").repeat(150);
    let pdf = engine
        .pdf(&format!(
            "<!DOCTYPE html><html><head><style>section{{page-break-after:always}}</style></head><body>{pages}</body></html>"
        ))
        .await;
    assert!(is_pdf(&pdf));
    assert_eq!(count_pages(&pdf), 150);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parallel_conversions_share_the_slots() {
    need_chrome!();
    let engine = TestEngine::new(|options, _| {
        options.concurrency.max_concurrent_conversions = 4;
        options.concurrency.queue_timeout = TimeSpan::from_secs(120);
    });
    let documents: Vec<_> = (1..=20).map(|n| format!("<h1>Document {n}</h1>")).collect();
    let pdfs = futures_util::future::join_all(documents.iter().map(|html| engine.pdf(html))).await;
    assert!(pdfs.iter().all(|pdf| is_pdf(pdf)));
    assert_eq!(engine.limiter().peak_active(), 4);
    assert!(engine.is_idle());
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropped_conversions_leave_no_page_in_the_browser() {
    need_chrome!();
    let engine = TestEngine::new(|options, _| options.concurrency.max_concurrent_conversions = 2);
    engine.pdf("<p>Start</p>").await;
    let html = noisy_document();
    for delay in [0, 1, 3, 10, 30, 60, 100, 200] {
        let (conversion, _chunks) =
            engine.begin(&html, PdfOptions::default(), CancellationToken::new());
        let _ = tokio::time::timeout(Duration::from_millis(delay), conversion).await;
    }
    eventually("everything is released", || engine.is_idle()).await;

    let probe = engine.browser().probe().await;
    let started = std::time::Instant::now();
    loop {
        let reply = probe
            .send(probe.message("Target.getBrowserContexts"))
            .await
            .unwrap();
        let contexts: serde_json::Value = serde_json::from_slice(&reply).unwrap();
        // The page prepared for the next conversion.
        if contexts["browserContextIds"].as_array().unwrap().len() == 1 {
            break;
        }
        assert!(started.elapsed() < LONG, "{contexts}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(is_pdf(&engine.pdf("<p>After</p>").await));
    assert_eq!(engine.browsers().launches(), 1);
    engine.shutdown().await;
}

/// Waits until a page with this title exists and returns its target ID.
async fn find_page(probe: &Connection, title: &str) -> String {
    let started = std::time::Instant::now();
    loop {
        let reply = probe
            .send(probe.message("Target.getTargets"))
            .await
            .unwrap();
        let targets: serde_json::Value = serde_json::from_slice(&reply).unwrap();
        for target in targets["targetInfos"].as_array().unwrap() {
            if target["title"] == title {
                return target["targetId"].as_str().unwrap().to_owned();
            }
        }
        assert!(started.elapsed() < LONG, "no page is called {title}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crashed_page_fails_fast_and_a_killed_browser_is_replaced() {
    need_chrome!();
    let engine = TestEngine::new(|_, _| {});
    engine.pdf("<p>Start the browser</p>").await;
    let browser = engine.browser();
    let probe = browser.probe().await;

    let crash = async {
        let target = find_page(&probe, "doomed").await;
        let attach = probe
            .message("Target.attachToTarget")
            .string("targetId", &target)
            .bool("flatten", true);
        let attached: serde_json::Value =
            serde_json::from_slice(&probe.send(attach).await.unwrap()).unwrap();
        let session = probe.attach(attached["sessionId"].as_str().unwrap(), target);
        session.post(session.message("Page.crash"));
        std::time::Instant::now()
    };
    let doomed = engine.convert("<title>doomed</title><p>Never</p>", signal("never"));
    let (result, crashed) = tokio::join!(doomed, crash);
    assert_eq!(result.unwrap_err().kind, Kind::RenderFailed);
    assert!(crashed.elapsed() < Duration::from_secs(15));
    assert!(is_pdf(&engine.pdf("<p>Next</p>").await));
    assert_eq!(engine.browsers().launches(), 1);

    let kill = async {
        find_page(&probe, "in-flight").await;
        let status = Command::new("kill")
            .args(["-9", &browser.process_id().to_string()])
            .status();
        assert!(status.unwrap().success());
        std::time::Instant::now()
    };
    let in_flight = engine.convert("<title>in-flight</title><p>Never</p>", signal("never"));
    let (result, killed) = tokio::join!(in_flight, kill);
    assert_eq!(result.unwrap_err().kind, Kind::BrowserUnavailable);
    assert!(killed.elapsed() < Duration::from_secs(15));
    assert!(is_pdf(&engine.pdf("<p>After</p>").await));
    assert_ne!(engine.browser().process_id(), browser.process_id());
    assert_gone(browser.process_id(), browser.profile_directory()).await;
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recycling_lets_running_conversions_finish_on_the_old_browser() {
    need_chrome!();
    let engine = TestEngine::new(|options, _| {
        options.browser.max_conversions_per_process = 1;
        options.browser.warm_up_on_startup = true;
        options.concurrency.max_concurrent_conversions = 2;
        options.network.mode = NetworkMode::Unrestricted;
    });
    engine.start().await;
    let first = engine.browser();
    let server = HttpServer::start().await;
    let gate = CancellationToken::new();
    server.map_gated("/gate", "go", gate.clone());

    let html = format!(
        "<script>fetch('{}/gate', {{ mode: 'no-cors' }}).then(function () {{ window.pdfReady(); }});</script>",
        server.base_url()
    );
    let (held, _chunks) = engine.begin(&html, signal("pdfReady"), CancellationToken::new());
    let held = tokio::spawn(held);
    eventually("the page waits for the test", || {
        server.requests_for("/gate") == 1
    })
    .await;
    // The next conversion goes to the replacement.
    assert!(is_pdf(&engine.pdf("<p>Next</p>").await));
    assert!(!held.is_finished());
    assert!(is_running(first.process_id()));

    gate.cancel();
    held.await.unwrap().unwrap();
    assert_gone(first.process_id(), first.profile_directory()).await;
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conversions_cannot_see_what_earlier_ones_stored() {
    need_chrome!();
    let engine = unrestricted();
    let server = HttpServer::start().await;
    let report = "document.title = 'cookie=' + document.cookie + ';local=' + localStorage.getItem('tenant') + ';session=' + sessionStorage.getItem('tenant'); window.pdfReady();";
    server.map(
        "/write",
        "text/html",
        &format!(
            "<!DOCTYPE html><html><head><title>pending</title></head><body><script>\
             document.cookie = 'tenant=first; path=/; max-age=3600';\
             localStorage.setItem('tenant', 'first'); sessionStorage.setItem('tenant', 'first');\
             {report}</script></body></html>"
        ),
    );
    server.map(
        "/read",
        "text/html",
        &format!(
            "<!DOCTYPE html><html><head><title>pending</title></head><body><script>{report}</script></body></html>"
        ),
    );
    server.map_cacheable("/style.css", "text/css", "body { color: black; }");
    server.map(
        "/page",
        "text/html",
        "<!DOCTYPE html><html><head><link rel=\"stylesheet\" href=\"/style.css\"></head><body>\
         <script>window.addEventListener('load', function () { window.pdfReady(); });</script></body></html>",
    );
    let visit = |path: &str| {
        let html = format!(
            "<script>location.href = '{}{path}';</script>",
            server.base_url()
        );
        let engine = &engine;
        async move { engine.pdf_with(&html, signal("pdfReady")).await }
    };
    assert_eq!(
        title(&visit("/write").await).as_deref(),
        Some("cookie=tenant=first;local=first;session=first")
    );
    assert_eq!(
        title(&visit("/read").await).as_deref(),
        Some("cookie=;local=null;session=null")
    );
    visit("/page").await;
    visit("/page").await;
    assert_eq!(server.requests_for("/style.css"), 2);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restricted_documents_cannot_reach_the_network() {
    need_chrome!();
    for mode in [NetworkMode::Disabled, NetworkMode::AllowList] {
        let server = HttpServer::start().await;
        let base = server.base_url();
        let sockets = base.replace("http://", "ws://");
        // Even an allowlisted origin is out of reach when its address is not public.
        let engine = TestEngine::new(|options, _| {
            options.network.mode = mode;
            options.network.allowed_origins.push(base.clone());
            options
                .browser
                .extra_arguments
                .push("--disable-popup-blocking".to_owned());
        });
        let everything = format!(
            r#"<!doctype html><html><head><title>restricted</title>
            <link rel="stylesheet" href="{base}/style">
            <style>@font-face {{ font-family: remote; src: url('{base}/font'); }}
            body {{ font-family: remote; background: url('{base}/css-image'); }}</style></head>
            <body>Text<img src="{base}/image"><iframe src="{base}/frame"></iframe>
            <script src="{base}/script"></script><script>
            fetch('{base}/fetch').catch(() => {{}});
            new WebSocket('{sockets}/socket').onerror = () => {{}};
            window.open('{base}/popup');
            setTimeout(() => window.pdfReady(), 1000);</script></body></html>"#
        );
        // A connection between browsers asks a server for its address, and not through any proxy.
        let stun = tokio::net::UdpSocket::bind(("127.0.0.1", 0)).await.unwrap();
        let webrtc = format!(
            "<script>const peer = new RTCPeerConnection({{ iceServers: [{{ urls: 'stun:{}' }}] }}); \
             peer.createDataChannel('x'); peer.createOffer().then(offer => peer.setLocalDescription(offer)); \
             setTimeout(() => window.pdfReady(), 1000);</script>",
            stun.local_addr().unwrap()
        );
        assert!(engine.convert(&webrtc, signal("pdfReady")).await.is_ok());
        assert!(stun.try_recv_from(&mut [0; 100]).is_err(), "WebRTC got out");
        let late_signal = "setTimeout(() => window.pdfReady(), 1500);";
        for html in [
            everything,
            format!("<script>location.href = '{base}/navigate'; {late_signal}</script>"),
            format!(
                "<script>new Worker(URL.createObjectURL(new Blob([\"fetch('{base}/worker').catch(() => {{}});\"], {{ type: 'text/javascript' }}))); {late_signal}</script>"
            ),
            format!("<script>new WebSocket('{sockets}/socket'); {late_signal}</script>"),
            format!("<script>window.open('{base}/popup'); {late_signal}</script>"),
        ] {
            let result = engine.convert(&html, signal("pdfReady")).await;
            // First where it matters: an unexpected success must not hide a bypass.
            assert_eq!(server.requests().len(), 0, "{html}");
            assert_eq!(result.unwrap_err().kind, Kind::PolicyDenied, "{html}");
        }
        engine.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inline_content_needs_no_network() {
    need_chrome!();
    let engine = TestEngine::new(|_, _| {});
    let pdf = engine
        .pdf(
            r#"<html><head><title>pending</title></head><body>
            <img src="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='10' height='10'%3E%3Crect width='10' height='10' fill='red'/%3E%3C/svg%3E">
            <script>document.title = 'inline-ready';</script></body></html>"#,
        )
        .await;
    assert_eq!(title(&pdf).as_deref(), Some("inline-ready"));
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_files_cannot_be_read_through_navigation() {
    need_chrome!();
    let directory = tempfile::Builder::new()
        .prefix("rustexp-engine-")
        .tempdir()
        .unwrap();
    let file = directory.path().join("canary.html");
    std::fs::write(
        &file,
        "<html><head><title>local-file-visible</title></head><body><script>\
         window.parent.postMessage('local-file-visible', '*');\
         if (window.opener) window.opener.postMessage('local-file-visible', '*');</script></body></html>",
    )
    .unwrap();
    let url = format!("file://{}", file.display());
    let engine = TestEngine::new(|options, _| {
        options
            .browser
            .extra_arguments
            .push("--disable-popup-blocking".to_owned());
    });
    for script in [
        format!("location.href = '{url}';"),
        format!(
            "const frame = document.createElement('iframe'); frame.src = '{url}'; document.body.appendChild(frame);"
        ),
        format!("window.open('{url}');"),
    ] {
        let html = format!(
            "<html><head><title>original-document</title></head><body><script>\
             window.addEventListener('message', event => {{ if (event.data === 'local-file-visible') document.title = event.data; }});\
             {script} setTimeout(() => window.pdfReady(), 1000);</script></body></html>"
        );
        match engine.convert(&html, signal("pdfReady")).await {
            // Chromium may refuse the file before the request can be intercepted.
            Ok(pdf) => assert_eq!(title(&pdf).as_deref(), Some("original-document")),
            Err(error) => assert_eq!(error.kind, Kind::PolicyDenied),
        }
    }
    engine.shutdown().await;
}

/// A pipe ends with the process that holds it, however that process ends, and Chromium goes with it. With
/// a WebSocket it would stay behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_browser_whose_pipe_closes_exits_by_itself() {
    need_chrome!();
    let options = BrowserOptions {
        transport: BrowserTransport::Pipe,
        no_sandbox: std::env::var_os("REPORTS_TEST_SANDBOX").is_none(),
        disable_dev_shm_usage: true,
        startup_timeout: TimeSpan::from_secs(60),
        ..BrowserOptions::default()
    };
    let process = BrowserProcess::launch(&options, None, true, &CancellationToken::new())
        .await
        .unwrap();
    process.pipe().unwrap().close();
    let exit = tokio::time::timeout(Duration::from_secs(20), process.exited()).await;
    process.dispose().await;
    assert!(exit.is_ok(), "the browser kept running");
}
