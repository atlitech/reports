//! Conversions in the Chrome or Chromium installed on the machine. Skipped, with a notice, where
//! there is none. One test at a time: several start browsers of their own, and starting them in
//! parallel is slow enough to blur the outcomes.

use std::{path::Path, process::Command, time::Duration};

use reports_core::{
    ConversionErrorKind as Kind, HealthStatus, PageOrientation, PaperSize, PdfOptions, TimeSpan,
};
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio_util::sync::CancellationToken;

use super::support::{
    HttpServer, LONG, TestEngine, count_pages, eventually, is_pdf, processes_mentioning, title,
};
use crate::{
    BrowserKind, BrowserOptions, BrowserTransport, NetworkMode,
    browser::{BrowserProcess, find},
    devtools::Connection,
    document::Life,
    error::EngineError,
    options::MemoryLimits,
};

/// How many tests may use Chrome at once. More would be slow enough to look like failures.
const AT_ONCE: u32 = 2;

/// Waits for its turn, of which a test that looks at every process of Chrome needs all.
async fn chrome(turns: u32) -> Option<SemaphorePermit<'static>> {
    static TURNS: Semaphore = Semaphore::const_new(AT_ONCE as usize);
    if find(BrowserKind::Chrome).is_none() {
        eprintln!("SKIPPED: no Chrome or Chromium is installed.");
        return None;
    }
    TURNS.acquire_many(turns).await.ok()
}

macro_rules! need_chrome {
    () => {
        need_chrome!(1);
    };
    ($turns:expr) => {
        let Some(_chrome) = chrome($turns).await else {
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

/// Longer than Chrome itself waits for anything when it prints.
const SLOW: Duration = Duration::from_millis(2600);

/// A picture that is more than two pages high.
const TALL: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="2500"/>"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn whatever_the_document_shows_is_waited_for_however_slow() {
    need_chrome!();
    let engine = TestEngine::new(|options, _| {
        options.network.mode = NetworkMode::Unrestricted;
        options.concurrency.max_concurrent_conversions = 8;
    });
    let server = HttpServer::start().await;
    let base = server.base_url();
    let style = "p{height:2500px}";
    let script = "document.body.append(Object.assign(document.createElement('div'), { style: 'height:2500px' }))";
    for (path, kind, body) in [
        ("/image", "image/svg+xml", TALL),
        ("/style", "text/css", style),
        ("/script", "text/javascript", script),
        (
            "/frame",
            "text/html",
            "<script>parent.postMessage(1, '*')</script>",
        ),
    ] {
        server.map_slow(path, kind, body, SLOW);
    }
    let image = format!("<img src='{base}/image'>");
    let documents = [
        image.clone(),
        format!("<img loading=lazy src='{base}/image'>"),
        format!("<div style='height:9000px'></div><img loading=lazy src='{base}/image'>"),
        format!("<link rel=stylesheet href='{base}/style'><p>x"),
        format!("<style>@import '{base}/style';</style><p>x"),
        format!("<body><script async src='{base}/script'></script>"),
        format!(
            "<p id=p>x</p><script>onmessage = () => p.style.height = '2500px'</script><iframe src='{base}/frame'></iframe>"
        ),
        // What is added when all else has loaded.
        format!(
            "<body><script>onload = () => document.body.insertAdjacentHTML('beforeend', `{image}`)</script>"
        ),
        format!(
            "<p id=p>x</p><script>onmessage = () => p.style.height = '2500px';\
             onload = () => document.body.insertAdjacentHTML('beforeend', `<iframe src='{base}/frame'></iframe>`)</script>"
        ),
    ];
    let pdfs = futures_util::future::join_all(documents.iter().map(|html| engine.pdf(html))).await;
    for (html, pdf) in documents.iter().zip(pdfs) {
        let gap = if html.contains("9000px") { 9 } else { 0 };
        assert!(count_pages(&pdf) > gap + 2, "{html}");
    }

    // What cannot be had is not waited for.
    let started = std::time::Instant::now();
    let missing = format!(
        "<title>x</title><img src='{base}/missing'><img src='http://127.0.0.1:1/'><link rel=stylesheet href='{base}/missing'>\
         <iframe src='{base}/missing'></iframe><script>onload = () => document.title = 'loaded'</script>"
    );
    assert_eq!(
        title(&engine.pdf(&missing).await).as_deref(),
        Some("loaded")
    );
    assert!(started.elapsed() < SLOW);
    engine.shutdown().await;
}

/// Scripts can keep the load event from coming. Without networking the page is then as finished as it gets.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_load_event_that_never_comes_is_given_up_without_networking() {
    need_chrome!();
    let engine = TestEngine::new(|options, _| options.concurrency.max_concurrent_conversions = 4);
    let picture = "<img src='data:image/svg+xml,%3Csvg xmlns=%22http://www.w3.org/2000/svg%22 width=%2210%22 height=%222500%22/%3E'>";
    let documents = [
        format!("{picture}<script>window.stop()</script>"),
        format!(
            "{picture}<iframe id=f></iframe><script>const d = f.contentDocument; d.open(); d.write('<p>in')</script>"
        ),
        format!(
            "{picture}<iframe id=f></iframe><script>onload = () => {{ const d = f.contentDocument; d.open(); d.write('<p>in') }}</script>"
        ),
        format!(
            "{picture}<iframe srcdoc=x onload='this.srcdoc = Math.random()'></iframe><script>1</script>"
        ),
    ];
    let started = std::time::Instant::now();
    let pdfs = futures_util::future::join_all(documents.iter().map(|html| engine.pdf(html))).await;
    for (html, pdf) in documents.iter().zip(pdfs) {
        // `window.stop` also stops what the parser had not reached yet, but not the picture before it.
        assert!(count_pages(&pdf) > 2, "{html}");
    }
    assert!(started.elapsed() < Duration::from_secs(20));
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_document_that_never_finishes_loading_is_a_timeout() {
    need_chrome!();
    let engine = TestEngine::new(|options, _| {
        options.network.mode = NetworkMode::Unrestricted;
        options.browser.command_timeout = TimeSpan::from_secs(3);
    });
    let server = HttpServer::start().await;
    server.map_gated("/never", "", CancellationToken::new());
    let html = format!("<img src='{}/never'>", server.base_url());
    let error = engine
        .convert(&html, PdfOptions::default())
        .await
        .unwrap_err();
    assert_eq!(error.kind, Kind::Timeout);
    assert_eq!(
        error.message,
        "Failed waiting for the page: The document did not finish loading within 3s."
    );
    assert_eq!(engine.browsers().launches(), 1);
    engine.shutdown().await;
}

const HIDDEN: &str = "@keyframes show{from{visibility:hidden}to{visibility:visible}}\
                      @keyframes move{from{translate:9px}to{translate:0}}";

/// Documents in which something moves, and without it.
fn moving_documents() -> Vec<(String, String)> {
    let shown = "<p>shown</p>";
    let style =
        |animation: &str| format!("<style>{HIDDEN}p{{animation:{animation}}}</style>{shown}");
    let toggled = |script: &str| {
        format!(
            "<style>p{{visibility:hidden;transition:visibility 2s 1s}}.on{{visibility:visible}}</style>\
             <p id=p>shown</p><script>const on = () => p.className = 'on'; {script}</script>"
        )
    };
    let revealed = |script: &str| {
        format!(
            "<style>{HIDDEN}</style><p id=p style='display:none'>shown</p><b id=b></b>\
             <script>const show = () => p.style.display = ''; {script}</script>"
        )
    };
    let bare = format!("{shown}<b></b>");
    let framed = |html: &str| {
        let html = html.replace('&', "&amp;").replace('"', "&quot;");
        format!("<iframe srcdoc=\"{html}\"></iframe>")
    };
    vec![
        (style("show 1ms forwards"), shown.to_owned()),
        (style("show 9s both"), shown.to_owned()),
        (style("show 9s 9s 3 alternate both"), shown.to_owned()),
        (
            style("show 9s, move 9s 9s both"),
            format!("<style>p{{translate:0}}</style>{shown}"),
        ),
        (style("show 9s linear reverse backwards"), shown.to_owned()),
        // What repeats for ever does not keep the rest from ending.
        (
            format!("{}<style>i{{animation:move 1s infinite}}</style><i></i>", style("show 9s")),
            format!("{shown}<i></i>"),
        ),
        (
            format!("<style>{HIDDEN}p::before{{content:'shown';animation:show 9s both}}</style><p></p>"),
            "<style>p::before{content:'shown'}</style><p></p>".to_owned(),
        ),
        (
            format!("<div><template shadowrootmode=open>{}</template></div>", style("show 9s")),
            format!("<div><template shadowrootmode=open>{shown}</template></div>"),
        ),
        (framed(&style("show 9s")), framed(shown)),
        (framed(&framed(&style("show 9s"))), framed(&framed(shown))),
        (
            "<svg><text y=20 visibility=hidden>shown<set attributeName=visibility to=visible begin=3s /></text></svg>".to_owned(),
            "<svg><text y=20>shown</text></svg>".to_owned(),
        ),
        (toggled("onload = on"), shown.to_owned()),
        (toggled("requestAnimationFrame(on)"), shown.to_owned()),
        (toggled("requestAnimationFrame(() => requestAnimationFrame(on))"), shown.to_owned()),
        (toggled("new IntersectionObserver(on).observe(p)"), shown.to_owned()),
        (
            toggled("on(); p.animate([{ visibility: 'hidden' }, { visibility: 'visible' }], 9000)"),
            shown.to_owned(),
        ),
        // One ending is the start of the next.
        (revealed("b.style.animation = 'move 2s'; b.onanimationend = show"), bare.clone()),
        (
            revealed("b.style.animation = 'move 2s'; b.onanimationend = () => b.animate([{}, {}], 2000).onfinish = show"),
            bare.clone(),
        ),
        (
            revealed(
                "let n = 0; b.style.animation = 'move 2s'; b.onanimationend = () => {\
                 if (++n == 6) return show(); b.style.animation = 'none'; b.offsetWidth; b.style.animation = 'move 2s' }",
            ),
            bare,
        ),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_moves_is_printed_at_its_end() {
    need_chrome!();
    let engine = TestEngine::new(|_, _| {});
    for (moving, still) in moving_documents() {
        let [moving_pdf, still_pdf] =
            [&moving, &still].map(|html| format!("<!DOCTYPE html><title>x</title>{html}"));
        let (moving_pdf, still_pdf) = tokio::join!(engine.pdf(&moving_pdf), engine.pdf(&still_pdf));
        assert!(undated(&moving_pdf) == undated(&still_pdf), "{moving}");
    }
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signal_decides_what_has_loaded_and_what_moves_still_ends() {
    need_chrome!();
    let engine = unrestricted();
    let server = HttpServer::start().await;
    server.map_gated("/never", "", CancellationToken::new());
    let image = format!("<img src='{}/never'>", server.base_url());
    for script in [
        "p.style.animation = 'show 9s both'; done()",
        "p.animate([{ visibility: 'hidden' }, {}], 9000).onfinish = () => document.title = 'after'; done()",
    ] {
        let html = format!(
            "<!DOCTYPE html><title>before</title><style>{HIDDEN}</style><p id=p>shown</p>{image}<script>{script}</script>"
        );
        let pdf = engine.pdf_with(&html, signal("done")).await;
        let expected = if script.contains("after") {
            "after"
        } else {
            "before"
        };
        assert_eq!(title(&pdf).as_deref(), Some(expected), "{script}");
    }
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_never_ends_does_not_hold_up_the_print() {
    need_chrome!();
    let engine = TestEngine::new(|_, _| {});
    let started = std::time::Instant::now();
    for html in [
        format!("<style>{HIDDEN}p{{animation:move 1s infinite}}</style><p>x"),
        "<p id=p>x</p><script>p.animate([{ opacity: 0 }, {}], { duration: 9, iterations: Infinity })</script>".to_owned(),
        "<p id=p>x</p><script>(function again() { p.animate([{ opacity: 0 }, {}], 9).onfinish = again })()</script>".to_owned(),
        "<script>(function again() { requestAnimationFrame(again) })()</script>".to_owned(),
        "<p id=p>x</p><script>p.animate([{ opacity: 0 }, {}], 9000).playbackRate = 0</script>".to_owned(),
        "<svg><rect width=9 height=9><animate attributeName=x to=9 dur=1s repeatCount=indefinite /></rect></svg>".to_owned(),
        "<script>setInterval(() => document.body.append('x'), 10)</script>".to_owned(),
    ] {
        assert!(is_pdf(&engine.pdf(&html).await), "{html}");
    }
    assert!(started.elapsed() < Duration::from_secs(20));

    // Nor does it move: a paused animation shows where it is.
    let html = "<style>@keyframes k{to{margin-left:100px}}p{animation:k 10s -5s linear paused both}</style><p>x";
    let still = "<style>p{margin-left:50px}</style><p>x";
    let (paused, still) = tokio::join!(engine.pdf(html), engine.pdf(still));
    assert_eq!(undated(&paused), undated(&still));
    engine.shutdown().await;
}

/// After one animation has ended, Chromium computes every style anew for the state of the next. With 10,000 of
/// them that took seconds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn animations_are_all_looked_at_before_one_is_ended() {
    need_chrome!();
    let engine = TestEngine::new(|_, _| {});
    let script = include_str!("../settle.js");
    let html = format!(
        "<!DOCTYPE html><title>x</title><style>{HIDDEN}p{{animation:show 9s}}</style><p>a<p>b<p>c<script>\
         let log = ''; const get = Object.getOwnPropertyDescriptor(Animation.prototype, 'playState').get;\
         Object.defineProperty(Animation.prototype, 'playState', {{ get() {{ log += 'l'; return get.call(this) }} }});\
         const finish = Animation.prototype.finish;\
         Animation.prototype.finish = function () {{ log += 'e'; finish.call(this) }};\
         ({script})(0, false).then(() => {{ document.title = log; done() }})</script>"
    );
    let pdf = engine.pdf_with(&html, signal("done")).await;
    assert_eq!(title(&pdf).as_deref(), Some("llleee"));
    engine.shutdown().await;
}

/// The engine's own scripts share the document with the page's, but nothing that these could replace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_cannot_break_the_wait() {
    need_chrome!();
    let engine = unrestricted();
    let server = HttpServer::start().await;
    server.map_slow("/image", "image/svg+xml", TALL, Duration::from_millis(500));
    let image = format!("<img src='{}/image'>", server.base_url());
    let moving = format!("<style>{HIDDEN}p{{animation:show 9s}}</style><p>shown</p>{image}");
    let still = engine
        .pdf(&format!(
            "<!DOCTYPE html><title>x</title><p>shown</p>{image}"
        ))
        .await;
    assert!(count_pages(&still) > 2);
    for (label, damage) in [
        ("nothing", ""),
        (
            "globals",
            "Promise = setTimeout = requestAnimationFrame = DocumentTimeline = undefined",
        ),
        (
            "prototypes",
            "for (const [kind, name] of [[Document, 'getAnimations'], [Animation, 'finish'], [Document, 'querySelectorAll'],\
             [Array, 'some'], [Array, 'filter'], [Array, 'flatMap'], [Promise, 'then'], [AnimationEffect, 'getComputedTiming']])\
             kind.prototype[name] = () => { throw 'broken' }",
        ),
        (
            "the document",
            "for (const name of ['fonts', 'images', 'getAnimations', 'querySelectorAll', 'readyState'])\
             Object.defineProperty(document, name, { value: { ready: new Promise(() => 0) } })",
        ),
        (
            "iteration",
            "Array.prototype[Symbol.iterator] = null; Object.prototype.then = () => { throw 'broken' }",
        ),
    ] {
        let html = format!("<!DOCTYPE html><title>x</title><script>{damage}</script>{moving}");
        let pdf = engine.pdf(&html).await;
        assert!(undated(&pdf) == undated(&still), "{label}");
    }
    // Elements whose names hide the document's own properties.
    let names = "<form name=fonts></form><form name=images></form><form name=getAnimations></form><form name=querySelectorAll></form>";
    let hidden = |document: &str| {
        document.replace(
            "<title>x</title>",
            &format!("<title>x</title><div style='display:none'>{names}</div>"),
        )
    };
    let html = hidden(&format!("<!DOCTYPE html><title>x</title>{moving}"));
    let expected = hidden(&format!(
        "<!DOCTYPE html><title>x</title><p>shown</p>{image}"
    ));
    let (pdf, expected) = tokio::join!(engine.pdf(&html), engine.pdf(&expected));
    assert!(count_pages(&pdf) > 2);
    assert_eq!(undated(&pdf), undated(&expected));
    engine.shutdown().await;
}

/// Whatever a document asks for before it is printed is reported, also if nothing waits for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_violation_is_lost() {
    need_chrome!();
    let engine = TestEngine::new(|_, _| {});
    let socket = "new WebSocket('ws://example.com/')";
    let requests = [
        socket,
        "fetch('http://example.com/').catch(() => 0)",
        "navigator.sendBeacon('http://example.com/', 'x')",
        "new Image().src = 'http://example.com/'",
        "document.head.append(Object.assign(document.createElement('link'), { rel: 'preload', as: 'image', href: 'http://example.com/' }))",
    ];
    let occasions = [
        "{}",
        "onload = () => { {} }",
        "onload = () => queueMicrotask(() => { {} })",
        "requestAnimationFrame(() => { {} })",
        "document.fonts.ready.then(() => { {} })",
    ];
    // While it prints, the page itself reports a WebSocket. Requests take another way through the browser,
    // and may be overtaken by the PDF.
    let late = [
        "onbeforeprint = () => { {} }",
        "onafterprint = () => { {} }",
    ];
    let documents = requests
        .iter()
        .flat_map(|request| occasions.map(|occasion| occasion.replace("{}", request)))
        .chain(late.map(|occasion| occasion.replace("{}", socket)));
    for script in documents {
        let html = format!("<p>x<script>{script}</script>");
        let error = engine
            .convert(&html, PdfOptions::default())
            .await
            .expect_err(&script);
        assert_eq!(error.kind, Kind::PolicyDenied, "{script}");
    }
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
        // Chromium compiles these without a name.
        "<iframe src='javascript:1'></iframe>".to_owned(),
        "<iframe src='javascript:('></iframe>".to_owned(),
    ] {
        let (page, lease) = engine.browsers().open_page().await.unwrap();
        page.hold_still(page.window().unwrap()).await.unwrap();
        let loaded = async {
            page.set_content(html.clone()).await?;
            page.settle(true, Life::None, false).await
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
    assert_eq!(engine.health("browser").await.status, HealthStatus::Healthy);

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

/// The price of `Browser:Transport=WebSocket`: a message that is too long ends the connection all documents
/// share. A new browser takes the next ones.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn over_a_web_socket_a_message_that_is_too_long_harms_everybody() {
    need_chrome!();
    let engine = TestEngine::new(|options, _| {
        options.browser.transport = BrowserTransport::WebSocket;
        options.browser.max_process_memory = Some(0);
        options.concurrency.max_concurrent_conversions = 2;
    });
    engine.pdf("<p>Start</p>").await;
    let greedy = "<script>setTimeout(() => fetch('data:,' + 'x'.repeat(80e6)), 1000)</script>";
    let (greedy, modest) = tokio::join!(
        engine.convert(greedy, signal("never")),
        engine.convert("<p>modest</p>", signal("never"))
    );
    for error in [greedy.unwrap_err(), modest.unwrap_err()] {
        assert_eq!(error.kind, Kind::BrowserUnavailable, "{error}");
    }
    assert!(is_pdf(&engine.pdf("<p>After</p>").await));
    assert_eq!(engine.browsers().launches(), 2);
    engine.shutdown().await;
}

/// A document that takes all the memory it can get ends itself, and nothing else. Linux only.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_document_that_needs_too_much_memory_fails_alone() {
    const LIMIT: i64 = 400 * 1024 * 1024;
    need_chrome!(AT_ONCE);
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

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_main_process_has_a_limit_of_its_own_and_nothing_dumps_its_memory() {
    need_chrome!(AT_ONCE);
    let options = BrowserOptions {
        no_sandbox: std::env::var_os("REPORTS_TEST_SANDBOX").is_none(),
        disable_dev_shm_usage: true,
        startup_timeout: TimeSpan::from_secs(60),
        ..BrowserOptions::default()
    };
    let limits = MemoryLimits {
        page: None,
        browser: Some(640 * 1024 * 1024),
    };
    // As on GitHub's machines. The browser's threads would take twice the memory.
    let stack = rustix::process::Resource::Stack;
    let usual = rustix::process::getrlimit(stack);
    let doubled = rustix::process::Rlimit {
        current: Some(16 * 1024 * 1024),
        ..usual
    };
    rustix::process::setrlimit(stack, doubled).unwrap();
    let process = BrowserProcess::launch(&options, limits, true, &CancellationToken::new())
        .await
        .unwrap();
    let limit_of = |id: &str, name: &str| {
        let limits = std::fs::read_to_string(format!("/proc/{id}/limits")).unwrap();
        let line = limits.lines().find_map(|line| line.strip_prefix(name));
        let values: Vec<_> = line.unwrap().split_whitespace().take(2).collect();
        values.join(" ")
    };
    let main = process.id().to_string();
    assert_eq!(limit_of(&main, "Max data size"), "671088640 671088640");
    assert_eq!(limit_of(&main, "Max core file size"), "1 1");
    let stack = limit_of(&main, "Max stack size");
    assert!(stack.starts_with("8388608 "), "{stack}");
    let others = processes_mentioning("--type=");
    assert!(others.len() >= 3, "{others:?}");
    for other in others {
        let id = other.split_whitespace().next().unwrap();
        assert_eq!(limit_of(id, "Max core file size"), "1 1", "{other}");
        assert_ne!(limit_of(id, "Max data size"), "671088640 671088640");
    }
    process.dispose().await;
}

/// How many multicast packets this machine has sent, where the system tells.
fn multicast_packets() -> Option<u64> {
    let counters = std::fs::read_to_string("/proc/net/netstat").ok()?;
    let mut lines = counters.lines().filter(|line| line.starts_with("IpExt:"));
    let (names, values) = (lines.next()?, lines.next()?);
    let index = names.split(' ').position(|name| name == "OutMcastPkts")?;
    values.split(' ').nth(index)?.parse().ok()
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
    let convert = futures_util::future::join_all(documents.iter().map(|html| engine.pdf(html)));
    let (pdfs, ()) = tokio::join!(
        convert,
        eventually("every slot is taken", || engine.limiter().active() == 4)
    );
    assert!(pdfs.iter().all(|pdf| is_pdf(pdf)));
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
            options.browser.extra_arguments = [
                "--disable-popup-blocking",
                // The engine's own rules hold all the same.
                "--disable-features=Translate",
                "--enable-features=WebRtcHideLocalIpsWithMdns",
            ]
            .map(str::to_owned)
            .into();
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
        let multicast = multicast_packets();
        assert!(engine.convert(&webrtc, signal("pdfReady")).await.is_ok());
        assert_eq!(multicast_packets(), multicast, "WebRTC announced itself");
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
    let limits = MemoryLimits::default();
    let process = BrowserProcess::launch(&options, limits, true, &CancellationToken::new())
        .await
        .unwrap();
    process.pipe().unwrap().close();
    let exit = tokio::time::timeout(Duration::from_secs(20), process.exited()).await;
    process.dispose().await;
    assert!(exit.is_ok(), "the browser kept running");
}
