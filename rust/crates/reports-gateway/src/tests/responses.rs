use std::sync::atomic::{AtomicUsize, Ordering};

use reports_hosting::test_support::{closed_url, response};

use super::*;

const PROBLEM: &str = "application/problem+json";

async fn answer(status: &'static str, content_type: &'static str, body: Vec<u8>) -> Answer {
    let headers = [("Content-Type", content_type), ("Retry-After", "3600")];
    let server = FakeServer::answering(status, &headers, &body).await;
    let under = Harness::start(&one_tenant(&server.url()));
    under.convert().await
}

/// A renderer that sends `start` and then runs `rest`.
async fn started<F, R>(start: &'static str, rest: F) -> FakeServer
where
    F: Fn(Exchange) -> R + Send + Sync + 'static,
    R: Future<Output = ()> + Send + 'static,
{
    let rest = Arc::new(rest);
    FakeServer::start(move |mut exchange| {
        let rest = rest.clone();
        async move {
            exchange.send(start.as_bytes()).await;
            rest(exchange).await;
        }
    })
    .await
}

const CHUNKED: &str = "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nTransfer-Encoding: chunked\r\n\r\n10\r\n%PDF-1.7 started\r\n";

#[tokio::test]
async fn a_pdf_streams_through() {
    let pdf: &'static str = format!("%PDF-1.7 {} %%EOF", "x".repeat(300_000)).leak();
    let server = pdf_renderer(pdf).await;
    let under = Harness::start(&one_tenant(&server.url()));
    assert_eq!(under.convert().await.pdf(), pdf);
    let logged = under.logs.all();
    assert!(logged.iter().all(|entry| !entry.target.starts_with("Atli")));

    // Chunked, with the prefix split over chunks.
    let server = started(
        "HTTP/1.1 200 OK\r\nContent-Type: Application/PDF; v=1\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n%P\r\n",
        |mut exchange| async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            exchange.send(b"7\r\nDF-1.7!\r\n0\r\n\r\n").await;
        },
    )
    .await;
    let under = Harness::start(&one_tenant(&server.url()));
    assert_eq!(under.convert().await.pdf(), "%PDF-1.7!");
}

#[tokio::test]
async fn a_200_that_is_not_a_pdf_fails_before_anything_is_sent() {
    for (content_type, body) in [
        ("text/html", "%PDF-1.7 with the wrong type"),
        ("application/octet-stream", "%PDF-1.7 with the wrong type"),
        ("application/pdf", "<html>not a pdf</html>"),
        ("application/pdf", "%PD"),
        ("application/pdf", ""),
    ] {
        let headers = [("Content-Type", content_type)];
        let server = FakeServer::answering("200 OK", &headers, body.as_bytes()).await;
        let under = Harness::start(&one_tenant(&server.url()));
        let problem = under.convert().await.expect(500, "RenderFailed", None);
        assert_eq!(
            problem.detail,
            "The tenant's renderer did not answer with a PDF."
        );
        under.logs.single(46);
    }
    // Ends with the connection, so a body cut short would look complete.
    let server = started(
        "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\n\r\n%PDF-1.7 unframed",
        |_| async {},
    )
    .await;
    let under = Harness::start(&one_tenant(&server.url()));
    under.convert().await.expect(500, "RenderFailed", None);
    assert_eq!(
        under.logs.single(46).get("Reason"),
        Some("its length is not framed")
    );
}

#[tokio::test]
async fn a_pdf_declared_over_the_limit_fails_before_anything_is_sent() {
    let pdf: &'static str = format!("%PDF-{}", "x".repeat(4091)).leak();
    let server = pdf_renderer(pdf).await;
    let mut settings = one_tenant(&server.url());
    settings.push("MaxPdfBytes=1024".into());
    let under = Harness::start(&settings);
    let problem = under.convert().await.expect(500, "RenderFailed", None);
    assert_eq!(problem.detail, "The PDF is larger than the gateway relays.");
    under.logs.single(47);
}

#[tokio::test]
async fn a_pdf_that_fails_after_it_started_is_never_complete() {
    use ConversionErrorKind as Kind;
    let over = started(CHUNKED, |mut exchange| async move {
        let more = format!("1000\r\n{}\r\n0\r\n\r\n", "x".repeat(4096));
        exchange.send(more.as_bytes()).await;
    });
    let cut_chunked = started(CHUNKED, |_| async {});
    let cut_length = started(
        "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: 1000\r\n\r\n%PDF-1.7 started",
        |_| async {},
    );
    let hung = started(
        CHUNKED,
        |mut exchange| async move { exchange.closed().await },
    );
    for (server, kind, event) in [
        (over.await, Kind::RenderFailed, 47),
        (cut_chunked.await, Kind::BrowserUnavailable, 48),
        (cut_length.await, Kind::BrowserUnavailable, 48),
        (hung.await, Kind::Timeout, 49),
    ] {
        let mut settings = one_tenant(&server.url());
        settings.push("MaxPdfBytes=1024".into());
        settings.push("RendererTimeout=00:00:02".into());
        let under = Harness::start(&settings);
        assert_eq!(under.convert().await, Answer::Aborted(kind));
        under.logs.single(event);
        // Nothing is resent once an answer came.
        assert_eq!(server.requests().len(), 1);
    }
}

/// A renderer that never answers, and tells when the gateway has closed the connection.
async fn hanging() -> (FakeServer, Arc<AtomicUsize>) {
    let closed = Arc::new(AtomicUsize::new(0));
    let seen = closed.clone();
    let server = FakeServer::start(move |mut exchange| {
        let seen = seen.clone();
        async move {
            exchange.closed().await;
            seen.fetch_add(1, Ordering::SeqCst);
        }
    })
    .await;
    (server, closed)
}

#[tokio::test]
async fn a_renderer_past_its_deadline_is_a_timeout_and_its_request_is_canceled() {
    let (server, closed) = hanging().await;
    let mut settings = one_tenant(&server.url());
    settings.push("RendererTimeout=00:00:01".into());
    let under = Harness::start(&settings);
    let problem = under.convert().await.expect(504, "Timeout", None);
    assert_eq!(
        problem.detail,
        "The tenant's renderer did not finish the conversion in time."
    );
    assert_eq!(
        under.logs.single(49).message(),
        "The renderer of tenant acme did not finish within 1 s."
    );
    eventually("the request ends", || closed.load(Ordering::SeqCst) == 1).await;
}

#[tokio::test]
async fn a_caller_that_goes_away_cancels_the_renderer_request() {
    let (server, closed) = hanging().await;
    let under = Harness::start(&one_tenant(&server.url()));
    // The server's token, then a dropped receiver.
    let conversion = under.send("anonymous", &[], "x");
    eventually("the request", || server.requests().len() == 1).await;
    conversion.cancel.cancel();
    assert_eq!(conversion.collect().await, Answer::Empty(499));

    let Conversion { chunks, result, .. } = under.send("anonymous", &[], "x");
    eventually("the request", || server.requests().len() == 2).await;
    drop(chunks);
    assert!(result.await.unwrap().is_err());
    eventually("both end", || closed.load(Ordering::SeqCst) == 2).await;
}

#[tokio::test]
#[expect(clippy::too_many_lines, reason = "one row per answer")]
async fn renderer_errors_become_the_callers_problem() {
    const FAILED: &str = "The tenant's renderer could not convert the document.";
    const UNAVAILABLE: &str = "The tenant's renderer is unavailable.";
    const JSON: &str = "application/json; charset=utf-8";
    for (from, content_type, body, status, kind, detail, retry_after) in [
        (
            "400 Bad Request",
            PROBLEM,
            r#"{"kind":"InvalidRequest","detail":"Unknown orientation 'sideways'."}"#,
            400,
            "InvalidRequest",
            "Unknown orientation 'sideways'.",
            None,
        ),
        (
            "422 Unprocessable",
            PROBLEM,
            r#"{"kind":"SignalTimeout","detail":"The page never called pdfReady."}"#,
            422,
            "SignalTimeout",
            "The page never called pdfReady.",
            None,
        ),
        (
            "422 Unprocessable",
            PROBLEM,
            r#"{"kind":"PolicyDenied","detail":"The document fetched an external asset."}"#,
            422,
            "PolicyDenied",
            "The document fetched an external asset.",
            None,
        ),
        (
            "400 Bad Request",
            PROBLEM,
            r#"{"kind":"InvalidRequest"}"#,
            400,
            "InvalidRequest",
            "The tenant's renderer rejected the request.",
            None,
        ),
        (
            "500 Error",
            PROBLEM,
            r#"{"kind":"RenderFailed","detail":"Chromium crashed in /opt/renderer/internal"}"#,
            500,
            "RenderFailed",
            FAILED,
            None,
        ),
        (
            "503 Unavailable",
            PROBLEM,
            r#"{"kind":"BrowserUnavailable","detail":"The browser is restarting."}"#,
            503,
            "BrowserUnavailable",
            UNAVAILABLE,
            Some(5),
        ),
        (
            "504 Timeout",
            PROBLEM,
            r#"{"kind":"Timeout","detail":"A browser command timed out."}"#,
            504,
            "Timeout",
            "The tenant's renderer did not finish the conversion in time.",
            None,
        ),
        (
            "401 Unauthorized",
            PROBLEM,
            r#"{"kind":"Unauthorized"}"#,
            503,
            "BrowserUnavailable",
            UNAVAILABLE,
            Some(5),
        ),
        (
            "403 Forbidden",
            PROBLEM,
            r#"{"kind":"Forbidden"}"#,
            503,
            "BrowserUnavailable",
            UNAVAILABLE,
            Some(5),
        ),
        (
            "400 Bad Request",
            PROBLEM,
            r#"{"kind":"Canceled","detail":"Never from a server."}"#,
            500,
            "RenderFailed",
            FAILED,
            None,
        ),
        (
            "400 Bad Request",
            PROBLEM,
            r#"{"kind":"Bogus","detail":"Unknown kind."}"#,
            500,
            "RenderFailed",
            FAILED,
            None,
        ),
        (
            "400 Bad Request",
            PROBLEM,
            r#"{"kind":"1","detail":"A numeric kind."}"#,
            500,
            "RenderFailed",
            FAILED,
            None,
        ),
        (
            "400 Bad Request",
            PROBLEM,
            "not json",
            500,
            "RenderFailed",
            FAILED,
            None,
        ),
        (
            "502 Bad Gateway",
            "text/plain",
            "upstream connect error",
            503,
            "BrowserUnavailable",
            UNAVAILABLE,
            Some(5),
        ),
        (
            "404 Not Found",
            "text/html",
            "<h1>Not found</h1>",
            500,
            "RenderFailed",
            FAILED,
            None,
        ),
        (
            "403 Forbidden",
            JSON,
            r#"{"error":"Sandbox is not running"}"#,
            503,
            "BrowserUnavailable",
            "The tenant's renderer is not running.",
            Some(5),
        ),
        (
            "404 Not Found",
            JSON,
            r#"{"error":"Not found"}"#,
            503,
            "BrowserUnavailable",
            UNAVAILABLE,
            Some(5),
        ),
        (
            "403 Forbidden",
            JSON,
            r#"{"error":"Access denied by IP access control policy","errorCode":"IpAccessDenied"}"#,
            503,
            "BrowserUnavailable",
            UNAVAILABLE,
            Some(5),
        ),
        // The proxy's answers are never problem details.
        (
            "404 Not Found",
            PROBLEM,
            r#"{"error":"Not found"}"#,
            500,
            "RenderFailed",
            FAILED,
            None,
        ),
        (
            "403 Forbidden",
            JSON,
            r#"{"error":"Sandbox is not running\uD800"}"#,
            500,
            "RenderFailed",
            FAILED,
            None,
        ),
        (
            "413 Too Large",
            PROBLEM,
            r#"{"kind":"InvalidRequest","detail":"The request body is larger than the server accepts."}"#,
            400,
            "InvalidRequest",
            "The document is larger than the tenant's renderer accepts once encoded for it. Emoji and other characters outside the Basic Multilingual Plane count up to three times their size; send a smaller document.",
            None,
        ),
        // Text that is not valid counts as missing.
        (
            "422 Unprocessable",
            PROBLEM,
            r#"{"kind":"InvalidRequest","detail":"bad \uD800 here"}"#,
            400,
            "InvalidRequest",
            "The tenant's renderer rejected the request.",
            None,
        ),
        (
            "422 Unprocessable",
            PROBLEM,
            r#"{"kind":"\uDC00Busy","detail":"x"}"#,
            500,
            "RenderFailed",
            FAILED,
            None,
        ),
        (
            "422 Unprocessable",
            PROBLEM,
            r#"{"kind":"Policy\u0044enied","detail":"The document fetched an asset."}"#,
            422,
            "PolicyDenied",
            "The document fetched an asset.",
            None,
        ),
        (
            "422 Unprocessable",
            PROBLEM,
            r#"{"\uD800":1,"kind":"SignalTimeout","detail":"never ready"}"#,
            422,
            "SignalTimeout",
            "never ready",
            None,
        ),
        (
            "422 Unprocessable",
            PROBLEM,
            r#"{"kind":"SignalTimeout","detail":"never ready","\uD800":1}"#,
            500,
            "RenderFailed",
            FAILED,
            None,
        ),
        (
            "422 Unprocessable",
            PROBLEM,
            r#"{"kind":"RenderFailed, InvalidRequest","detail":"x"}"#,
            500,
            "RenderFailed",
            FAILED,
            None,
        ),
    ] {
        let problem = answer(from, content_type, body.into()).await;
        let problem = problem.expect(status, kind, retry_after);
        assert_eq!(problem.detail, detail, "{from} {body}");
    }
}

#[tokio::test]
async fn bytes_that_are_not_utf8_never_fail_the_gateway() {
    let body = b"{\"kind\":\"InvalidRequest\",\"detail\":\"bad \xff\xed\xa0\x80 here\"}";
    let problem = answer("400 Bad Request", PROBLEM, body.to_vec()).await;
    let problem = problem.expect(400, "InvalidRequest", None);
    assert_eq!(
        problem.detail,
        "The tenant's renderer rejected the request."
    );
}

#[tokio::test]
async fn a_renderer_detail_is_stripped_and_cut_short() {
    let detail = format!(
        "  Bad\0 option\u{1b}[31m\u{202e}evil\r\n{}",
        "x".repeat(1000)
    );
    let body = serde_json::json!({"kind": "InvalidRequest", "detail": detail}).to_string();
    let problem = answer("400 Bad Request", PROBLEM, body.into())
        .await
        .problem();
    assert_eq!(problem.detail.len(), 512);
    assert!(problem.detail.starts_with("Bad option[31mevilxxx"));
}

#[tokio::test]
async fn an_error_body_over_the_read_limit_is_not_believed() {
    let body = format!(
        r#"{{"kind":"InvalidRequest","detail":"{}"}}"#,
        "x".repeat(20_000)
    );
    let problem = answer("400 Bad Request", PROBLEM, body.clone().into()).await;
    let problem = problem.expect(500, "RenderFailed", None);
    assert!(!problem.detail.contains("xxx"));

    // Nor when its length is not declared.
    let chunked = format!(
        "HTTP/1.1 400 Bad\r\nContent-Type: {PROBLEM}\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
        body.len()
    );
    let server = started(chunked.leak(), |_| async {}).await;
    let under = Harness::start(&one_tenant(&server.url()));
    under.convert().await.expect(500, "RenderFailed", None);
}

#[tokio::test]
async fn a_busy_renderer_gets_the_conversion_again() {
    let answers = Arc::new(AtomicUsize::new(0));
    let server = FakeServer::start(move |mut exchange| {
        let answers = answers.clone();
        async move {
            match answers.fetch_add(1, Ordering::SeqCst) {
                0 => exchange.problem("429 Busy", r#"{"kind":"Busy"}"#).await,
                1 => exchange.problem("503 Busy", r#"{"kind":"Busy"}"#).await,
                _ => exchange.pdf("%PDF-1.7 at last").await,
            }
        }
    })
    .await;
    let under = Harness::start(&one_tenant(&server.url()));
    assert_eq!(under.convert().await.pdf(), "%PDF-1.7 at last");
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    for request in &requests {
        assert!(
            request
                .text()
                .starts_with(r#"{"html":"<p>x</p>","options""#)
        );
    }
    let resends = under.logs.with_id(56);
    assert_eq!(resends.len(), 2);
    assert_eq!(resends[0].level, Level::DEBUG);
}

#[tokio::test]
async fn a_renderer_that_stays_busy_is_busy_after_eight_resends() {
    for (status, content_type, body) in [
        ("429 Slow", "text/plain", "slow down"),
        (
            "503 Busy",
            PROBLEM,
            r#"{"kind":"Busy","detail":"The queue is full."}"#,
        ),
    ] {
        let headers = [("Content-Type", content_type), ("Retry-After", "3600")];
        let server = FakeServer::answering(status, &headers, body.as_bytes()).await;
        let under = Harness::start(&one_tenant(&server.url()));
        let problem = under.convert().await.expect(503, "Busy", Some(1));
        assert_eq!(
            problem.detail,
            "The tenant's renderer is busy. Retry later."
        );
        assert_eq!(server.requests().len(), 9);
    }
}

#[tokio::test]
async fn a_document_too_large_once_encoded_is_the_callers_problem() {
    let server = FakeServer::start(|mut exchange| async move {
        let status = if exchange.request.body.len() > 4096 {
            "413 Too Large"
        } else {
            "200 OK"
        };
        exchange
            .problem(status, r#"{"kind":"InvalidRequest"}"#)
            .await;
    })
    .await;
    let under = Harness::start(&one_tenant(&server.url()));
    // 2,400 bytes of emoji, escaped to 12 bytes each.
    let html = "\u{1f600}".repeat(600);
    let answer = under.send("anonymous", &[], &html).collect().await;
    let problem = answer.expect(400, "InvalidRequest", None);
    assert!(
        problem
            .detail
            .contains("larger than the tenant's renderer accepts")
    );
    assert!(server.requests()[0].body.len() > 7200);
    assert_eq!(under.logs.single(45).get("StatusCode"), Some("413"));
}

#[tokio::test]
async fn an_answer_that_comes_before_the_body_is_sent_counts() {
    // A renderer refuses a large body from its first bytes, and reads on without looking.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buffer = vec![0; 64 * 1024];
        stream.read_exact(&mut buffer[..1024]).await.unwrap();
        let headers = [("Content-Type", PROBLEM)];
        let refusal = response("413 Too Large", &headers, br#"{"kind":"InvalidRequest"}"#);
        stream.write_all(&refusal).await.unwrap();
        while matches!(stream.read(&mut buffer).await, Ok(read) if read > 0) {}
    });
    let under = Harness::start(&one_tenant(&url));
    let html = "x".repeat(20 << 20);
    let answer = under.send("anonymous", &[], &html).collect().await;
    answer.expect(400, "InvalidRequest", None);
}

#[tokio::test]
async fn an_unreachable_renderer_is_unavailable() {
    let under = Harness::start(&one_tenant(&closed_url()));
    let problem = under.convert().await.unavailable();
    assert_eq!(
        problem.detail,
        "The tenant's renderer could not be reached."
    );
    let unreachable = under.logs.single(43);
    assert_eq!(unreachable.get("Reason"), Some("ConnectionError"));
}

#[tokio::test]
async fn a_renderer_whose_handshake_stalls_is_unavailable() {
    // Accepts the connection and never answers the TLS ClientHello.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://{}", listener.local_addr().unwrap());
    let under = Harness::with(
        &one_tenant(&url),
        Setup {
            connect_timeout: Some(Duration::from_millis(500)),
            ..Setup::default()
        },
    );
    under.convert().await.unavailable();
    let unreachable = under.logs.single(43);
    assert_eq!(unreachable.get("Reason"), Some("ConnectTimeout"));
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    let elsewhere = pdf_renderer("%PDF-1.7 elsewhere").await;
    let location = format!("{}/convert", elsewhere.url());
    let headers = [("Location", location.as_str())];
    let server = FakeServer::answering("307 Temporary Redirect", &headers, b"").await;
    let under = Harness::start(&one_tenant(&server.url()));
    under.convert().await.expect(500, "RenderFailed", None);
    assert!(elsewhere.requests().is_empty());
}

#[tokio::test]
async fn activation_happens_within_the_one_request() {
    let release = Arc::new(Notify::new());
    let activated = release.clone();
    let server = FakeServer::start(move |mut exchange| {
        let activated = activated.clone();
        async move {
            activated.notified().await;
            exchange.pdf("%PDF-1.7 activated").await;
        }
    })
    .await;
    let under = Harness::start(&one_tenant(&server.url()));
    let conversion = under.send("anonymous", &[], "x");
    eventually("the request", || server.requests().len() == 1).await;
    assert!(!conversion.result.is_finished());
    release.notify_one();
    assert_eq!(conversion.collect().await.pdf(), "%PDF-1.7 activated");
    assert_eq!(server.requests().len(), 1);
}
