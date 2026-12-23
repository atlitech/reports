use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use bytes::Bytes;
use reports_core::TimeSpan;
use tokio_util::sync::CancellationToken;

use super::{Connection, Message, Reply};
use crate::error::EngineError;

/// Handles an event of a session, given its method and `params` object, on the connection's reader.
type EventHandler = Arc<dyn Fn(&Session, &str, &Bytes) -> Result<(), EngineError> + Send + Sync>;

/// A flat-mode session attached to one page target, sharing the browser's connection.
#[derive(Clone)]
pub(crate) struct Session(Arc<Inner>);

struct Inner {
    connection: Connection,
    id: Arc<str>,
    target_id: String,
    handlers: Mutex<Vec<EventHandler>>,
    reason: OnceLock<EngineError>,
    /// Cancelled once `reason` is set.
    terminated: CancellationToken,
}

impl Session {
    pub(super) fn new(connection: Connection, id: Arc<str>, target_id: String) -> Self {
        Self(Arc::new(Inner {
            connection,
            id,
            target_id,
            handlers: Mutex::default(),
            reason: OnceLock::new(),
            terminated: CancellationToken::new(),
        }))
    }

    pub(super) fn id(&self) -> &Arc<str> {
        &self.0.id
    }

    /// The page target. For a page, this is also its main frame's ID.
    pub(crate) fn target_id(&self) -> &str {
        &self.0.target_id
    }

    /// Why the session ended: the page crashed or detached, broke the network policy, or the
    /// connection closed.
    pub(crate) fn reason(&self) -> Option<EngineError> {
        self.0.reason.get().cloned()
    }

    /// Waits until the session ends and returns why.
    pub(crate) async fn terminated(&self) -> EngineError {
        self.0.terminated.cancelled().await;
        self.reason().unwrap_or(EngineError::TargetCrashed)
    }

    /// Calls `handler` for the session's events until the session is detached. The handler must not
    /// hold the session itself, or neither would ever be freed.
    pub(crate) fn subscribe(
        &self,
        handler: impl Fn(&Self, &str, &Bytes) -> Result<(), EngineError> + Send + Sync + 'static,
    ) {
        self.handlers().push(Arc::new(handler));
    }

    pub(crate) fn message(&self, method: &'static str) -> Message {
        self.0.connection.session_message(method, Some(&self.0.id))
    }

    /// Queues a command. Its reply can be awaited later, or dropped to give up on it.
    pub(crate) fn start(&self, message: Message) -> Result<Reply, EngineError> {
        self.0.connection.start_command(message, Some(self))
    }

    /// Sends a command and waits for its result.
    pub(crate) async fn send(&self, message: Message) -> Result<Bytes, EngineError> {
        self.start(message)?.wait().await
    }

    /// Queues a command whose reply nobody needs. Failures are ignored.
    pub(crate) fn post(&self, message: Message) {
        self.0.connection.post(message);
    }

    /// Fails the session's pending and future commands with `reason`.
    pub(crate) fn fail(&self, reason: &EngineError) {
        self.0.connection.terminate_session(&self.0.id, reason);
    }

    /// How long the browser may take for one command.
    pub(crate) fn command_timeout(&self) -> TimeSpan {
        self.0.connection.command_timeout()
    }

    /// Ends the connection, and this session with it, if the browser itself no longer answers.
    pub(crate) async fn check_browser(&self) {
        self.0.connection.close_if_hung().await;
    }

    /// Stops routing events to the session.
    pub(crate) fn detach(&self) {
        self.0.connection.detach(&self.0.id);
        self.handlers().clear();
    }

    pub(super) fn terminate(&self, reason: EngineError) {
        if self.0.reason.set(reason).is_ok() {
            self.0.terminated.cancel();
        }
    }

    pub(super) fn on_event(&self, method: &str, parameters: &Bytes) -> Result<(), EngineError> {
        if matches!(method, "Inspector.targetCrashed" | "Inspector.detached") {
            self.fail(&EngineError::TargetCrashed);
            return Ok(());
        }
        let handlers = self.handlers().clone();
        handlers
            .iter()
            .try_for_each(|handler| handler(self, method, parameters))
    }

    fn handlers(&self) -> std::sync::MutexGuard<'_, Vec<EventHandler>> {
        self.0
            .handlers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}
