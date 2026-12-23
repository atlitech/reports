//! What a page still loads, as Chromium reports it.

use std::{
    collections::{BTreeMap, BTreeSet},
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

/// How long a page without networking must be silent before it is asked whether anything still loads.
const SILENCE: Duration = Duration::from_secs(2);

/// How often a frame may go on to another document. One that does so whenever it has loaded never ends.
const MAX_NAVIGATIONS: u32 = 10;

/// Printing loads what only the print needs, but waits just two seconds for it. An asset that took nearly
/// as long may have come too late.
const PRINT_PATIENCE: Duration = Duration::from_millis(1500);

/// Follows a page from the moment its document is opened.
///
/// `document.readyState` does not help: it is `complete` as soon as `Page.setDocumentContent` returns. The
/// load event is what comes after all images, style sheets, scripts, and frames, whether they arrived
/// or failed. A frame that starts later, and a navigation, are reported by themselves.
///
/// Sometimes that event never comes: a script stops the page, or writes into a frame without closing it.
/// Without networking, nothing can arrive late, and the page is as finished as it will ever be once it is
/// [silent](Self::silent).
#[derive(Clone)]
pub(crate) struct Loading(Arc<watch::Sender<State>>);

#[derive(Default)]
struct State {
    /// When the page last reported something, frames that navigate again and again excepted. `None` until the
    /// document has replaced the blank one, whose events may still have been under way.
    moved: Option<Instant>,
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
    /// The requests under way, by ID, `data:` and `blob:` URLs included. Not known for static documents.
    requests: BTreeSet<String>,
    /// How often each frame has started to load a document.
    navigations: BTreeMap<String, u32>,
    /// Nobody waits for the load event any more.
    is_given_up: bool,
}

impl State {
    fn is_finished(&self) -> bool {
        self.is_given_up || (self.loaded && self.busy.is_empty() && self.assets == 0)
    }

    fn repeats(&self, frame: &str) -> bool {
        self.navigations
            .get(frame)
            .is_some_and(|count| *count > MAX_NAVIGATIONS)
    }

    fn has_moved(&mut self) {
        self.moved = self.moved.map(|_| Instant::now());
    }

    fn silent_since(&self) -> Option<Instant> {
        self.moved.filter(|_| self.requests.is_empty())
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
            } else if let Some(event) = method.strip_prefix("Network.") {
                on_request(&state, event, parameters);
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

    /// Waits until the page has reported nothing for a while and no request is under way. It may just be busy:
    /// it is silent if nothing has changed once it has answered something. Returns what
    /// [`Self::give_up`] takes then.
    pub(crate) async fn silent(&self) -> Instant {
        let mut state = self.0.subscribe();
        loop {
            let since = match state.wait_for(|state| state.silent_since().is_some()).await {
                Ok(state) => state.silent_since(),
                // There is always a sender: this one.
                Err(_) => None,
            };
            let Some(since) = since else { continue };
            tokio::time::sleep_until((since + SILENCE).into()).await;
            if self.0.borrow().silent_since() == Some(since) {
                return since;
            }
        }
    }

    /// Counts the page as finished, if nothing has happened in it since.
    pub(crate) fn give_up(&self, silent_since: Instant) {
        self.0.send_modify(|state| {
            state.is_given_up |= state.silent_since() == Some(silent_since);
        });
    }

    pub(crate) fn is_given_up(&self) -> bool {
        self.0.borrow().is_given_up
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

/// The contents of a string among an event's parameters.
fn text<'a>(parameters: &'a Bytes, name: &[u8]) -> Option<&'a str> {
    members(parameters)
        .flatten()
        .find(|(known, _): &(&[u8], Range<usize>)| *known == name)
        .and_then(|(_, value)| string_contents(&parameters[value]))
        .and_then(|text| std::str::from_utf8(text).ok())
}

fn on_request(state: &watch::Sender<State>, event: &str, parameters: &Bytes) {
    let starts = match event {
        "requestWillBeSent" => true,
        "loadingFinished" | "loadingFailed" => false,
        _ => return,
    };
    let Some(id) = text(parameters, b"requestId") else {
        return;
    };
    // Before the URL, which can be long, only when it matters.
    let frame = || text(parameters, b"frameId").unwrap_or_default();
    state.send_modify(|state| {
        let has_moved = if starts {
            (state.navigations.is_empty() || !state.repeats(frame()))
                && state.requests.insert(id.to_owned())
        } else {
            state.requests.remove(id)
        };
        if has_moved {
            state.has_moved();
        }
    });
}

fn on_event(state: &watch::Sender<State>, event: &str, parameters: &Bytes, page: &str) {
    let change = |change: &dyn Fn(&mut State, String)| {
        if let Some(id) = text(parameters, b"frameId") {
            state.send_modify(|state| {
                if !state.repeats(id) {
                    state.has_moved();
                }
                change(state, id.to_owned());
            });
        }
    };
    match event {
        "documentOpened" => state.send_modify(|state| state.moved = Some(Instant::now())),
        "loadEventFired" => state.send_modify(|state| state.loaded |= state.moved.is_some()),
        "frameStartedNavigating" => change(&|state, id| {
            *state.navigations.entry(id).or_default() += 1;
        }),
        "frameStartedLoading" => change(&|state, id| {
            state.busy.insert(id);
        }),
        "frameStoppedLoading" => change(&|state, id| {
            state.busy.remove(&id);
            state.loaded |= state.moved.is_some() && id == page;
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
