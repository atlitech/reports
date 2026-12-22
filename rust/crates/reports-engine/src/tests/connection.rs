//! The `DevTools` connection against a scripted peer on a real loopback WebSocket.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::future::join_all;
use reports_core::TimeSpan;
use serde_json::json;
use tokio::time::timeout;

use super::support::{Answer, Collector, FakeDevTools, LONG, eventually};
use crate::{devtools::Connection, error::EngineError};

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
