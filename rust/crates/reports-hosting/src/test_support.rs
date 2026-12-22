//! A scriptable HTTP/1.1 server on loopback: it parses each request, records it, and leaves every
//! byte of the answer to the test, including answers no HTTP library would send.

use std::{
    future::Future,
    net::SocketAddr,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::{AbortHandle, JoinSet},
};

/// A request a [`FakeServer`] received.
#[derive(Debug, Clone)]
pub struct Received {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Received {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(found, _)| found.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn text(&self) -> &str {
        std::str::from_utf8(&self.body).expect("a UTF-8 body")
    }
}

/// One request and the connection to answer it on. The connection closes when this is dropped.
#[derive(Debug)]
pub struct Exchange {
    pub request: Received,
    stream: TcpStream,
}

impl Exchange {
    /// Sends bytes as they are. A peer that went away is not an error.
    pub async fn send(&mut self, bytes: &[u8]) {
        let _ = self.stream.write_all(bytes).await;
        let _ = self.stream.flush().await;
    }

    /// Sends a complete answer with its `Content-Length`.
    pub async fn respond(&mut self, status: &str, headers: &[(&str, &str)], body: &[u8]) {
        self.send(&response(status, headers, body)).await;
    }

    pub async fn pdf(&mut self, body: &str) {
        self.respond(
            "200 OK",
            &[("Content-Type", "application/pdf")],
            body.as_bytes(),
        )
        .await;
    }

    pub async fn problem(&mut self, status: &str, json: &str) {
        self.respond(
            status,
            &[("Content-Type", "application/problem+json")],
            json.as_bytes(),
        )
        .await;
    }

    pub async fn json(&mut self, status: &str, json: &str) {
        self.respond(
            status,
            &[("Content-Type", "application/json; charset=utf-8")],
            json.as_bytes(),
        )
        .await;
    }

    /// Returns once the peer has closed the connection.
    pub async fn closed(&mut self) {
        let mut buffer = [0; 1024];
        while matches!(self.stream.read(&mut buffer).await, Ok(read) if read > 0) {}
    }
}

/// A complete answer that closes the connection.
pub fn response(status: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut bytes = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        bytes.extend([name, ": ", value, "\r\n"]);
    }
    bytes.push_str("\r\n");
    let mut bytes = bytes.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

/// The server; it stops, with its connections, when dropped.
#[derive(Debug)]
pub struct FakeServer {
    address: SocketAddr,
    requests: Arc<Mutex<Vec<Received>>>,
    accept: AbortHandle,
}

impl FakeServer {
    pub async fn start<F, R>(handler: F) -> Self
    where
        F: Fn(Exchange) -> R + Send + Sync + 'static,
        R: Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
        let address = listener.local_addr().expect("a bound address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (seen, handler) = (requests.clone(), Arc::new(handler));
        let accept = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            while let Ok((mut stream, _)) = listener.accept().await {
                let (seen, handler) = (seen.clone(), handler.clone());
                connections.spawn(async move {
                    let Some(request) = read_request(&mut stream).await else {
                        return;
                    };
                    seen.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(request.clone());
                    handler(Exchange { request, stream }).await;
                });
            }
        })
        .abort_handle();
        Self {
            address,
            requests,
            accept,
        }
    }

    /// A server that gives every request the same answer.
    pub async fn answering(status: &str, headers: &[(&str, &str)], body: &[u8]) -> Self {
        let answer = Arc::new(response(status, headers, body));
        Self::start(move |mut exchange| {
            let answer = answer.clone();
            async move { exchange.send(&answer).await }
        })
        .await
    }

    /// The address, without a trailing slash.
    pub fn url(&self) -> String {
        format!("http://{}", self.address)
    }

    pub fn requests(&self) -> Vec<Received> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

/// An address on which nothing listens.
pub fn closed_url() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
    format!("http://{}", listener.local_addr().expect("a bound address"))
}

/// Waits for `condition`, for at most 20 seconds.
pub async fn eventually(what: &str, condition: impl Fn() -> bool) {
    for _ in 0..2000 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never happened: {what}");
}

async fn read_request(stream: &mut TcpStream) -> Option<Received> {
    let mut received = Vec::new();
    let head_end = loop {
        if let Some(end) = find(&received, b"\r\n\r\n") {
            break end;
        }
        read_more(stream, &mut received).await?;
    };
    let head = String::from_utf8_lossy(&received[..head_end]).into_owned();
    let mut body = received.split_off(head_end + 4);
    let mut lines = head.split("\r\n");
    let mut start = lines.next()?.split(' ');
    let mut request = Received {
        method: start.next()?.to_owned(),
        path: start.next()?.to_owned(),
        headers: lines
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.to_owned(), value.trim().to_owned()))
            .collect(),
        body: Vec::new(),
    };
    if request.header("transfer-encoding") == Some("chunked") {
        loop {
            let line = loop {
                if let Some(end) = find(&body, b"\r\n") {
                    break end;
                }
                read_more(stream, &mut body).await?;
            };
            let size = std::str::from_utf8(&body[..line]).ok()?;
            let size = usize::from_str_radix(size, 16).ok()?;
            while body.len() < line + 2 + size + 2 {
                read_more(stream, &mut body).await?;
            }
            request
                .body
                .extend_from_slice(&body[line + 2..line + 2 + size]);
            body.drain(..line + 2 + size + 2);
            if size == 0 {
                return Some(request);
            }
        }
    }
    let length = request
        .header("content-length")
        .map_or(Some(0), |length| length.parse().ok())?;
    while body.len() < length {
        read_more(stream, &mut body).await?;
    }
    request.body = body;
    Some(request)
}

async fn read_more(stream: &mut TcpStream, into: &mut Vec<u8>) -> Option<()> {
    let read = stream.read_buf(into).await.ok()?;
    (read > 0).then_some(())
}

fn find(bytes: &[u8], pattern: &[u8]) -> Option<usize> {
    bytes.windows(pattern.len()).position(|w| w == pattern)
}
