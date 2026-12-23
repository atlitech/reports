//! The HTTP contract of `POST /convert`, without a browser.

mod support;

use std::time::Duration;

use reports_core::{ConversionErrorKind, PageOrientation, PaperSize, TimeSpan};
use serde_json::json;
use support::{FakeConverter, TestServer, problem, send};

#[tokio::test]
async fn conversion_errors_are_problems_with_their_status() {
    for (kind, status, retry_after) in [
        (ConversionErrorKind::InvalidRequest, 400, None),
        (ConversionErrorKind::PolicyDenied, 422, None),
        (ConversionErrorKind::SignalTimeout, 422, None),
        (ConversionErrorKind::Busy, 503, Some("1")),
        (ConversionErrorKind::BrowserUnavailable, 503, Some("5")),
        (ConversionErrorKind::Timeout, 504, None),
        (ConversionErrorKind::RenderFailed, 500, None),
    ] {
        let server = TestServer::open(FakeConverter::fails(kind, "It failed."), &[]).await;
        let response = server.post(r#"{"html":"<p>x</p>"}"#).await;
        let found = response
            .headers()
            .get("retry-after")
            .map(|value| value.to_str().unwrap());
        assert_eq!(found, retry_after);
        // Another server may have room.
        let closes = response.headers().get("connection").is_some();
        assert_eq!(closes, status == 503);
        let body = problem(response, status, kind.as_str()).await;
        assert_eq!(body["detail"], "It failed.");
        server.stop().await;
    }
}

#[tokio::test]
async fn a_pdf_streams_back_as_an_attachment() {
    let converter = FakeConverter::new(async |_, sink, _| {
        send(&sink, "%PDF-1.7 ").await?;
        send(&sink, "body %%EOF").await
    });
    let server = TestServer::open(converter, &[]).await;
    let response = server.post(r#"{"html":"<p>x</p>"}"#).await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "application/pdf");
    assert_eq!(
        response.headers()["content-disposition"],
        "attachment; filename=output.pdf; filename*=UTF-8''output.pdf"
    );
    assert_eq!(response.headers()["transfer-encoding"], "chunked");
    assert_eq!(response.text().await.unwrap(), "%PDF-1.7 body %%EOF");
    server.stop().await;
}

/// The first chunk arrives while the conversion still runs.
#[tokio::test]
async fn chunks_are_sent_as_they_come() {
    let converter = FakeConverter::new(async |_, sink, cancel| {
        send(&sink, "%PDF-").await?;
        cancel.cancelled().await;
        Err(support::canceled())
    });
    let server = TestServer::open(converter, &[]).await;
    let mut response = server.post(support::SAFE).await;
    assert_eq!(response.chunk().await.unwrap().unwrap(), "%PDF-");
    drop(response);
    server.stop().await;
}

#[tokio::test]
async fn a_failure_after_the_first_byte_breaks_the_response_off() {
    for panics in [false, true] {
        let converter = FakeConverter::new(move |_, sink, _| async move {
            send(&sink, vec![b'x'; 64 * 1024]).await?;
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(!panics, "the converter broke");
            Err(reports_core::ConversionError::new(
                ConversionErrorKind::BrowserUnavailable,
                "The browser died.",
            ))
        });
        let server = TestServer::open(converter, &[]).await;
        let response = server.post(r#"{"html":"<p>x</p>"}"#).await;
        assert_eq!(response.status(), 200);
        assert!(
            response.bytes().await.is_err(),
            "a complete body must not arrive"
        );

        for version in ["1.0", "1.1"] {
            let request = format!(
                "POST /convert HTTP/{version}\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: 15\r\n\r\n{}",
                support::SAFE
            );
            let response = server.raw(request.as_bytes()).await;
            // Without chunks the close itself would look like the end.
            assert!(response.reset || version == "1.1");
            assert!(!response.text.ends_with("0\r\n\r\n"));
        }
        server.stop().await;
    }
}

#[tokio::test]
async fn blank_html_never_reaches_the_converter() {
    let converter = FakeConverter::succeeds();
    let server = TestServer::open(converter.clone(), &[]).await;
    for body in [
        r#"{"html":"   "}"#,
        r#"{"html":null}"#,
        r#"{"html":"\u00a0\n"}"#,
    ] {
        let body = problem(server.post(body).await, 400, "InvalidRequest").await;
        assert_eq!(body["title"], "The conversion request is invalid.");
        assert_eq!(body["detail"], "HTML content is required.");
    }
    assert_eq!(converter.calls(), 0);
    server.stop().await;
}

#[tokio::test]
async fn bodies_that_are_not_conversion_requests_are_bad_requests() {
    let converter = FakeConverter::succeeds();
    let server = TestServer::open(converter.clone(), &[]).await;
    for (body, path) in [
        ("not json", Some("$")),
        (r#"{"html":"<p>x</p>" "#, Some("$")),
        ("", None),
        ("null", None),
        ("[]", Some("$")),
        (r#"{"options":{"paperSize":"a4"}}"#, Some("$")),
        (r#"{"html":5}"#, Some("$.html")),
        (
            r#"{"html":"<p>x</p>","options":{"scale":"large"}}"#,
            Some("$.options.scale"),
        ),
        (r#"{"html":"<p>a</p>","html":"<p>b</p>"}"#, Some("$.html")),
        (r#"{"html":"<p>a</p>","Html":"<p>b</p>"}"#, Some("$.Html")),
        (
            r#"{"html":"<p>x</p>","options":{"scale":1,"scale":2}}"#,
            Some("$.options.scale"),
        ),
    ] {
        let problem = problem(server.post(body).await, 400, "InvalidRequest").await;
        let detail = problem["detail"].as_str().unwrap();
        assert!(
            detail.starts_with("The request body is not a conversion request."),
            "{detail}"
        );
        if let Some(path) = path {
            assert_eq!(problem["title"], "One or more validation errors occurred.");
            let errors = problem["errors"].as_object().unwrap();
            assert_eq!(errors.keys().collect::<Vec<_>>(), [path], "{body}");
            assert!(errors[path][0].is_string());
        } else {
            assert_eq!(problem["title"], "Bad Request");
            assert!(problem.get("errors").is_none());
        }
    }
    assert_eq!(converter.calls(), 0);
    server.stop().await;
}

#[tokio::test]
async fn bodies_that_are_not_json_are_unsupported() {
    let converter = FakeConverter::succeeds();
    let server = TestServer::open(converter.clone(), &[]).await;
    for content_type in [Some("text/plain"), None] {
        let mut request = server
            .client
            .post(server.url("/convert"))
            .body(support::SAFE);
        if let Some(content_type) = content_type {
            request = request.header("Content-Type", content_type);
        }
        let body = problem(request.send().await.unwrap(), 415, "InvalidRequest").await;
        assert!(
            body["detail"]
                .as_str()
                .unwrap()
                .contains("Content-Type: application/json")
        );
    }
    assert_eq!(converter.calls(), 0);
    server.stop().await;
}

/// The limit holds for a declared length and for a chunked body, and the client gets to read the
/// answer although it is still sending.
#[tokio::test]
async fn a_body_over_the_limit_is_refused_with_a_readable_answer() {
    let converter = FakeConverter::succeeds();
    let server = TestServer::open(
        converter.clone(),
        &["--Kestrel:Limits:MaxRequestBodySize=1000"],
    )
    .await;
    assert_eq!(server.post(support::SAFE).await.status(), 200);
    let large = format!(r#"{{"html":"{}"}}"#, "x".repeat(8 * 1024 * 1024));
    let declared = server.post(large.clone()).await;
    let body = problem(declared, 413, "InvalidRequest").await;
    assert_eq!(
        body["detail"],
        "The request body is larger than the server accepts."
    );

    let chunked = format!(
        "POST /convert HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{large}\r\n0\r\n\r\n",
        large.len()
    );
    let response = server.raw(chunked.as_bytes()).await;
    assert!(
        response.text.starts_with("HTTP/1.1 413 "),
        "{}",
        response.text
    );
    assert_eq!(converter.calls(), 1);
    server.stop().await;
}

#[tokio::test]
async fn a_panic_is_a_server_error_without_details() {
    let converter = FakeConverter::new(async |_, _, _| panic!("Internal state."));
    let server = TestServer::open(converter, &[]).await;
    let response = server.post(r#"{"html":"<p>x</p>"}"#).await;
    assert_eq!(response.headers()["cache-control"], "no-cache,no-store");
    let body = problem(response, 500, "RenderFailed").await;
    assert_eq!(body["title"], "Internal Server Error");
    assert!(!body.to_string().contains("Internal state."));
    server.stop().await;
}

#[tokio::test]
async fn a_canceled_conversion_answers_499_without_a_body() {
    let server =
        TestServer::open(FakeConverter::fails(ConversionErrorKind::Canceled, ""), &[]).await;
    let response = server.post(r#"{"html":"<p>x</p>"}"#).await;
    assert_eq!(response.status().as_u16(), 499);
    assert!(response.headers().get("content-type").is_none());
    assert_eq!(response.text().await.unwrap(), "");
    server.stop().await;
}

#[tokio::test]
async fn requests_for_no_endpoint_are_problems_too() {
    let server = TestServer::open(FakeConverter::succeeds(), &[]).await;
    let get = |path: &str| server.client.get(server.url(path)).send();
    let body = problem(get("/nowhere").await.unwrap(), 404, "InvalidRequest").await;
    assert_eq!(body["title"], "Not Found");
    assert_eq!(
        body["type"],
        "https://tools.ietf.org/html/rfc9110#section-15.5.5"
    );
    assert!(body.get("detail").is_none());
    let response = get("/convert").await.unwrap();
    assert_eq!(response.headers()["allow"], "POST");
    problem(response, 405, "InvalidRequest").await;
    problem(get("/tenants/a").await.unwrap(), 404, "InvalidRequest").await;
    server.stop().await;
}

#[tokio::test]
async fn options_reach_the_converter() {
    let converter = FakeConverter::succeeds();
    let server = TestServer::open(converter.clone(), &[]).await;
    let convert = async |options: serde_json::Value| {
        let body = json!({"html": "<p>x</p>", "options": options}).to_string();
        assert_eq!(server.post(body).await.status(), 200);
        converter.options()
    };

    let options = convert(json!({
        "orientation": "LANDSCAPE", "paperSize": "a4", "waitForSignal": "ready",
        "waitTimeoutSeconds": 5, "pageRanges": "1-2", "scale": 1.5, "printBackground": false,
        "margins": {"top": 1}, "headerTemplate": "h", "displayHeaderFooter": true,
        "preferCSSPageSize": true,
    }))
    .await;
    assert_eq!(options.orientation, PageOrientation::Landscape);
    assert_eq!(options.paper_size, PaperSize::A4);
    assert_eq!(options.wait_for_signal.as_deref(), Some("ready"));
    assert_eq!(options.wait_timeout, TimeSpan::from_secs(5));
    assert_eq!(options.page_ranges.as_deref(), Some("1-2"));
    assert!((options.scale - 1.5).abs() < f64::EPSILON);
    assert_eq!((options.margins.top, options.margins.left), (1.0, 0.4));
    assert_eq!(options.header_template.as_deref(), Some("h"));
    assert!(!options.print_background && options.display_header_footer);
    assert!(options.prefer_css_page_size && options.generate_tagged_pdf);

    let options = convert(json!({
        "paperSize": "a4", "paperWidth": 5.5, "paperHeight": 7.25, "generateTaggedPdf": false,
        "waitForSignal": "ready", "waitTimeoutSeconds": -0.001,
    }))
    .await;
    let custom = PaperSize {
        width: 5.5,
        height: 7.25,
    };
    assert_eq!(options.paper_size, custom);
    assert!(!options.generate_tagged_pdf);
    assert!(options.wait_timeout.is_infinite());

    let options = convert(json!({"paperSize": "Legal", "generateTaggedPdf": null})).await;
    assert_eq!(options.paper_size, PaperSize::LEGAL);
    assert!(options.generate_tagged_pdf);
    // The limits themselves.
    for scale in [0.1, 2.0] {
        let signal = "é".repeat(256);
        let options = convert(json!({"scale": scale, "waitForSignal": signal})).await;
        assert!((options.scale - scale).abs() < f64::EPSILON);
        assert_eq!(options.wait_for_signal, Some(signal));
    }
    let options = convert(json!({"waitTimeoutSeconds": 4_294_967})).await;
    assert_eq!(options.wait_timeout, TimeSpan::from_secs(4_294_967));
    server.stop().await;
}

#[tokio::test]
async fn invalid_options_never_reach_the_converter() {
    const PAPER: &str =
        "paperWidth and paperHeight must be set together, in inches, and be greater than zero.";
    const PAPER_RANGE: &str = "paperWidth and paperHeight must be between 0.01 and 910 inches.";
    const SCALE: &str = "scale must be between 0.1 and 2.";
    const MARGINS: &str = "Margins must be finite, in inches, and not negative.";
    const NO_ROOM: &str = "The margins leave no room for content. On this page, left and right together must be less than 8.5 inches, and top and bottom together less than 11.";
    const RANGES: &str = "pageRanges must be page numbers and ranges, counted from 1 and separated by commas, such as '1-5, 8, 11-'.";
    const WAIT: &str = "waitTimeoutSeconds must be between 0 and 4294967 seconds (about 49 days), or -0.001 to wait until the request is canceled.";
    let converter = FakeConverter::succeeds();
    let server = TestServer::open(converter.clone(), &[]).await;
    let long_signal = format!(r#""waitForSignal":"{}""#, "x".repeat(257));
    for (options, detail) in [
        (
            r#""orientation":"sideways""#,
            "Unknown orientation 'sideways'. Use portrait or landscape.",
        ),
        (
            r#""orientation":"""#,
            "Unknown orientation ''. Use portrait or landscape.",
        ),
        (
            r#""paperSize":"tabloid""#,
            "Unknown paper size 'tabloid'. Use letter, legal, a4, or a3, or set paperWidth and paperHeight.",
        ),
        (r#""paperWidth":5"#, PAPER),
        (r#""paperHeight":7"#, PAPER),
        (r#""paperWidth":0,"paperHeight":7"#, PAPER),
        (r#""paperWidth":"NaN","paperHeight":7"#, PAPER),
        (r#""paperWidth":5,"paperHeight":-1"#, PAPER),
        (r#""paperWidth":1e400,"paperHeight":7"#, PAPER_RANGE),
        (r#""paperWidth":5,"paperHeight":911"#, PAPER_RANGE),
        (r#""paperWidth":1e-20,"paperHeight":7"#, PAPER_RANGE),
        (r#""scale":0.09"#, SCALE),
        (r#""scale":9"#, SCALE),
        (r#""scale":-1"#, SCALE),
        (r#""scale":"NaN""#, SCALE),
        (r#""scale":1e400"#, SCALE),
        (r#""margins":{"top":-0.1}"#, MARGINS),
        (r#""margins":{"right":"NaN"}"#, MARGINS),
        (r#""margins":{"left":"Infinity"}"#, MARGINS),
        (r#""margins":{"left":8.1}"#, NO_ROOM),
        (r#""margins":{"top":5,"bottom":6}"#, NO_ROOM),
        (r#""pageRanges":"0""#, RANGES),
        (r#""pageRanges":"5-2""#, RANGES),
        (r#""pageRanges":"one""#, RANGES),
        (
            &long_signal,
            "waitForSignal must be at most 256 characters long.",
        ),
        (r#""waitTimeoutSeconds":1e12"#, WAIT),
        (r#""waitTimeoutSeconds":-4294968"#, WAIT),
        (r#""waitTimeoutSeconds":1.7976931348623157e308"#, WAIT),
        (r#""waitTimeoutSeconds":"NaN""#, WAIT),
        (r#""waitTimeoutSeconds":"-Infinity""#, WAIT),
    ] {
        let response = server
            .post(format!(r#"{{"html":"x","options":{{{options}}}}}"#))
            .await;
        assert_eq!(
            problem(response, 400, "InvalidRequest").await["detail"],
            detail
        );
    }
    assert_eq!(converter.calls(), 0);
    server.stop().await;
}

/// Kestrel's own refusals: no body, and the connection closes.
#[tokio::test]
async fn heads_over_the_limits_are_refused() {
    let server =
        TestServer::open(FakeConverter::succeeds(), &["--AllowedHosts=reports.test"]).await;
    let line = format!(
        "GET /{} HTTP/1.1\r\nHost: reports.test\r\n\r\n",
        "a".repeat(9000)
    );
    let header = format!(
        "GET / HTTP/1.1\r\nHost: reports.test\r\nX: {}\r\n\r\n",
        "a".repeat(40_000)
    );
    let count = format!(
        "GET / HTTP/1.1\r\nHost: reports.test\r\n{}\r\n",
        "X: 1\r\n".repeat(100)
    );
    for (request, status) in [
        (line.as_str(), 414),
        (&header, 431),
        (&count, 431),
        ("GET / HTTP/1.1\r\n\r\n", 400),
        (
            "GET /health/live HTTP/1.1\r\nHost: other.test\r\nConnection: close\r\n\r\n",
            400,
        ),
        (
            "GET /health/live HTTP/1.1\r\nHost: reports.test\r\nConnection: close\r\n\r\n",
            200,
        ),
    ] {
        let response = server.raw(request.as_bytes()).await;
        assert!(
            response.text.starts_with(&format!("HTTP/1.1 {status} ")),
            "{}",
            response.text
        );
    }
    server.stop().await;
}

/// Shutdown lets a conversion finish, and cuts off one that takes longer than it may.
#[tokio::test]
async fn shutdown_drains_within_its_budget() {
    for (budget, completes) in [("00:00:10", true), ("00:00:00.100", false)] {
        let converter = FakeConverter::new(async |_, sink, _| {
            send(&sink, "%PDF-").await?;
            tokio::time::sleep(Duration::from_millis(500)).await;
            send(&sink, "%%EOF").await
        });
        let timeout = format!("--HostOptions:ShutdownTimeout={budget}");
        let server = TestServer::open(converter, &[&timeout]).await;
        let response = server.post(support::SAFE).await;
        let address = server.address;
        let started = std::time::Instant::now();
        let stopping = tokio::spawn(server.into_running().shutdown());
        let body = response.text().await;
        stopping.await.unwrap();
        assert_eq!(body.ok().as_deref() == Some("%PDF-%%EOF"), completes);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(
            tokio::net::TcpStream::connect(address).await.is_err(),
            "it no longer listens"
        );
    }
}

/// The failure races the response's start, and the client never sees a complete PDF or a hang.
#[tokio::test(flavor = "multi_thread")]
async fn a_failure_right_behind_the_first_chunk_is_never_lost() {
    let converter = FakeConverter::new(async |call, sink, _| {
        send(&sink, vec![b'x'; 200_000]).await?;
        for _ in 0..call % 7 {
            tokio::task::yield_now().await;
        }
        Err(support::canceled())
    });
    let server = TestServer::open(converter, &[]).await;
    for round in 0..500 {
        let request = async {
            match server.convert(support::SAFE, "").send().await {
                Ok(response) if response.status() == 200 => response.bytes().await.is_err(),
                Ok(response) => response.status().as_u16() == 499,
                Err(_) => true,
            }
        };
        let broken = tokio::time::timeout(Duration::from_secs(10), request).await;
        assert_eq!(broken.ok(), Some(true), "round {round}");
    }
    server.stop().await;
}

/// Asks for a PDF, reads its first bytes, and then stops reading.
async fn stalled_client(server: &TestServer, version: &str) -> tokio::net::TcpStream {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(16 * 1024).unwrap();
    let mut stream = socket.connect(server.address).await.unwrap();
    let head = format!(
        "POST /convert HTTP/{version}\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: 15\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(support::SAFE.as_bytes()).await.unwrap();
    let mut start = [0; 15];
    stream.read_exact(&mut start).await.unwrap();
    assert!(start.ends_with(b" 200 OK"), "{start:?}");
    stream
}

/// Reads to the end: how much came, and whether it ended in a reset.
async fn read_rest(mut stream: tokio::net::TcpStream) -> (Vec<u8>, bool) {
    use tokio::io::AsyncReadExt as _;

    let mut bytes = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(20), stream.read_to_end(&mut bytes));
    let reset = read.await.expect("the connection ends").is_err();
    (bytes, reset)
}

/// More than the sockets of a connection buffer, in one chunk, so the converter is done at once.
fn large_pdf() -> std::sync::Arc<FakeConverter> {
    FakeConverter::new(async |_, sink, _| send(&sink, vec![b'x'; 32 << 20]).await)
}

#[tokio::test]
async fn a_client_that_stops_reading_keeps_its_place_until_the_deadline() {
    let server = TestServer::open(
        large_pdf(),
        &[
            "--ReportsServer:Limits:MaxConcurrentRequestsPerCaller=1",
            "--ReportsServer:Limits:RequestTimeout=00:00:02",
        ],
    )
    .await;
    let stalled = stalled_client(&server, "1.1").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    problem(server.post(support::SAFE).await, 429, "Busy").await;

    let freed = support::eventually(Duration::from_secs(10), async || {
        let response = server.post(support::SAFE).await;
        response.status() == 200 && response.bytes().await.unwrap().len() == 32 << 20
    });
    assert!(freed.await);
    let (bytes, _) = read_rest(stalled).await;
    assert!(bytes.len() < 32 << 20, "{}", bytes.len());
    assert!(!bytes.ends_with(b"0\r\n\r\n"));
    server.stop().await;
}

#[tokio::test]
async fn a_client_slower_than_the_minimum_rate_is_cut_off() {
    let server = TestServer::open(
        large_pdf(),
        &[
            "--Kestrel:Limits:MinResponseDataRate:BytesPerSecond=1000000000",
            "--Kestrel:Limits:MinResponseDataRate:GracePeriod=00:00:01.1",
            "--ReportsServer:Limits:MaxConcurrentRequestsPerCaller=1",
        ],
    )
    .await;
    let stalled = stalled_client(&server, "1.0").await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(server.post(support::SAFE).await.status(), 200);
    let (bytes, reset) = read_rest(stalled).await;
    assert!(reset && bytes.len() < 32 << 20, "{} {reset}", bytes.len());
    server.stop().await;
}

/// HTTP/1.0 has no framing, so a plain close would pass for the end of the PDF.
#[tokio::test]
async fn a_forced_shutdown_resets_an_unframed_response() {
    let server = TestServer::open(large_pdf(), &["--HostOptions:ShutdownTimeout=00:00:01"]).await;
    let stalled = stalled_client(&server, "1.0").await;
    server.stop().await;
    let (bytes, reset) = read_rest(stalled).await;
    assert!(reset && bytes.len() < 32 << 20, "{} {reset}", bytes.len());
}

/// A browser that hangs takes its time to give a page back, whatever the request's deadline says.
#[tokio::test]
async fn at_the_deadline_the_answer_does_not_wait_for_the_conversion() {
    let unwound = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = std::sync::Arc::clone(&unwound);
    let converter = FakeConverter::new(move |call, sink, cancel| {
        let count = std::sync::Arc::clone(&count);
        async move {
            // The second one hangs in the middle of its PDF.
            if call == 2 {
                send(&sink, "%PDF-").await?;
            }
            cancel.cancelled().await;
            tokio::time::sleep(Duration::from_secs(3)).await;
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            drop(sink);
            Err(support::canceled())
        }
    });
    let server = TestServer::open(
        converter.clone(),
        &[
            "--ReportsServer:Limits:MaxConcurrentRequestsPerCaller=1",
            "--ReportsServer:Limits:RequestTimeout=00:00:00.500",
        ],
    )
    .await;
    let started = std::time::Instant::now();
    problem(server.post(support::SAFE).await, 504, "Timeout").await;
    // The caller's only place is free again.
    let response = server.post(support::SAFE).await;
    assert_eq!(response.status(), 200);
    assert!(response.bytes().await.is_err(), "it is broken off");
    problem(server.post(support::SAFE).await, 504, "Timeout").await;
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(converter.calls(), 3);
    let finished = support::eventually(Duration::from_secs(10), async || {
        unwound.load(std::sync::atomic::Ordering::SeqCst) == 3
    });
    assert!(finished.await, "every conversion was awaited");
    server.stop().await;
}
