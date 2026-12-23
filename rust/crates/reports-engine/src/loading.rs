//! What a page still loads, as Chromium reports it.

use std::{
    collections::BTreeSet,
    ops::Range,
    sync::Arc,
    time::{Duration, Instant},
};

use bytes::Bytes;
use tokio::sync::watch;

use crate::{
    devtools::{
        Session,
        json::{members, string_contents},
    },
    error::EngineError,
};

/// Printing loads what only the print needs, but waits just two seconds for it. An asset that took nearly
/// as long may have come too late.
const PRINT_PATIENCE: Duration = Duration::from_millis(1500);

/// Follows a page from the moment its document is opened.
///
/// `document.readyState` does not help: it is `complete` as soon as `Page.setDocumentContent` returns. The
/// load event is what comes after all images, style sheets, scripts, and frames, whether they arrived
/// or failed. A frame that starts later, and a navigation, are reported by themselves.
#[derive(Clone)]
pub(crate) struct Loading(Arc<watch::Sender<State>>);

#[derive(Default)]
struct State {
    /// The document has replaced the blank one, whose events may still have been under way.
    opened: bool,
    /// The page's load event has fired, or its navigation has ended without one, as a download does.
    loaded: bool,
    /// The frames that load, by ID.
    busy: BTreeSet<String>,
    /// The frames in the page, without the page itself.
    children: BTreeSet<String>,
    /// Approved assets under way that show in the PDF.
    assets: usize,
    /// Whether one of them took so long that a print did not wait for it.
    slow: bool,
}

impl State {
    fn is_finished(&self) -> bool {
        self.loaded && self.busy.is_empty() && self.assets == 0
    }
}

impl Loading {
    /// Follows the page of `session`, whose `Page` domain is not enabled yet.
    pub(crate) fn follow(session: &Session) -> Self {
        let loading = Self(Arc::new(watch::Sender::new(State::default())));
        let state = Arc::clone(&loading.0);
        session.subscribe(move |session, method, parameters| {
            if let Some(event) = method.strip_prefix("Page.") {
                on_event(&state, event, parameters, session.target_id());
            }
            Ok(())
        });
        loading
    }

    /// Waits until nothing loads any more.
    pub(crate) async fn finished(&self, session: &Session) -> Result<(), EngineError> {
        let mut state = self.0.subscribe();
        tokio::select! {
            biased;
            reason = session.terminated() => Err(reason),
            // Fails only without a sender, and this is one.
            _ = state.wait_for(State::is_finished) => Ok(()),
        }
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.0.borrow().is_finished()
    }

    /// The frames in the page, by ID.
    pub(crate) fn children(&self) -> Vec<String> {
        self.0.borrow().children.iter().cloned().collect()
    }

    /// Counts an asset as under way until the result is dropped.
    pub(crate) fn asset(&self) -> Asset {
        self.0.send_modify(|state| state.assets += 1);
        Asset {
            loading: self.clone(),
            started: Instant::now(),
        }
    }

    /// Whether a print since the last call may lack an asset that came too late for it.
    pub(crate) fn take_missed_asset(&self) -> bool {
        let mut missed = false;
        self.0.send_modify(|state| {
            missed = std::mem::take(&mut state.slow) || state.assets > 0;
        });
        missed
    }
}

/// An asset under way.
pub(crate) struct Asset {
    loading: Loading,
    started: Instant,
}

impl Drop for Asset {
    fn drop(&mut self) {
        let slow = self.started.elapsed() >= PRINT_PATIENCE;
        self.loading.0.send_modify(|state| {
            state.assets -= 1;
            state.slow |= slow;
        });
    }
}

fn on_event(state: &watch::Sender<State>, event: &str, parameters: &Bytes, page: &str) {
    let change = |change: &dyn Fn(&mut State, String)| {
        let is_frame = |(name, _): &(&[u8], Range<usize>)| *name == b"frameId";
        let id = members(parameters)
            .flatten()
            .find(is_frame)
            .and_then(|(_, value)| string_contents(&parameters[value]))
            .and_then(|id| std::str::from_utf8(id).ok());
        if let Some(id) = id {
            state.send_modify(|state| change(state, id.to_owned()));
        }
    };
    match event {
        "documentOpened" => state.send_modify(|state| state.opened = true),
        "loadEventFired" => state.send_modify(|state| state.loaded |= state.opened),
        "frameStartedLoading" => change(&|state, id| {
            state.busy.insert(id);
        }),
        "frameStoppedLoading" => change(&|state, id| {
            state.busy.remove(&id);
            state.loaded |= state.opened && id == page;
        }),
        "frameAttached" => change(&|state, id| {
            state.children.insert(id);
        }),
        "frameDetached" => change(&|state, id| {
            state.busy.remove(&id);
            state.children.remove(&id);
        }),
        _ => {}
    }
}
