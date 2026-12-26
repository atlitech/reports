//! Accepts connections and gives each the timeouts and the endings hyper leaves to its caller.

use std::{
    collections::BTreeMap,
    convert::Infallible,
    future::pending,
    io,
    pin::{Pin, pin},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    },
    task::{Context, Poll, ready},
    time::Duration,
};

use futures_util::{FutureExt as _, task::AtomicWaker};
use http_body::Body as _;
use hyper::{Request, Version, body::Incoming, server::conn::http1};
use hyper_util::rt::TokioIo;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::Notify,
    time::{Instant, Sleep, timeout},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::{
    app::App,
    http_service::HttpService,
    settings::{DataRate, FOREVER, HttpLimits},
};

/// How long a closing connection keeps reading a request body nobody wants, so that the client
/// gets to read the response instead of a reset. Kestrel waits as long.
const LINGER: Duration = Duration::from_secs(5);

/// How long the rest of a request's head may take once the server is stopping. Its client has not been
/// promised anything yet, and without this it would hold the exit up for the whole head timeout.
const HEAD_WHILE_STOPPING: Duration = Duration::from_secs(2);

/// How long a stopping server looks for the next client that the system has connected already, and for all.
const NEXT_WAITING: Duration = Duration::from_millis(10);
const ALL_WAITING: Duration = Duration::from_millis(100);

/// How much of a response may still be unsent when its request counts as over. Kestrel lets a
/// handler finish with as much in its output buffer.
const UNSENT_AT_END: usize = 64 * 1024;

/// Every connection of the server, whichever listener it came from.
pub(crate) struct Connections {
    service: HttpService,
    protocol: http1::Builder,
    limits: HttpLimits,
    /// Those that count against the limit, by age.
    open: Mutex<BTreeMap<u64, Arc<ConnectionState>>>,
    opened: AtomicU64,
    /// One task per listener and per connection.
    listeners: TaskTracker,
    tasks: TaskTracker,
    /// Every connection finishes its request and closes.
    stopping: CancellationToken,
    /// They all end at once.
    aborting: CancellationToken,
}

impl Connections {
    pub(crate) fn new(app: Arc<App>) -> Arc<Self> {
        let limits = app.limits.clone();
        let mut protocol = http1::Builder::new();
        protocol
            .max_headers(limits.max_request_header_count)
            // The two limits are checked apart once the head has arrived; this one stops a head that
            // is too large either way.
            .max_header_size(
                limits
                    .max_request_line_size
                    .saturating_add(limits.max_request_headers_total_size),
            )
            // `Socket` has the timeouts: hyper has one, which also cuts off idle connections.
            .header_read_timeout(None);
        Arc::new(Self {
            service: HttpService::new(app),
            protocol,
            limits,
            open: Mutex::default(),
            opened: AtomicU64::new(0),
            listeners: TaskTracker::new(),
            tasks: TaskTracker::new(),
            stopping: CancellationToken::new(),
            aborting: CancellationToken::new(),
        })
    }

    /// Accepts from `listener` until the server stops.
    pub(crate) fn listen(self: &Arc<Self>, listener: TcpListener) {
        let connections = Arc::clone(self);
        self.listeners.spawn(async move {
            loop {
                let accepted = tokio::select! {
                    accepted = listener.accept() => accepted,
                    () = connections.stopping.cancelled() => break,
                };
                match accepted {
                    Ok((stream, _)) => connections.serve_tcp(stream),
                    Err(error) => pause_after(&error).await,
                }
            }
            // Clients that the system has connected already may have sent their request. Closing the
            // listener would reset them.
            let waiting = async {
                while let Ok(Ok((stream, _))) = timeout(NEXT_WAITING, listener.accept()).await {
                    connections.serve_tcp(stream);
                }
            };
            // Under load there is always another one.
            let _ = timeout(ALL_WAITING, waiting).await;
        });
    }

    fn serve_tcp(self: &Arc<Self>, stream: TcpStream) {
        // Without it a small write can wait for the client's delayed acknowledgement.
        let _ = stream.set_nodelay(true);
        self.serve(stream);
    }

    /// Serves one connection in a task of its own.
    fn serve<S: Transport>(self: &Arc<Self>, stream: S) {
        let age = self.limits.max_connection_age.mul_f64(jitter());
        let state = Arc::new(ConnectionState {
            old_at: Some(Instant::now() + age),
            ..ConnectionState::default()
        });
        let Some(place) = self.admit(&state) else {
            // Kestrel closes a connection over the limit too.
            return;
        };
        let (service, handle) = (self.service.clone(), Arc::clone(&state));
        let connection = self.protocol.serve_connection(
            TokioIo::new(Socket::new(stream, Arc::clone(&state), &self.limits)),
            hyper::service::service_fn(move |request: Request<Incoming>| {
                service
                    .call(request, Arc::clone(&handle))
                    .map(Ok::<_, Infallible>)
            }),
        );
        self.tasks.spawn(async move {
            let connections = &place.connections;
            let mut connection = pin!(connection);
            tokio::select! {
                // hyper closes a connection at once if it has not read the request that waits there.
                biased;
                // An error is the client's doing, or an abort of ours: nothing to report.
                _ = connection.as_mut() => return,
                () = state.abort_requested.notified() => return,
                () = connections.stopping.cancelled() => {}
                () = state.evicted.notified() => {
                    // hyper would wait for the rest of the request.
                    if state.phase.load(Ordering::Relaxed) == HEAD {
                        return;
                    }
                }
            }
            connection.as_mut().graceful_shutdown();
            let head_is_late = async {
                tokio::time::sleep(HEAD_WHILE_STOPPING).await;
                // hyper starts no other request now, so a connection past its head stays past it.
                if state.phase.load(Ordering::Relaxed) != HEAD {
                    pending::<()>().await;
                }
            };
            tokio::select! {
                _ = connection => {}
                () = head_is_late => {}
                () = state.abort_requested.notified() => {}
                () = connections.aborting.cancelled() => state.cut_off(),
            }
        });
    }

    /// Counts a new connection. At the limit it takes the place of the oldest connection without a
    /// request under way, which costs that client nothing but a new connection. So clients that hold
    /// connections, on purpose or not, cannot keep others out, health probes above all. `None` when
    /// every connection is busy with a request.
    fn admit(self: &Arc<Self>, state: &Arc<ConnectionState>) -> Option<Place> {
        let mut open = self.open();
        let limit = self.limits.max_concurrent_connections;
        if limit.is_some_and(|limit| open.len() >= limit) {
            let waiting = |state: &ConnectionState| state.phase.load(Ordering::Relaxed) != ACTIVE;
            let oldest = *open.iter().find(|(_, state)| waiting(state))?.0;
            if let Some(evicted) = open.remove(&oldest) {
                evicted.evicted.notify_one();
            }
        }
        let id = self.opened.fetch_add(1, Ordering::Relaxed);
        open.insert(id, Arc::clone(state));
        Some(Place {
            connections: Arc::clone(self),
            id,
        })
    }

    fn open(&self) -> MutexGuard<'_, BTreeMap<u64, Arc<ConnectionState>>> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Stops accepting and lets every request finish, until `deadline`.
    pub(crate) async fn close(&self, deadline: Instant) {
        self.stopping.cancel();
        self.listeners.close();
        self.listeners.wait().await;
        self.tasks.close();
        if tokio::time::timeout_at(deadline, self.tasks.wait())
            .await
            .is_err()
        {
            self.aborting.cancel();
            self.tasks.wait().await;
        }
    }
}

/// A connection's place in the limit, given back on drop.
struct Place {
    connections: Arc<Connections>,
    id: u64,
}

impl Drop for Place {
    fn drop(&mut self) {
        self.connections.open().remove(&self.id);
    }
}

/// Between 0.8 and 1.2, so that connections opened together do not all close together.
fn jitter() -> f64 {
    let mut random = [0];
    // Without entropy there is no jitter, which is no reason to fail.
    let _ = getrandom::fill(&mut random);
    0.8 + f64::from(random[0]) / 255.0 * 0.4
}

/// Errors of one connection are over with it. Others, such as running out of file descriptors,
/// would repeat at once.
async fn pause_after(error: &io::Error) {
    use io::ErrorKind::{ConnectionAborted, ConnectionRefused, ConnectionReset};
    if !matches!(
        error.kind(),
        ConnectionAborted | ConnectionRefused | ConnectionReset
    ) {
        tracing::error!(target: "Atli.Reports.Server", "Accepting a connection failed: {error}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// What a connection's socket needs to know of its requests.
#[derive(Debug, Default)]
pub(crate) struct ConnectionState {
    phase: AtomicU8,
    /// How many requests have started, which tells one idle time from the next.
    requests: AtomicU32,
    /// The rest of a request body was refused.
    unread_body: AtomicBool,
    /// Bytes of the current response body that hyper has and the socket has not taken yet. Heads and
    /// framing are not added but do count as taken, so it is low by a few hundred bytes.
    unsent: AtomicUsize,
    sent: AtomicWaker,
    /// The response body finishes the request, not the handler.
    streaming: AtomicBool,
    /// The response has no framing, so that only a reset tells a failure from its end.
    unframed: AtomicBool,
    /// The connection ends before its response does.
    cut_off: AtomicBool,
    abort_requested: Notify,
    /// From here on, a response closes the connection.
    old_at: Option<Instant>,
    /// A new connection needs this one's place.
    evicted: Notify,
}

/// Waiting for the first byte of a request.
const IDLE: u8 = 0;
/// Part of a request's head has arrived.
const HEAD: u8 = 1;
/// A request is being handled.
const ACTIVE: u8 = 2;

impl ConnectionState {
    /// A request's head has arrived.
    pub(crate) fn request_started(&self, request: &Request<Incoming>) {
        self.requests.fetch_add(1, Ordering::Relaxed);
        self.unread_body
            .store(!request.body().is_end_stream(), Ordering::Relaxed);
        self.unframed
            .store(request.version() == Version::HTTP_10, Ordering::Relaxed);
        self.unsent.store(0, Ordering::Relaxed);
        self.streaming.store(false, Ordering::Relaxed);
        self.phase.store(ACTIVE, Ordering::Relaxed);
    }

    /// The whole request body was read. Otherwise the connection closes only after the client has
    /// had time to stop sending.
    pub(crate) fn body_read(&self) {
        self.unread_body.store(false, Ordering::Relaxed);
    }

    /// The response is complete, or will be without further waiting.
    pub(crate) fn request_finished(&self) {
        self.phase.store(IDLE, Ordering::Relaxed);
    }

    pub(crate) fn start_streaming(&self) {
        self.streaming.store(true, Ordering::Relaxed);
    }

    pub(crate) fn is_streaming(&self) -> bool {
        self.streaming.load(Ordering::Relaxed)
    }

    /// The next `count` bytes of the response body are on their way to the socket.
    pub(crate) fn sending(&self, count: usize) {
        self.unsent.fetch_add(count, Ordering::Relaxed);
    }

    /// Ready once the client has taken all of the response but [`UNSENT_AT_END`].
    pub(crate) fn poll_sent(&self, cx: &mut Context<'_>) -> Poll<()> {
        let sent = || self.unsent.load(Ordering::Relaxed) <= UNSENT_AT_END;
        if sent() {
            return Poll::Ready(());
        }
        self.sent.register(cx.waker());
        if sent() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }

    fn written(&self, count: usize) {
        let before = self.unsent.load(Ordering::Relaxed);
        // Only the connection's own task writes, and it is also the one that adds.
        let after = before.saturating_sub(count);
        self.unsent.store(after, Ordering::Relaxed);
        if before > UNSENT_AT_END && after <= UNSENT_AT_END {
            self.sent.wake();
        }
    }

    /// Ends the connection in the middle of a response, even while the client is not reading.
    pub(crate) fn abort(&self) {
        self.cut_off();
        self.abort_requested.notify_one();
    }

    /// Marks the connection as ending early, for whoever drops it.
    fn cut_off(&self) {
        self.cut_off.store(true, Ordering::Relaxed);
    }

    pub(crate) fn is_cut_off(&self) -> bool {
        self.cut_off.load(Ordering::Relaxed)
    }

    pub(crate) fn is_old(&self) -> bool {
        self.old_at.is_some_and(|at| Instant::now() >= at)
    }
}

/// What a connection runs over: TCP, or a pipe in memory for tests, which works on paused time.
trait Transport: AsyncRead + AsyncWrite + Unpin + Send + 'static {
    /// Makes the end of the connection a reset instead of a close.
    fn reset(&self);
}

impl Transport for TcpStream {
    fn reset(&self) {
        let _ = socket2::SockRef::from(self).set_linger(Some(Duration::ZERO));
    }
}

/// A connection's socket, with Kestrel's keep-alive and request-head timeouts and its minimum
/// response rate.
struct Socket<S: Transport> {
    stream: S,
    state: Arc<ConnectionState>,
    keep_alive_timeout: Duration,
    request_headers_timeout: Duration,
    /// The current wait: its phase, the number of requests before it, and when it began.
    waiting: Option<(u8, u32, Instant)>,
    /// Kept across requests and only moved forward when it fires, so requests on a busy
    /// connection cost no timer operation.
    timer: Option<Pin<Box<Sleep>>>,
    linger_until: Option<Instant>,
    min_response_data_rate: Option<DataRate>,
    /// When the client first stopped taking the response, and how much it has taken since. Cleared
    /// once everything is written.
    blocked: Option<(Instant, usize)>,
    write_timer: Option<Pin<Box<Sleep>>>,
}

impl<S: Transport> Socket<S> {
    fn new(stream: S, state: Arc<ConnectionState>, limits: &HttpLimits) -> Self {
        Self {
            stream,
            state,
            keep_alive_timeout: limits.keep_alive_timeout,
            request_headers_timeout: limits.request_headers_timeout,
            waiting: None,
            timer: None,
            linger_until: None,
            min_response_data_rate: limits.min_response_data_rate,
            blocked: None,
            write_timer: None,
        }
    }

    /// Ready when the client has taken too long to send what the current phase waits for.
    fn poll_timeout(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        let phase = self.state.phase.load(Ordering::Relaxed);
        let limit = match phase {
            IDLE => self.keep_alive_timeout,
            HEAD => self.request_headers_timeout,
            _ => return Poll::Pending,
        };
        let requests = self.state.requests.load(Ordering::Relaxed);
        let since = match self.waiting {
            Some((waiting, before, since)) if (waiting, before) == (phase, requests) => since,
            _ => {
                let now = Instant::now();
                self.waiting = Some((phase, requests, now));
                now
            }
        };
        let deadline = since + limit;
        poll_until(&mut self.timer, cx, deadline)
    }

    /// Counts what a write of `length` bytes achieved, and fails it when the client takes the
    /// response more slowly than it must.
    fn watch_write(
        &mut self,
        cx: &mut Context<'_>,
        length: usize,
        result: Poll<io::Result<usize>>,
    ) -> Poll<io::Result<usize>> {
        match result {
            Poll::Ready(Ok(count)) => {
                self.state.written(count);
                if let Some((_, taken)) = &mut self.blocked {
                    *taken += count;
                }
            }
            Poll::Ready(Err(_)) => {}
            Poll::Pending => {
                let Some(rate) = self.min_response_data_rate else {
                    return Poll::Pending;
                };
                let (since, taken) = *self.blocked.get_or_insert_with(|| (Instant::now(), 0));
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "exact far beyond any response's size"
                )]
                let seconds = (taken + length) as f64 / rate.bytes_per_second;
                let allowed = Duration::try_from_secs_f64(seconds)
                    .map_or(FOREVER, |time| time.clamp(rate.grace_period, FOREVER));
                ready!(poll_until(&mut self.write_timer, cx, since + allowed));
                self.state.cut_off();
                return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
            }
        }
        result
    }
}

/// Ready at `deadline`. The timer in `slot` is kept, and only moved forward when it fires.
fn poll_until(
    slot: &mut Option<Pin<Box<Sleep>>>,
    cx: &mut Context<'_>,
    deadline: Instant,
) -> Poll<()> {
    let timer = slot.get_or_insert_with(|| Box::pin(tokio::time::sleep_until(deadline)));
    if timer.deadline() > deadline {
        timer.as_mut().reset(deadline);
    }
    loop {
        ready!(timer.as_mut().poll(cx));
        if Instant::now() >= deadline {
            return Poll::Ready(());
        }
        timer.as_mut().reset(deadline);
    }
}

impl<S: Transport> AsyncRead for Socket<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        let before = buffer.filled().len();
        match Pin::new(&mut this.stream).poll_read(cx, buffer) {
            Poll::Ready(result) => {
                if buffer.filled().len() > before {
                    let _ = this.state.phase.compare_exchange(
                        IDLE,
                        HEAD,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    );
                }
                Poll::Ready(result)
            }
            // The end of the stream: hyper closes an idle connection cleanly on it.
            Poll::Pending => this.poll_timeout(cx).map(Ok),
        }
    }
}

impl<S: Transport> AsyncWrite for Socket<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.stream).poll_write(cx, bytes);
        self.watch_write(cx, bytes.len(), result)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffers: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.stream).poll_write_vectored(cx, buffers);
        let length = buffers.iter().map(|buffer| buffer.len()).sum();
        self.watch_write(cx, length, result)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // hyper flushes only when it has nothing left to write.
        self.blocked = None;
        // After a response it waits for the next request without reading again first, so the wait
        // has to start here.
        let _ = self.poll_timeout(cx);
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        if this.linger_until.is_none() {
            ready!(Pin::new(&mut this.stream).poll_shutdown(cx))?;
            if !this.state.unread_body.load(Ordering::Relaxed) {
                return Poll::Ready(Ok(()));
            }
        }
        // Closing a socket with unread data resets the connection, and a client still sending its
        // body might then never read the response that refused it.
        let deadline = *this
            .linger_until
            .get_or_insert_with(|| Instant::now() + LINGER);
        let mut discarded = [0; 16 * 1024];
        loop {
            let mut buffer = ReadBuf::new(&mut discarded);
            match Pin::new(&mut this.stream).poll_read(cx, &mut buffer) {
                Poll::Ready(Ok(())) if !buffer.filled().is_empty() => {
                    if Instant::now() >= deadline {
                        return Poll::Ready(Ok(()));
                    }
                }
                Poll::Ready(_) => return Poll::Ready(Ok(())),
                Poll::Pending => return poll_until(&mut this.timer, cx, deadline).map(Ok),
            }
        }
    }
}

impl<S: Transport> Drop for Socket<S> {
    fn drop(&mut self) {
        // An HTTP/1.1 client knows a PDF without its last chunk for a broken one. An HTTP/1.0
        // client takes the close itself for the end, so it gets a reset. Only that client: macOS
        // loses one reset in a few hundred when data is under way, and the client then waits for
        // ever.
        if self.state.is_cut_off() && self.state.unframed.load(Ordering::Relaxed) {
            self.stream.reset();
        }
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use reports_core::{
        BoxFuture, ConversionError, ConversionErrorKind, ConvertRequest, Converter, PdfSink,
    };
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream, duplex};

    use super::*;
    use crate::app::{Overrides, Server};

    impl Transport for DuplexStream {
        fn reset(&self) {}
    }

    /// Sends half a PDF, and the other half a minute later. HTML that says `busy` is refused.
    struct SlowConverter;

    impl Converter for SlowConverter {
        fn convert(
            &self,
            request: ConvertRequest,
            sink: PdfSink,
            _: CancellationToken,
        ) -> BoxFuture<'static, Result<u64, ConversionError>> {
            Box::pin(async move {
                if request.html == "busy" {
                    return Err(ConversionError::new(ConversionErrorKind::Busy, "Full."));
                }
                let _ = sink.send(Bytes::from_static(b"%PDF-")).await;
                tokio::time::sleep(Duration::from_mins(1)).await;
                let _ = sink.send(Bytes::from_static(b"%%EOF")).await;
                Ok(10)
            })
        }
    }

    fn connections(limits: &[&str]) -> Arc<Connections> {
        let mut arguments = vec!["--ReportsServer:Authentication:Mode=None".to_owned()];
        arguments.extend(
            limits
                .iter()
                .map(|limit| format!("--Kestrel:Limits:{limit}")),
        );
        let config = crate::load([], arguments).unwrap();
        let overrides = Overrides {
            converter: Some(Arc::new(SlowConverter)),
            metadata: None,
        };
        let server = Server::build(&config, false, overrides).unwrap();
        Connections::new(server.app)
    }

    const PROBE: &str = "GET /health/live HTTP/1.1\r\nHost: x\r\n\r\n";

    struct Client(DuplexStream);

    impl Client {
        async fn connect(connections: &Arc<Connections>) -> Self {
            let (client, server) = duplex(64 * 1024);
            connections.serve(server);
            let client = Self(client);
            client.settle().await;
            client
        }

        /// Lets the server's tasks get as far as they can without time passing.
        async fn settle(&self) {
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
        }

        async fn send(&mut self, text: &str) {
            self.0.write_all(text.as_bytes()).await.unwrap();
            self.settle().await;
        }

        async fn convert(&mut self, html: &str) {
            let body = format!(r#"{{"html":"{html}"}}"#);
            self.send(&format!(
                "POST /convert HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ))
            .await;
        }

        /// Everything up to and including `end`.
        async fn until(&mut self, end: &str) -> String {
            let mut bytes = Vec::new();
            while !bytes.ends_with(end.as_bytes()) {
                let byte = self.0.read_u8().await;
                let byte = byte.unwrap_or_else(|_| {
                    panic!("only {:?} arrived", String::from_utf8_lossy(&bytes))
                });
                bytes.push(byte);
            }
            String::from_utf8(bytes).unwrap()
        }

        /// A liveness probe's response, and whether it says that the connection closes.
        async fn probe(&mut self) -> bool {
            self.send(PROBE).await;
            let response = self.until("}").await;
            assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
            response.contains("\r\nconnection: close\r\n")
        }

        /// Reads to the end of the connection. Returns the rest of the bytes and the time it took.
        async fn closed(&mut self) -> (String, Duration) {
            let started = Instant::now();
            let mut rest = String::new();
            self.0.read_to_string(&mut rest).await.unwrap();
            (rest, started.elapsed())
        }
    }

    const NOW: (String, Duration) = (String::new(), Duration::ZERO);

    #[tokio::test(start_paused = true)]
    async fn clients_that_are_too_slow_are_cut_off() {
        let connections = connections(&["RequestHeadersTimeout=00:00:20"]);
        let mut silent = Client::connect(&connections).await;
        let mut half = Client::connect(&connections).await;
        half.send("GET / HTT").await;
        assert_eq!(
            half.closed().await,
            (String::new(), Duration::from_secs(20))
        );
        // The keep-alive timeout, which starts again after each request.
        assert_eq!(silent.closed().await.1, Duration::from_secs(110));
        let mut idle = Client::connect(&connections).await;
        tokio::time::advance(Duration::from_secs(10)).await;
        assert!(!idle.probe().await);
        assert_eq!(idle.closed().await.1, Duration::from_secs(130));
        // Its request was there before the server first looked.
        let (client, server) = duplex(1024);
        let mut early = Client(client);
        early.0.write_all(PROBE.as_bytes()).await.unwrap();
        connections.serve(server);
        early.until("}").await;
        assert_eq!(early.closed().await.1, Duration::from_secs(130));
        assert!(connections.open().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn an_old_connection_closes_with_its_next_response() {
        let connections = connections(&[]);
        for _ in 0..20 {
            let mut client = Client::connect(&connections).await;
            tokio::time::advance(Duration::from_millis(23_900)).await;
            assert!(!client.probe().await, "30 s less a fifth");
            tokio::time::advance(Duration::from_millis(12_100)).await;
            assert!(client.probe().await, "30 s and a fifth");
            assert_eq!(client.closed().await, NOW);
        }
        let connections = self::connections(&["MaxConnectionAge=-00:00:00.001"]);
        let mut client = Client::connect(&connections).await;
        for _ in 0..100 {
            tokio::time::advance(Duration::from_secs(100)).await;
            assert!(!client.probe().await);
        }
    }

    /// Age never cuts a response short, whether the connection is old before it or gets old during it.
    #[tokio::test(start_paused = true)]
    async fn the_pdf_on_an_old_connection_arrives_whole() {
        let connections = connections(&[]);
        for old in [false, true] {
            let mut client = Client::connect(&connections).await;
            if old {
                tokio::time::advance(Duration::from_secs(40)).await;
            }
            client.convert("x").await;
            let response = client.until("0\r\n\r\n").await;
            assert!(response.contains("%PDF-") && response.contains("%%EOF"));
            assert_eq!(response.contains("connection: close"), old, "{response}");
            if !old {
                assert!(client.probe().await, "the next response closes it");
            }
            assert_eq!(client.closed().await, NOW);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_refusal_sends_the_client_to_another_server() {
        let connections = connections(&[]);
        let mut client = Client::connect(&connections).await;
        client.convert("busy").await;
        let (response, _) = client.closed().await;
        assert!(response.starts_with("HTTP/1.1 503 "), "{response}");
        assert!(response.contains("\r\nconnection: close\r\n"), "{response}");
    }

    /// Whatever the others hold their connections for, short of a request under way.
    #[tokio::test(start_paused = true)]
    async fn at_the_limit_a_probe_takes_the_place_of_a_waiting_connection() {
        let connections = connections(&["MaxConcurrentConnections=3"]);
        let mut busy = Client::connect(&connections).await;
        busy.convert("x").await;
        let mut silent = Client::connect(&connections).await;
        let mut half = Client::connect(&connections).await;
        half.send("GET / HTT").await;

        let mut probe = Client::connect(&connections).await;
        assert_eq!(silent.closed().await, NOW);
        assert!(!probe.probe().await);
        let mut second = Client::connect(&connections).await;
        assert_eq!(half.closed().await, NOW);
        second.convert("x").await;
        // One that had its request and waits for the next is no different.
        let mut third = Client::connect(&connections).await;
        assert_eq!(probe.closed().await, NOW);
        third.convert("x").await;

        // Nobody is cut off for a newcomer.
        let mut fourth = Client::connect(&connections).await;
        assert_eq!(fourth.closed().await, NOW);
        for client in [&mut busy, &mut second, &mut third] {
            assert!(client.until("0\r\n\r\n").await.contains("%%EOF"));
        }
        assert_eq!(connections.open().len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn closing_waits_for_requests_but_not_past_the_deadline() {
        for (budget, complete) in [(90, true), (10, false)] {
            let connections = connections(&[]);
            let mut idle = Client::connect(&connections).await;
            let mut busy = Client::connect(&connections).await;
            busy.convert("x").await;
            let deadline = Instant::now() + Duration::from_secs(budget);
            let started = Instant::now();
            let (rest, idle, ()) =
                tokio::join!(busy.closed(), idle.closed(), connections.close(deadline));
            assert_eq!(idle, NOW);
            assert_eq!(rest.0.ends_with("0\r\n\r\n"), complete, "{}", rest.0);
            assert_eq!(started.elapsed().as_secs(), if complete { 60 } else { 10 });
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_that_waits_when_the_server_stops_is_answered() {
        // The order in which a task looks at its events must not matter, so a few times.
        for _ in 0..50 {
            let connections = connections(&[]);
            let (client, server) = duplex(64 * 1024);
            let mut client = Client(client);
            client.0.write_all(PROBE.as_bytes()).await.unwrap();
            connections.serve(server);
            let deadline = Instant::now() + Duration::from_secs(30);
            let ((response, _), ()) = tokio::join!(client.closed(), connections.close(deadline));
            assert!(response.starts_with("HTTP/1.1 200 "), "{response:?}");
        }
    }

    #[tokio::test]
    async fn clients_that_wait_to_be_accepted_when_the_server_stops_are_answered() {
        use std::io::{Read as _, Write as _};

        let connections = connections(&[]);
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        connections.listen(listener);
        // The server's task does not run until the first await.
        let clients: Vec<_> = (0..10)
            .map(|_| {
                let mut client = std::net::TcpStream::connect(address).unwrap();
                client.write_all(PROBE.as_bytes()).unwrap();
                client
            })
            .collect();
        connections
            .close(Instant::now() + Duration::from_secs(5))
            .await;
        for mut client in clients {
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            assert!(response.starts_with("HTTP/1.1 200 "), "{response:?}");
        }
    }

    /// Half a head is no request yet, so it cannot hold a stopping server up as one does.
    #[tokio::test(start_paused = true)]
    async fn closing_gives_half_a_head_two_seconds() {
        let connections = connections(&[]);
        let mut half = Client::connect(&connections).await;
        half.send("GET / HTT").await;
        let mut slow = Client::connect(&connections).await;
        let (start, end) = PROBE.split_at(9);
        slow.send(start).await;
        let started = Instant::now();
        let finish = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            slow.send(end).await;
            slow.closed().await.0
        };
        let deadline = started + Duration::from_secs(80);
        let (half, response, ()) = tokio::join!(half.closed(), finish, connections.close(deadline));
        assert_eq!(half, (String::new(), Duration::from_secs(2)));
        assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
        assert_eq!(started.elapsed(), Duration::from_secs(2));
    }
}
