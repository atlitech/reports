use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

/// A tiny HTTP server on the loopback interface that serves fixed responses and records requests.
pub(crate) struct HttpServer {
    port: u16,
    state: Arc<Mutex<State>>,
    task: JoinHandle<()>,
}

#[derive(Default)]
struct State {
    routes: HashMap<String, Route>,
    requests: Vec<Request>,
}

#[derive(Clone)]
struct Route {
    head: String,
    body: String,
    delay: Duration,
    gate: Option<CancellationToken>,
}

#[derive(Debug, Clone)]
pub(crate) struct Request {
    pub(crate) path: String,
    pub(crate) head: String,
}

impl HttpServer {
    pub(crate) async fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(State::default()));
        let serving = Arc::clone(&state);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(respond(stream, Arc::clone(&serving)));
            }
        });
        Self { port, state, task }
    }

    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    pub(crate) fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub(crate) fn map(&self, path: &str, content_type: &str, body: &str) {
        let head = format!("200 OK\r\nContent-Type: {content_type}\r\nCache-Control: no-store");
        self.route(path, head, body, Duration::ZERO, None);
    }

    pub(crate) fn map_slow(&self, path: &str, content_type: &str, body: &str, delay: Duration) {
        let head = format!("200 OK\r\nContent-Type: {content_type}");
        self.route(path, head, body, delay, None);
    }

    /// Answers once `gate` is cancelled.
    pub(crate) fn map_gated(&self, path: &str, body: &str, gate: CancellationToken) {
        let head = "200 OK\r\nContent-Type: text/plain".to_owned();
        self.route(path, head, body, Duration::ZERO, Some(gate));
    }

    pub(crate) fn map_cacheable(&self, path: &str, content_type: &str, body: &str) {
        let head = format!(
            "200 OK\r\nContent-Type: {content_type}\r\nCache-Control: public, max-age=3600"
        );
        self.route(path, head, body, Duration::ZERO, None);
    }

    pub(crate) fn redirect(&self, path: &str, location: &str) {
        let head = format!("302 Found\r\nLocation: {location}");
        self.route(path, head, "", Duration::ZERO, None);
    }

    fn route(
        &self,
        path: &str,
        head: String,
        body: &str,
        delay: Duration,
        gate: Option<CancellationToken>,
    ) {
        let route = Route {
            head,
            body: body.to_owned(),
            delay,
            gate,
        };
        self.state
            .lock()
            .unwrap()
            .routes
            .insert(path.to_owned(), route);
    }

    pub(crate) fn requests(&self) -> Vec<Request> {
        self.state.lock().unwrap().requests.clone()
    }

    pub(crate) fn requests_for(&self, path: &str) -> usize {
        self.requests()
            .iter()
            .filter(|request| request.path == path)
            .count()
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn respond(mut stream: TcpStream, state: Arc<Mutex<State>>) {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read_u8().await {
            Ok(byte) => head.push(byte),
            Err(_) => return,
        }
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let path = head.split(' ').nth(1).unwrap_or_default().to_owned();
    let route = {
        let mut state = state.lock().unwrap();
        state.requests.push(Request {
            path: path.clone(),
            head,
        });
        state.routes.get(&path).cloned()
    };
    let route = route.unwrap_or(Route {
        head: "404 Not Found".to_owned(),
        body: String::new(),
        delay: Duration::ZERO,
        gate: None,
    });
    tokio::time::sleep(route.delay).await;
    if let Some(gate) = route.gate {
        gate.cancelled().await;
    }
    let response = format!(
        "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        route.head,
        route.body.len(),
        route.body
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}
