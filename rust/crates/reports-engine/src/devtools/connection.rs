use std::{
    collections::HashMap,
    fmt, io,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicI32, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use reports_core::TimeSpan;
use serde::Deserialize;
use tokio::{
    net::{TcpStream, UnixStream, unix::OwnedWriteHalf},
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{Instant, timeout},
};
use tokio_util::sync::CancellationToken;
use tokio_websockets::{ClientBuilder, Config, Limits, WebSocketStream};

use super::{
    Message, Session,
    json::{Malformed, members, string_contents},
    pipe::{self, Ends, PipeReader, Received},
};
use crate::{
    error::EngineError,
    telemetry::{DEVTOOLS_RECEIVED, DEVTOOLS_SENT, category::CONNECTION},
};

/// The largest message the connection stores. The engine asks for nothing longer than a piece of a PDF
/// (1.4 MB). Longer ones come from documents with scripts: `Network` events quote each `data:` URL whole,
/// and such a document fits in a request (30 MB by default). This is twice that, for what JSON has to
/// escape. A script can make its page send far more, and all of it would be in this process's memory.
pub(crate) const MAX_MESSAGE_SIZE: usize = 64 * 1024 * 1024;

/// How long the browser may take to say its version before it counts as hung, twice in a row. It answers
/// that whatever its pages do.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// How much of a message the browser must read per second, once the time for a command has passed. It reads
/// hundreds of times as much, unless it gets hardly any processor time.
const MIN_BYTES_PER_SECOND: u32 = 4 * 1024 * 1024;

const CLOSED: EngineError = EngineError::ConnectionClosed("The DevTools connection was closed.");
const HUNG: EngineError = EngineError::ConnectionClosed("The browser stopped answering.");

/// A connection to a browser's `DevTools`, over a WebSocket or a pipe, shared by the browser itself and any
/// number of page sessions attached in flat mode.
///
/// Two tasks own the socket. The writer takes finished messages from a queue, so messages never
/// interleave and a caller that goes away cannot interrupt one halfway. The reader dispatches replies
/// and events; event handlers run on it, so they must be quick.
///
/// Every command is registered before it is queued, so a reply cannot arrive too early. A reply is a
/// slice of the received message, not a copy. When the socket closes, every pending command and
/// every session fails.
///
/// The WebSocket library is tokio-websockets because it masks outgoing messages in place and writes
/// them with one `writev`; tungstenite copies each into a buffer and moves the rest of that buffer
/// after every partial write. Over loopback, messages of 1 MiB cost about 20% less client CPU to
/// send and 30% less to receive than with tungstenite. fastwebsockets was as fast, but reading and
/// writing at once needs its unstable split.
#[derive(Clone)]
pub(crate) struct Connection(Arc<Shared>);

struct Shared {
    endpoint: String,
    command_timeout: TimeSpan,
    last_id: AtomicI32,
    outgoing: mpsc::UnboundedSender<Outgoing>,
    /// Cancelled once `State::close_reason` is set.
    closed: CancellationToken,
    /// Never held across I/O, an await, or an event handler.
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    close_reason: Option<EngineError>,
    pending: HashMap<i32, PendingCommand>,
    sessions: HashMap<Arc<str>, Session>,
}

struct PendingCommand {
    method: &'static str,
    session_id: Option<Arc<str>>,
    /// When the command was handed to the operating system.
    sent: Option<Instant>,
    reply: oneshot::Sender<Result<Bytes, EngineError>>,
}

struct Outgoing {
    id: i32,
    json: Vec<u8>,
    /// Whether to send it only while somebody waits for its reply.
    awaited: bool,
}

type Socket = WebSocketStream<TcpStream>;

enum Writer {
    WebSocket(SplitSink<Socket, tokio_websockets::Message>),
    Pipe(OwnedWriteHalf),
}

impl Writer {
    async fn send(&mut self, json: Vec<u8>) -> io::Result<()> {
        match self {
            Self::WebSocket(sink) => sink
                .send(tokio_websockets::Message::text(json))
                .await
                .map_err(io::Error::other),
            Self::Pipe(stream) => pipe::write(stream, json).await,
        }
    }
}

enum Reader {
    WebSocket(SplitStream<Socket>),
    Pipe(PipeReader),
}

/// Why there are no more messages. A WebSocket message that is too long is one reason: the library cannot
/// skip it.
enum Ended {
    /// The browser said goodbye.
    Closed,
    Lost(String),
}

impl Reader {
    async fn next(&mut self) -> Result<Received, Ended> {
        match self {
            Self::WebSocket(stream) => loop {
                match stream.next().await {
                    Some(Ok(message)) if message.is_text() || message.is_binary() => {
                        return Ok(Received::Message(message.into_payload().into()));
                    }
                    Some(Ok(message)) if message.is_close() => return Err(Ended::Closed),
                    Some(Ok(_)) => {}
                    Some(Err(error)) => return Err(Ended::Lost(error.to_string())),
                    None => {
                        return Err(Ended::Lost(
                            "The browser closed the connection without a close handshake."
                                .to_owned(),
                        ));
                    }
                }
            },
            Self::Pipe(reader) => match reader.next().await {
                Ok(Some(message)) => Ok(message),
                Ok(None) => Err(Ended::Lost("The browser closed its pipe.".to_owned())),
                Err(error) => Err(Ended::Lost(error.to_string())),
            },
        }
    }
}

impl Connection {
    /// Connects to `endpoint`, a `ws://` URL on the loopback interface.
    pub(crate) async fn connect(
        endpoint: &str,
        command_timeout: TimeSpan,
    ) -> Result<Self, EngineError> {
        let failed = |error: String| EngineError::Unexpected(error);
        let uri: http::Uri = endpoint
            .parse()
            .map_err(|error| failed(format!("{error}")))?;
        let (Some("ws"), Some(host), Some(port)) = (uri.scheme_str(), uri.host(), uri.port_u16())
        else {
            return Err(failed(format!("'{endpoint}' is not a ws:// address")));
        };
        let stream = TcpStream::connect((host.trim_matches(['[', ']']), port))
            .await
            .map_err(|error| failed(error.to_string()))?;
        stream
            .set_nodelay(true)
            .map_err(|error| failed(error.to_string()))?;
        let (socket, _) = ClientBuilder::from_uri(uri)
            // DevTools messages are single frames in both directions.
            .config(Config::default().frame_size(usize::MAX))
            .limits(Limits::default().max_payload_len(Some(MAX_MESSAGE_SIZE)))
            .connect_on(stream)
            .await
            .map_err(|error| failed(error.to_string()))?;
        let (sink, stream) = socket.split();
        Ok(Self::start(
            Reader::WebSocket(stream),
            Writer::WebSocket(sink),
            endpoint.to_owned(),
            command_timeout,
        ))
    }

    /// Talks to the browser that has the other end of `stream` as its debugging pipe.
    pub(crate) fn over_pipe(stream: UnixStream, command_timeout: TimeSpan) -> Self {
        let (reader, writer) = stream.into_split();
        Self::start(
            Reader::Pipe(PipeReader::new(reader, MAX_MESSAGE_SIZE)),
            Writer::Pipe(writer),
            "the browser's pipe".to_owned(),
            command_timeout,
        )
    }

    fn start(reader: Reader, writer: Writer, endpoint: String, command_timeout: TimeSpan) -> Self {
        let (outgoing, queue) = mpsc::unbounded_channel();
        let connection = Self(Arc::new(Shared {
            endpoint,
            command_timeout,
            last_id: AtomicI32::new(0),
            outgoing,
            closed: CancellationToken::new(),
            state: Mutex::default(),
        }));
        spawn_detached(connection.clone().write(writer, queue));
        spawn_detached(connection.clone().read(reader));
        connection
    }

    /// Whether the connection can still send commands.
    pub(crate) fn is_open(&self) -> bool {
        !self.0.closed.is_cancelled()
    }

    /// Completes once the connection has closed, for whatever reason.
    pub(crate) fn closed(&self) -> CancellationToken {
        self.0.closed.clone()
    }

    pub(super) fn command_timeout(&self) -> TimeSpan {
        self.0.command_timeout
    }

    /// Starts a command for the browser itself.
    pub(crate) fn message(&self, method: &'static str) -> Message {
        self.session_message(method, None)
    }

    pub(super) fn session_message(
        &self,
        method: &'static str,
        session_id: Option<&str>,
    ) -> Message {
        let id = self.0.last_id.fetch_add(1, Ordering::Relaxed) + 1;
        Message::new(id, method, session_id, self.0.command_timeout)
    }

    /// Sends a command to the browser and waits for its result.
    pub(crate) async fn send(&self, message: Message) -> Result<Bytes, EngineError> {
        self.start_command(message, None)?.wait().await
    }

    /// Queues a command. Its reply can be awaited later, or dropped to give up on it.
    pub(super) fn start_command(
        &self,
        message: Message,
        session: Option<&Session>,
    ) -> Result<Reply, EngineError> {
        let (id, method, timeout) = (message.id, message.method, message.timeout);
        let json = message.finish()?;
        let (sender, receiver) = oneshot::channel();
        {
            let mut state = self.0.lock();
            if let Some(reason) = &state.close_reason {
                return Err(reason.clone());
            }
            if let Some(session) = session
                && !state.sessions.contains_key(session.id())
            {
                return Err(session.reason().unwrap_or(EngineError::TargetCrashed));
            }
            state.pending.insert(
                id,
                PendingCommand {
                    method,
                    session_id: session.map(|session| Arc::clone(session.id())),
                    sent: None,
                    reply: sender,
                },
            );
        }
        let reply = Reply {
            connection: self.clone(),
            session: session.cloned(),
            id,
            method,
            timeout,
            receiver,
        };
        self.queue(id, json, true);
        Ok(reply)
    }

    /// Queues a command whose reply nobody needs. Failures are ignored.
    pub(super) fn post(&self, message: Message) {
        let id = message.id;
        if let Ok(json) = message.finish() {
            self.queue(id, json, false);
        }
    }

    fn queue(&self, id: i32, json: Vec<u8>, awaited: bool) {
        // Fails only once the connection has closed, which fails the pending command itself. The queue has
        // no bound of its own, which would let one document stop the commands of all others. A conversion
        // has a few commands under way, and as many more as `NetworkController` allows its requests.
        let _ = self.0.outgoing.send(Outgoing { id, json, awaited });
    }

    /// Registers a flat-mode session, so its events and failures are routed to it.
    pub(crate) fn attach(&self, session_id: &str, target_id: String) -> Session {
        let id: Arc<str> = Arc::from(session_id);
        let session = Session::new(self.clone(), Arc::clone(&id), target_id);
        let mut state = self.0.lock();
        if let Some(reason) = state.close_reason.clone() {
            drop(state);
            session.terminate(reason);
        } else {
            state.sessions.insert(id, session.clone());
        }
        session
    }

    /// Stops routing events to a session.
    pub(super) fn detach(&self, session_id: &str) {
        self.0.lock().sessions.remove(session_id);
    }

    /// Fails a session and every command waiting on it.
    pub(super) fn terminate_session(&self, session_id: &str, reason: &EngineError) {
        let pending = {
            let mut state = self.0.lock();
            // While the state is locked: a command that no longer finds the session reports its reason.
            if let Some(session) = state.sessions.remove(session_id) {
                session.terminate(reason.clone());
            }
            state
                .pending
                .extract_if(|_, command| command.session_id.as_deref() == Some(session_id))
                .collect::<Vec<_>>()
        };
        for (_, command) in pending {
            let _ = command.reply.send(Err(reason.clone()));
        }
    }

    /// Closes the connection, even in the middle of a message.
    pub(crate) fn close(&self) {
        self.close_with(&CLOSED);
    }

    fn close_with(&self, reason: &EngineError) {
        let (pending, sessions) = {
            let mut state = self.0.lock();
            if state.close_reason.is_some() {
                return;
            }
            state.close_reason = Some(reason.clone());
            self.0.closed.cancel();
            (
                std::mem::take(&mut state.pending),
                std::mem::take(&mut state.sessions),
            )
        };
        for session in sessions.into_values() {
            session.terminate(reason.clone());
        }
        for command in pending.into_values() {
            let _ = command.reply.send(Err(reason.clone()));
        }
    }

    async fn write(self, mut writer: Writer, mut queue: mpsc::UnboundedReceiver<Outgoing>) {
        let closed = self.0.closed.clone();
        let write = async {
            while let Some(Outgoing { id, json, awaited }) = queue.recv().await {
                if awaited && !self.0.lock().pending.contains_key(&id) {
                    // The sender gave up before its turn came.
                    continue;
                }
                DEVTOOLS_SENT.fetch_add(json.len() as u64, Ordering::Relaxed);
                // The time to write a message counts against no command, so a browser that has stopped
                // reading has to be noticed here. Asking it would not help: the question would have to wait
                // for this message.
                let limit = self.time_to_write(json.len()).unwrap_or(Duration::MAX);
                let Ok(sent) = timeout(limit, writer.send(json)).await else {
                    self.close_as_hung();
                    return Ok(());
                };
                sent?;
                if let Some(command) = self.0.lock().pending.get_mut(&id) {
                    command.sent = Some(Instant::now());
                }
            }
            Ok::<_, io::Error>(())
        };
        // Only closing the connection stops a message halfway.
        tokio::select! {
            biased;
            () = closed.cancelled() => {}
            result = write => if result.is_err() {
                self.close_with(&EngineError::ConnectionClosed(
                    "The DevTools connection failed while sending a command.",
                ));
            }
        }
    }

    async fn read(self, mut reader: Reader) {
        let closed = self.0.closed.clone();
        let read = async {
            loop {
                match reader.next().await {
                    Ok(Received::TooLong(ends)) => {
                        DEVTOOLS_RECEIVED.fetch_add(ends.length as u64, Ordering::Relaxed);
                        self.refuse(&ends);
                    }
                    Ok(Received::Message(message)) => {
                        DEVTOOLS_RECEIVED.fetch_add(message.len() as u64, Ordering::Relaxed);
                        if let Err(error) = self.dispatch(&message) {
                            // One malformed message must not take the connection down.
                            tracing::warn!(
                                target: CONNECTION,
                                event_id = 101,
                                exception = %error,
                                "Ignored a malformed DevTools message from {}",
                                self.0.endpoint
                            );
                        }
                    }
                    Err(Ended::Closed) => {
                        return "The browser closed the DevTools connection.";
                    }
                    Err(Ended::Lost(error)) => {
                        tracing::warn!(
                            target: CONNECTION,
                            event_id = 100,
                            exception = %error,
                            "The DevTools connection to {} was lost",
                            self.0.endpoint
                        );
                        return "The DevTools connection to the browser was lost.";
                    }
                }
            }
        };
        tokio::select! {
            biased;
            () = closed.cancelled() => {}
            reason = read => self.close_with(&EngineError::ConnectionClosed(reason)),
        }
    }

    fn dispatch(&self, message: &Bytes) -> Result<(), MalformedMessage> {
        let mut id = None;
        let mut method = None;
        let mut session_id = None;
        let mut result = None;
        let mut parameters = None;
        let mut error = None;
        for member in members(message) {
            let (name, value) = member?;
            match name {
                b"id" => id = Some(serde_json::from_slice::<i32>(&message[value])?),
                b"method" => method = Some(value),
                b"sessionId" => session_id = Some(value),
                b"result" => result = Some(value),
                b"params" => parameters = Some(value),
                b"error" => error = Some(value),
                _ => {}
            }
        }

        if let Some(id) = id {
            // A missing entry means the sender gave up: drop the reply.
            let Some(command) = self.0.lock().pending.remove(&id) else {
                return Ok(());
            };
            let reply = match error {
                Some(error) => Err(protocol_error(command.method, &message[error])),
                None => Ok(result.map_or(Bytes::from_static(b"{}"), |range| message.slice(range))),
            };
            let _ = command.reply.send(reply);
        } else if let Some(method) = method {
            let method = plain_string(&message[method])?;
            let session_id = session_id
                .map(|value| plain_string(&message[value]))
                .transpose()?;
            let parameters =
                parameters.map_or(Bytes::from_static(b"{}"), |range| message.slice(range));
            self.dispatch_event(method, session_id, &parameters);
        }
        Ok(())
    }

    /// Fails whoever a message that was too long is about, and nobody else: its session, or else the
    /// command it answers.
    fn refuse(&self, ends: &Ends) {
        tracing::warn!(
            target: CONNECTION,
            event_id = 103,
            "Skipped a DevTools message of {} bytes from {}",
            ends.length,
            self.0.endpoint
        );
        let reason = EngineError::Protocol {
            code: 0,
            message: format!(
                "The page made the browser send a message of more than {} MiB.",
                MAX_MESSAGE_SIZE / (1024 * 1024)
            ),
        };
        if let Some(session_id) = last_session_id(&ends.tail) {
            self.terminate_session(session_id, &reason);
        } else if let Some(Ok((b"id", value))) = members(&ends.head).next()
            && let Ok(id) = serde_json::from_slice(&ends.head[value])
            && let Some(command) = self.0.lock().pending.remove(&id)
        {
            let _ = command.reply.send(Err(reason));
        }
    }

    /// Closes the connection if the browser itself no longer answers. A page that hangs does not keep it
    /// from answering.
    pub(super) async fn close_if_hung(&self) {
        let limit = self.0.command_timeout.limit().unwrap_or(PROBE_TIMEOUT);
        for _ in 0..2 {
            let Ok(mut probe) = self.start_command(self.message("Browser.getVersion"), None) else {
                return;
            };
            // Counted from now, not from when it is sent: a browser that hangs may not read it.
            if let Ok(answer) = timeout(limit.min(PROBE_TIMEOUT), &mut probe.receiver).await
                && !matches!(answer, Ok(Err(EngineError::ConnectionClosed(_))) | Err(_))
            {
                return;
            }
        }
        self.close_as_hung();
    }

    fn close_as_hung(&self) {
        tracing::warn!(
            target: CONNECTION,
            event_id = 104,
            "The browser at {} stopped answering",
            self.0.endpoint
        );
        self.close_with(&HUNG);
    }

    /// How long the browser may take to read a message of `length` bytes.
    fn time_to_write(&self, length: usize) -> Option<Duration> {
        let length = u32::try_from(length).unwrap_or(u32::MAX);
        let reading = Duration::from_secs(length.into()) / MIN_BYTES_PER_SECOND;
        Some(self.0.command_timeout.limit()?.saturating_add(reading))
    }

    fn dispatch_event(&self, method: &str, session_id: Option<&str>, parameters: &Bytes) {
        if let Some(session_id) = session_id {
            let session = self.0.lock().sessions.get(session_id).cloned();
            if let Some(session) = session
                && let Err(error) = session.on_event(method, parameters)
            {
                tracing::warn!(
                    target: CONNECTION,
                    event_id = 102,
                    exception = %error,
                    "A DevTools event handler failed for '{method}'"
                );
            }
        } else if method == "Target.detachedFromTarget" {
            // The page's session ended without the engine asking: its target crashed or was closed.
            #[derive(Deserialize)]
            struct Detached {
                #[serde(rename = "sessionId")]
                session_id: String,
            }
            if let Ok(detached) = serde_json::from_slice::<Detached>(parameters) {
                self.terminate_session(&detached.session_id, &EngineError::TargetCrashed);
            }
        }
    }
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Connection({})", self.0.endpoint)
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Runs a task that ends with the connection it belongs to.
fn spawn_detached(task: impl Future<Output = ()> + Send + 'static) {
    let _: JoinHandle<()> = tokio::spawn(task);
}

/// A command under way. Dropping it gives up on the command: its reply is discarded, and if it has
/// not been sent yet, it never is.
pub(crate) struct Reply {
    connection: Connection,
    session: Option<Session>,
    id: i32,
    method: &'static str,
    timeout: TimeSpan,
    receiver: oneshot::Receiver<Result<Bytes, EngineError>>,
}

impl Reply {
    /// Waits for the command's result, for at most its timeout counted from when it was sent.
    pub(crate) async fn wait(mut self) -> Result<Bytes, EngineError> {
        let reply = self.receive().await;
        match (reply, &self.session) {
            // The reason the session ended says more than what that did to the command.
            (Err(error), Some(session)) => Err(session.reason().unwrap_or(error)),
            (reply, _) => reply,
        }
    }

    async fn receive(&mut self) -> Result<Bytes, EngineError> {
        let Some(timeout) = self.timeout.limit() else {
            return (&mut self.receiver).await.unwrap_or(Err(CLOSED));
        };
        let mut deadline = Instant::now() + timeout;
        loop {
            if let Ok(reply) = tokio::time::timeout_at(deadline, &mut self.receiver).await {
                return reply.unwrap_or(Err(CLOSED));
            }
            // Time spent behind other messages in the queue does not count.
            let command = self
                .connection
                .0
                .lock()
                .pending
                .get(&self.id)
                .map(|c| c.sent);
            let Some(sent) = command else {
                // The reply won the race against the timer.
                return (&mut self.receiver).await.unwrap_or(Err(CLOSED));
            };
            let due = sent.unwrap_or_else(Instant::now) + timeout;
            if due <= Instant::now() {
                self.connection.close_if_hung().await;
                if let Some(reason) = self.connection.0.lock().close_reason.clone() {
                    return Err(reason);
                }
                return Err(EngineError::CommandTimeout {
                    method: self.method,
                    timeout: self.timeout,
                });
            }
            deadline = due;
        }
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        self.connection.0.lock().pending.remove(&self.id);
    }
}

#[derive(Debug, thiserror::Error)]
enum MalformedMessage {
    #[error(transparent)]
    Structure(#[from] Malformed),
    #[error(transparent)]
    Value(#[from] serde_json::Error),
    #[error("not a plain string")]
    Text,
}

/// A string without escapes, which protocol names and IDs never need.
fn plain_string(value: &[u8]) -> Result<&str, MalformedMessage> {
    string_contents(value)
        .and_then(|text| std::str::from_utf8(text).ok())
        .ok_or(MalformedMessage::Text)
}

/// The session a message belongs to, given its end. Chromium writes `"sessionId":"…"}` last. Nothing a
/// document says can look like that: its quotes are escaped, and what else ends a message ends in `}}`.
fn last_session_id(tail: &[u8]) -> Option<&str> {
    let value = tail.strip_suffix(b"\"}")?;
    let start = memchr::memrchr(b'"', value)?;
    value[..start].strip_suffix(b",\"sessionId\":")?;
    std::str::from_utf8(&value[start + 1..]).ok()
}

fn protocol_error(method: &str, error: &[u8]) -> EngineError {
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct ProtocolError {
        code: i64,
        message: Option<String>,
    }
    let error: ProtocolError = serde_json::from_slice(error).unwrap_or_default();
    EngineError::Protocol {
        code: error.code,
        message: format!(
            "{method} failed: {} ({})",
            error.message.as_deref().unwrap_or("Unknown error"),
            error.code
        ),
    }
}

#[cfg(test)]
impl Connection {
    pub(crate) fn pending(&self) -> usize {
        self.0.lock().pending.len()
    }
}
