use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use tokio::{net::TcpListener, task::JoinHandle};
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::{devtools::Session, error::EngineError};

/// A browser context's proxy, which closes every connection at once and fails the conversion. It
/// catches what the page's request interception does not see: workers, popups, and
/// WebSocket connections.
pub(crate) struct DenyProxy {
    address: String,
    state: Arc<Mutex<State>>,
    stop: DropGuard,
    task: JoinHandle<()>,
}

#[derive(Default)]
struct State {
    rejected: bool,
    session: Option<Session>,
}

impl DenyProxy {
    pub(crate) async fn start() -> Result<Self, EngineError> {
        let failed = |error: std::io::Error| EngineError::Unexpected(error.to_string());
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.map_err(failed)?;
        let address = format!("http://{}", listener.local_addr().map_err(failed)?);
        let state = Arc::new(Mutex::new(State::default()));
        let stop = CancellationToken::new();
        let task = tokio::spawn(reject(listener, Arc::clone(&state), stop.clone()));
        Ok(Self {
            address,
            state,
            stop: stop.drop_guard(),
            task,
        })
    }

    pub(crate) fn address(&self) -> &str {
        &self.address
    }

    /// Fails `session` when the proxy rejects a connection, or at once if it already has.
    pub(super) fn guard(&self, session: &Session) {
        let mut state = lock(&self.state);
        if state.rejected {
            session.fail(&EngineError::PolicyDenied);
        }
        state.session = Some(session.clone());
    }

    /// Stops listening.
    pub(super) async fn dispose(self) {
        drop(self.stop);
        let _ = self.task.await;
    }
}

async fn reject(listener: TcpListener, state: Arc<Mutex<State>>, stop: CancellationToken) {
    loop {
        let accepted = tokio::select! {
            biased;
            () = stop.cancelled() => return,
            accepted = listener.accept() => accepted,
        };
        if accepted.is_err() {
            // Out of file descriptors, say. Do not spin.
            tokio::time::sleep(Duration::from_millis(10)).await;
            continue;
        }
        let mut state = lock(&state);
        state.rejected = true;
        if let Some(session) = &state.session {
            session.fail(&EngineError::PolicyDenied);
        }
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}
