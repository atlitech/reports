//! Accepts connections and gives each the timeouts and the endings hyper leaves to its caller.

use std::{
    io,
    pin::{Pin, pin},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicUsize, Ordering},
    },
    task::{Context, Poll, ready},
    time::Duration,
};

use futures_util::task::AtomicWaker;
use http_body::Body as _;
use hyper::{Request, Version, body::Incoming, server::conn::http1};
use hyper_util::rt::TokioIo;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::{Notify, Semaphore},
    time::{Instant, Sleep},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::{
    http_service::HttpService,
    settings::{DataRate, FOREVER, HttpLimits},
};

/// How long a closing connection keeps reading a request body nobody wants, so that the client
/// gets to read the response instead of a reset. Kestrel waits as long.
const LINGER: Duration = Duration::from_secs(5);

/// How much of a response may still be unsent when its request counts as over. Kestrel lets a
/// handler finish with as much in its output buffer.
const UNSENT_AT_END: usize = 64 * 1024;

/// Serves `listener` until `stopping`, then tells every connection to finish its request and close.
/// `aborting` ends them at once. The tracker holds one task per connection.
pub(crate) async fn serve(
    listener: TcpListener,
    service: HttpService,
    limits: HttpLimits,
    connections: TaskTracker,
    stopping: CancellationToken,
    aborting: CancellationToken,
) {
    let permits = limits
        .max_concurrent_connections
        .map(|count| Arc::new(Semaphore::new(count.min(Semaphore::MAX_PERMITS))));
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
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            () = stopping.cancelled() => return,
        };
        let stream = match accepted {
            Ok((stream, _)) => stream,
            Err(error) => {
                pause_after(&error).await;
                continue;
            }
        };
        let permit = match &permits {
            None => None,
            Some(permits) => match Arc::clone(permits).try_acquire_owned() {
                Ok(permit) => Some(permit),
                // Kestrel closes a connection over the limit too.
                Err(_) => continue,
            },
        };
        // Without it a small write can wait for the client's delayed acknowledgement.
        let _ = stream.set_nodelay(true);
        let state = Arc::new(ConnectionState::default());
        let socket = Socket::new(stream, Arc::clone(&state), &limits);
        let service = service.clone();
        let abort = Arc::clone(&state);
        let connection = protocol.serve_connection(
            TokioIo::new(socket),
            hyper::service::service_fn(move |request: Request<Incoming>| {
                service.call(request, Arc::clone(&state))
            }),
        );
        let (stopping, aborting) = (stopping.clone(), aborting.clone());
        connections.spawn(async move {
            let _permit = permit;
            let mut connection = pin!(connection);
            tokio::select! {
                // An error is the client's doing, or an abort of ours: nothing to report.
                _ = connection.as_mut() => return,
                () = abort.abort_requested.notified() => return,
                () = stopping.cancelled() => connection.as_mut().graceful_shutdown(),
            }
            tokio::select! {
                _ = connection => {}
                () = abort.abort_requested.notified() => {}
                () = aborting.cancelled() => abort.cut_off(),
            }
        });
    }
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
    aborted: AtomicBool,
    /// The connection ends before its response does.
    cut_off: AtomicBool,
    abort_requested: Notify,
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
        self.aborted.store(true, Ordering::Relaxed);
        self.cut_off();
        self.abort_requested.notify_one();
    }

    /// Marks the connection as ending early, for whoever drops it.
    fn cut_off(&self) {
        self.cut_off.store(true, Ordering::Relaxed);
    }

    pub(crate) fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::Relaxed)
    }
}

/// A connection's socket, with Kestrel's keep-alive and request-head timeouts and its minimum
/// response rate.
struct Socket {
    stream: TcpStream,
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

impl Socket {
    fn new(stream: TcpStream, state: Arc<ConnectionState>, limits: &HttpLimits) -> Self {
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
                #[allow(clippy::cast_precision_loss)] // Exact far beyond any response's size.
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

impl AsyncRead for Socket {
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

impl AsyncWrite for Socket {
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

impl Drop for Socket {
    fn drop(&mut self) {
        // An HTTP/1.1 client knows a PDF without its last chunk for a broken one. An HTTP/1.0
        // client takes the close itself for the end, so it gets a reset. Only that client: macOS
        // loses one reset in a few hundred when data is under way, and the client then waits for
        // ever.
        if self.state.cut_off.load(Ordering::Relaxed) && self.state.unframed.load(Ordering::Relaxed)
        {
            let _ = socket2::SockRef::from(&self.stream).set_linger(Some(Duration::ZERO));
        }
    }
}
