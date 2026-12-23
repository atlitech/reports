//! The `DevTools` connection against a scripted peer on a real loopback WebSocket.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::future::join_all;
use reports_core::TimeSpan;
use serde_json::json;
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    net::UnixStream,
    time::timeout,
};

use super::support::{Answer, Collector, FakeDevTools, LONG, eventually};
use crate::{
    devtools::{Connection, MAX_MESSAGE_SIZE},
    error::EngineError,
};

async fn connect(peer: &FakeDevTools) -> Connection {
    Connection::connect(peer.address(), TimeSpan::from_secs(30))
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replies_that_arrive_at_once_are_never_lost() {
    let peer = FakeDevTools::start().await;
    let connection = connect(&peer).await;
    let commands = (0..200).map(|_| {
        let connection = connection.clone();
        tokio::spawn(async move { connection.send(connection.message("Test.echo")).await })
    });
    for reply in join_all(commands).await {
        assert_eq!(reply.unwrap().unwrap(), "{}");
    }
    assert_eq!(connection.pending(), 0);
    connection.close();
}

#[tokio::test]
async fn large_messages_are_carried_intact_both_ways() {
    let peer = FakeDevTools::start().await;
    let payload = "x".repeat(3 * 1024 * 1024);
    let data = payload.clone();
    peer.on("Page.setDocumentContent", move |_| {
        Answer::Result(json!({"data": data}))
    });
    let connection = connect(&peer).await;
    let session = connection.attach("session-1", "target-1".into());

    let html = format!(
        "<p>{}</p><script>a < b && \"c\" > '\\d'\n</script>",
        "é".repeat(1024 * 1024)
    );
    let command = session
        .message("Page.setDocumentContent")
        .string("html", &html);
    let reply = session.send(command).await.unwrap();

    let reply: serde_json::Value = serde_json::from_slice(&reply).unwrap();
    assert_eq!(reply["data"], payload);
    let received = peer.received("Page.setDocumentContent").await;
    assert_eq!(received.params["html"], html);
    assert_eq!(received.session.as_deref(), Some("session-1"));
    connection.close();
}

#[tokio::test]
async fn an_error_reply_fails_the_command() {
    let peer = FakeDevTools::start().await;
    peer.on("Page.printToPDF", |_| {
        Answer::Error(-32000, "Page range syntax error")
    });
    let connection = connect(&peer).await;
    let error = connection
        .send(connection.message("Page.printToPDF"))
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Page.printToPDF failed: Page range syntax error (-32000)"
    );
    connection.close();
}

#[tokio::test]
async fn a_command_without_a_reply_times_out_and_the_connection_keeps_working() {
    let peer = FakeDevTools::start().await;
    peer.on("Test.slow", |_| Answer::Hold);
    let connection = connect(&peer).await;
    let slow = connection
        .message("Test.slow")
        .timeout(TimeSpan::from_millis(200));
    let error = connection.send(slow).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "The browser did not answer Test.slow within 0.2s."
    );
    assert_eq!(connection.pending(), 0);

    // The late reply is dropped quietly.
    peer.release("Test.slow");
    connection
        .send(connection.message("Test.next"))
        .await
        .unwrap();
    assert!(connection.is_open());
    connection.close();
}

#[tokio::test]
async fn time_spent_waiting_to_be_sent_does_not_count_against_a_command() {
    let peer = FakeDevTools::start().await;
    let connection = connect(&peer).await;
    peer.pause_reading();
    // Fills the socket's buffers, so the next command cannot leave.
    let big = connection
        .message("Test.big")
        .string("data", &"x".repeat(8 * 1024 * 1024));
    let big = tokio::spawn({
        let connection = connection.clone();
        async move { connection.send(big).await }
    });
    eventually("it is queued first", || connection.pending() == 1).await;
    let queued = connection
        .message("Test.queued")
        .timeout(TimeSpan::from_secs(2));
    let mut queued = Box::pin(connection.send(queued));
    assert!(timeout(Duration::from_secs(3), &mut queued).await.is_err());

    peer.resume_reading();
    queued.await.unwrap();
    big.await.unwrap().unwrap();
    connection.close();
}

#[tokio::test]
async fn giving_up_on_a_command_never_breaks_the_stream_of_messages() {
    let peer = FakeDevTools::start().await;
    let connection = connect(&peer).await;
    peer.pause_reading();
    let data = "x".repeat(16 * 1024 * 1024);
    let half_written = connection.message("Test.half").string("data", &data);
    let half_written = connection.send(half_written);
    let not_started = connection.send(connection.message("Test.never"));
    // Both futures are dropped here: one message is partly in the socket, the other still queued.
    assert!(
        timeout(Duration::from_millis(300), async {
            tokio::join!(half_written, not_started)
        })
        .await
        .is_err()
    );
    assert_eq!(connection.pending(), 0);

    peer.resume_reading();
    connection
        .send(connection.message("Test.next"))
        .await
        .unwrap();
    assert_eq!(peer.methods(), ["Test.half", "Test.next"]);
    assert_eq!(peer.commands()[0].params["data"], data);
    connection.close();
}

#[tokio::test]
async fn a_dropped_connection_fails_pending_and_later_commands() {
    let (logs, _guard) = Collector::install();
    let peer = FakeDevTools::start().await;
    peer.on("Test.pending", |_| Answer::Hold);
    let connection = connect(&peer).await;
    let session = connection.attach("session-1", "target-1".into());
    let pending = session.start(session.message("Test.pending")).unwrap();
    peer.received("Test.pending").await;
    peer.abort();

    let lost = "The DevTools connection to the browser was lost.";
    let error = pending.wait().await.unwrap_err();
    assert!(matches!(error, EngineError::ConnectionClosed(_)));
    assert_eq!(error.to_string(), lost);
    assert_eq!(session.terminated().await.to_string(), lost);
    timeout(LONG, connection.closed().cancelled())
        .await
        .unwrap();
    assert!(!connection.is_open());
    let later = connection.send(connection.message("Test.after")).await;
    assert_eq!(later.unwrap_err().to_string(), lost);
    let late = connection.attach("session-2", "target-2".into());
    assert_eq!(late.terminated().await.to_string(), lost);
    assert_eq!(logs.logs(100).len(), 1);
}

#[tokio::test]
async fn session_events_reach_the_session_and_a_detach_fails_its_commands() {
    let peer = FakeDevTools::start().await;
    peer.on("Page.printToPDF", |_| Answer::Hold);
    let connection = connect(&peer).await;
    let session = connection.attach("session-1", "target-1".into());
    let received = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::clone(&received);
    session.subscribe(move |_, method, parameters| {
        let parameters = String::from_utf8(parameters.to_vec()).unwrap();
        events
            .lock()
            .unwrap()
            .push(format!("{method} {parameters}"));
        Ok(())
    });
    let pending = session.start(session.message("Page.printToPDF")).unwrap();
    peer.received("Page.printToPDF").await;

    let event = |session: &str| {
        json!({
            "method": "Runtime.bindingCalled",
            "params": {"name": "x"},
            "sessionId": session
        })
    };
    peer.emit(&event("session-2"));
    peer.emit(&event("session-1"));
    peer.emit(&json!({
        "method": "Target.detachedFromTarget",
        "params": {"sessionId": "session-1", "targetId": "target-1"}
    }));

    let error = pending.wait().await.unwrap_err();
    assert!(matches!(error, EngineError::TargetCrashed));
    assert!(matches!(
        session.terminated().await,
        EngineError::TargetCrashed
    ));
    assert_eq!(
        *received.lock().unwrap(),
        [r#"Runtime.bindingCalled {"name":"x"}"#]
    );
    let after = session.send(session.message("Test.after")).await;
    assert!(matches!(after, Err(EngineError::TargetCrashed)));
    assert!(connection.is_open());
    connection.close();
}

#[tokio::test]
async fn malformed_messages_are_logged_and_ignored() {
    let (logs, _guard) = Collector::install();
    let peer = FakeDevTools::start().await;
    let connection = connect(&peer).await;
    connection
        .send(connection.message("Test.first"))
        .await
        .unwrap();
    for message in [r#"{"id": "not a number" "#, r#"{"id":"x"}"#, "[]", ""] {
        peer.emit_raw(message);
    }
    connection
        .send(connection.message("Test.after"))
        .await
        .unwrap();
    assert!(connection.is_open());
    assert_eq!(logs.logs(101).len(), 4);
    connection.close();
}

#[tokio::test]
async fn closing_stops_both_directions_even_halfway_through_a_message() {
    let peer = FakeDevTools::start().await;
    let connection = connect(&peer).await;
    peer.pause_reading();
    let big = connection
        .message("Test.big")
        .string("data", &"x".repeat(16 * 1024 * 1024));
    let big = tokio::spawn({
        let connection = connection.clone();
        async move { connection.send(big).await }
    });
    eventually("the command is pending", || connection.pending() == 1).await;
    connection.close();
    let error = timeout(LONG, big).await.unwrap().unwrap().unwrap_err();
    assert_eq!(error.to_string(), "The DevTools connection was closed.");
}

/// Reads one zero-terminated message from the browser's end of a pipe.
async fn read_piped(pipe: &mut BufReader<UnixStream>) -> serde_json::Value {
    let mut message = Vec::new();
    pipe.read_until(0, &mut message).await.unwrap();
    assert_eq!(message.pop(), Some(0));
    serde_json::from_slice(&message).unwrap()
}

#[tokio::test]
async fn a_pipe_carries_messages_however_they_are_cut() {
    let (ours, theirs) = UnixStream::pair().unwrap();
    let connection = Connection::over_pipe(ours, TimeSpan::from_secs(30));
    let mut browser = BufReader::new(theirs);

    let html = format!("<p>{}</p>\0\u{1}\"", "é".repeat(1024 * 1024));
    let first = connection.send(connection.message("A").string("html", &html));
    let second = connection.send(connection.message("B"));
    let received = async {
        let first = read_piped(&mut browser).await;
        assert_eq!(first["params"]["html"], html);
        let second = read_piped(&mut browser).await;
        assert_eq!(second["method"], "B");
        // Both replies and an event in between, in pieces that end anywhere.
        let large = "x".repeat(3 * 1024 * 1024);
        let replies = format!(
            "{{\"id\":{},\"result\":{{\"n\":2}}}}\0{{\"method\":\"Some.event\",\"params\":{{}}}}\0{{\"id\":{},\"result\":{{\"data\":\"{large}\"}}}}\0",
            second["id"], first["id"]
        );
        let (start, rest) = replies.as_bytes().split_at(9);
        browser.write_all(start).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        for piece in rest.chunks(700_001) {
            browser.write_all(piece).await.unwrap();
        }
        browser
    };
    let (first, second, browser) = tokio::join!(first, second, received);
    assert_eq!(second.unwrap(), "{\"n\":2}");
    assert_eq!(
        first.unwrap().len(),
        3 * 1024 * 1024 + "{\"data\":\"\"}".len()
    );

    // The end of the pipe fails what is still waiting.
    let waiting = connection.send(connection.message("C"));
    let (waiting, ()) = tokio::join!(waiting, async { drop(browser) });
    assert!(matches!(waiting, Err(EngineError::ConnectionClosed(_))));
    assert!(!connection.is_open());
}

/// Writes a message to the browser's end of a pipe, with `length` bytes for each `*`.
async fn write_piped(pipe: &mut UnixStream, message: &str, length: usize) {
    for (index, part) in message.split('*').enumerate() {
        if index > 0 {
            let filler = vec![b'x'; 1024 * 1024];
            for _ in 0..length / filler.len() {
                pipe.write_all(&filler).await.unwrap();
            }
        }
        pipe.write_all(part.as_bytes()).await.unwrap();
    }
    pipe.write_all(b"\0").await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_that_is_too_long_fails_only_whom_it_is_about() {
    let (ours, mut browser) = UnixStream::pair().unwrap();
    let connection = Connection::over_pipe(ours, TimeSpan::from_secs(30));
    let greedy = connection.attach("greedy", "target-1".into());
    let modest = connection.attach("modest", "target-2".into());
    let failing = greedy.start(greedy.message("Page.printToPDF")).unwrap();
    let command = connection.message("Browser.long");
    let long = connection.send(command);
    let waiting = modest.start(modest.message("Page.printToPDF")).unwrap();
    let size = MAX_MESSAGE_SIZE + 2 * 1024 * 1024;

    // What a document says cannot pass for the end of the message.
    let forged = r#"\",\"sessionId\":\"modest\"}"#;
    let event = format!(
        r#"{{"method":"Network.requestWillBeSent","params":{{"url":"*{forged}"}},"sessionId":"greedy"}}"#
    );
    let write = async {
        write_piped(&mut browser, &event, size).await;
        // About no session, and nobody's reply.
        write_piped(
            &mut browser,
            r#"{"method":"Some.event","params":{"x":"*"}}"#,
            size,
        )
        .await;
        write_piped(&mut browser, r#"{"id":2,"result":{"x":"*"}}"#, size).await;
        write_piped(
            &mut browser,
            r#"{"id":3,"result":{"n":1},"sessionId":"modest"}"#,
            0,
        )
        .await;
    };
    let (failing, long, waiting, ()) = tokio::join!(failing.wait(), long, waiting.wait(), write);
    let message = "The page made the browser send a message of more than 64 MiB.";
    assert_eq!(failing.unwrap_err().to_string(), message);
    assert_eq!(greedy.terminated().await.to_string(), message);
    assert_eq!(long.unwrap_err().to_string(), message);
    assert_eq!(waiting.unwrap(), "{\"n\":1}");
    assert!(modest.reason().is_none());
    assert!(connection.is_open());
    connection.close();
}

#[tokio::test]
async fn a_websocket_message_that_is_too_long_closes_the_connection() {
    let peer = FakeDevTools::start().await;
    let connection = connect(&peer).await;
    connection
        .send(connection.message("Test.first"))
        .await
        .unwrap();
    peer.emit_raw(&"x".repeat(MAX_MESSAGE_SIZE + 1));
    timeout(LONG, connection.closed().cancelled())
        .await
        .unwrap();
}

async fn impatient(peer: &FakeDevTools) -> Connection {
    Connection::connect(peer.address(), TimeSpan::from_millis(200))
        .await
        .unwrap()
}

#[tokio::test]
async fn a_browser_that_no_longer_answers_is_given_up() {
    let peer = FakeDevTools::start().await;
    peer.on("Test.slow", |_| Answer::Hold);
    peer.on("Browser.getVersion", |_| Answer::Hold);
    let connection = impatient(&peer).await;
    let session = connection.attach("session-1", "target-1".into());
    let error = session
        .send(session.message("Test.slow"))
        .await
        .unwrap_err();
    assert!(matches!(error, EngineError::ConnectionClosed(_)));
    assert_eq!(error.to_string(), "The browser stopped answering.");
    assert_eq!(peer.count("Browser.getVersion"), 2);
    assert!(!connection.is_open());
}

#[tokio::test]
async fn a_browser_that_answers_late_is_kept() {
    let peer = FakeDevTools::start().await;
    peer.on("Test.slow", |_| Answer::Hold);
    let mut probes = 0;
    peer.on("Browser.getVersion", move |_| {
        probes += 1;
        // An error is an answer too.
        [Answer::Hold, Answer::Error(-32000, "No")][usize::from(probes == 2)].clone()
    });
    let connection = impatient(&peer).await;
    let error = connection
        .send(connection.message("Test.slow"))
        .await
        .unwrap_err();
    assert!(matches!(error, EngineError::CommandTimeout { .. }));
    assert_eq!(peer.count("Browser.getVersion"), 2);
    assert!(connection.is_open());
    connection.close();
}

#[tokio::test]
async fn a_browser_that_reads_slowly_is_kept_and_one_that_no_longer_reads_is_given_up() {
    const MEBIBYTE: usize = 1024 * 1024;
    for reads in [true, false] {
        let (ours, mut browser) = UnixStream::pair().unwrap();
        let connection = Connection::over_pipe(ours, TimeSpan::from_millis(200));
        // It fills the socket's buffers, so its own time does not start to run before it has been read.
        let big = connection
            .message("Test.big")
            .string("data", &"x".repeat(8 * MEBIBYTE))
            .timeout(TimeSpan::from_secs(3600));
        let started = tokio::time::Instant::now();
        let read = async {
            if !reads {
                return std::future::pending().await;
            }
            // Eight megabytes a second: five times as long as a command may take.
            let mut piece = vec![0; MEBIBYTE];
            for _ in 0..8 {
                tokio::time::sleep(Duration::from_millis(125)).await;
                browser.read_exact(&mut piece).await.unwrap();
            }
            let mut rest = BufReader::new(browser);
            rest.read_until(0, &mut Vec::new()).await.unwrap();
            // Nobody has asked it whether it is still there.
            assert!(
                timeout(Duration::from_millis(50), rest.read_u8())
                    .await
                    .is_err()
            );
            rest.write_all(b"{\"id\":1,\"result\":{}}\0").await.unwrap();
            std::future::pending::<()>().await;
        };
        let answer = tokio::select! {
            answer = timeout(LONG, connection.send(big)) => answer.unwrap(),
            () = read => unreachable!(),
        };
        if reads {
            assert_eq!(answer.unwrap(), "{}");
            assert!(connection.is_open());
            connection.close();
        } else {
            assert_eq!(
                answer.unwrap_err().to_string(),
                "The browser stopped answering."
            );
            // The time for a command, and two seconds for eight megabytes.
            assert!(started.elapsed() >= Duration::from_millis(2200));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_after_a_failed_session_always_learns_why() {
    let (ours, _browser) = UnixStream::pair().unwrap();
    let connection = Connection::over_pipe(ours, TimeSpan::from_secs(30));
    let race = move || {
        for round in 0..20_000 {
            let session = connection.attach(&format!("session-{round}"), "target".into());
            let failing = session.clone();
            let start = Arc::new(std::sync::Barrier::new(2));
            let ready = Arc::clone(&start);
            let fail = tokio::runtime::Handle::current().spawn_blocking(move || {
                ready.wait();
                failing.fail(&EngineError::PolicyDenied);
            });
            start.wait();
            let error = loop {
                if let Err(error) = session.start(session.message("Test.next")) {
                    break error;
                }
            };
            assert!(
                matches!(error, EngineError::PolicyDenied),
                "{round}: {error}"
            );
            drop(fail);
        }
    };
    tokio::task::spawn_blocking(race).await.unwrap();
}
