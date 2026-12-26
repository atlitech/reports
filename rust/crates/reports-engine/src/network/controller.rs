use std::{borrow::Cow, sync::Arc};

use bytes::Bytes;
use serde::Deserialize;
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc},
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::{CancellationToken, DropGuard};
use url::Url;

use super::{broker::AssetBroker, policy::AssetPolicy, proxy::DenyProxy};
use crate::{
    NetworkOptions,
    devtools::{Reply, Session},
    error::EngineError,
    loading::{Asset, Loading},
};

/// How many requests of one document may be under way at once, unless its settings allow it more. It bounds
/// what waits for [`serve`] and for the connection's writer, whom a document could otherwise outpace until
/// the memory is full. Documents stay far below: inline content is not even paused by Chrome 159, and
/// `Network:MaxRequests` is 100 by default.
const MAX_UNDER_WAY: usize = 10_000;

/// Enforces the network policy on one page: supplies approved assets itself and fails the conversion
/// on every other request.
///
/// Requests are judged on the connection's reader, before the next message from the browser is
/// handled, so a document cannot finish loading ahead of its own violation. Only the I/O an approved
/// asset needs happens in a task.
pub(crate) struct NetworkController {
    proxy: DenyProxy,
    stop: DropGuard,
    task: JoinHandle<()>,
}

/// A request that was not denied. It keeps its place among those under way until it is finished.
struct Pending {
    work: Work,
    _place: OwnedSemaphorePermit,
}

/// What is left to do for a request.
enum Work {
    /// The request was told to continue; make sure the browser accepts that.
    Continued(Reply),
    Fetch {
        request_id: String,
        url: Url,
        method: String,
        /// If it shows in the PDF, which has to wait for it.
        _awaited: Option<Asset>,
    },
}

#[derive(Deserialize)]
struct RequestPaused<'a> {
    #[serde(rename = "requestId", borrow)]
    request_id: Cow<'a, str>,
    #[serde(borrow)]
    request: Request<'a>,
    #[serde(rename = "resourceType", borrow)]
    resource_type: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct Request<'a> {
    #[serde(borrow)]
    url: Cow<'a, str>,
    #[serde(borrow)]
    method: Cow<'a, str>,
}

impl NetworkController {
    pub(crate) fn start(
        session: &Session,
        options: &NetworkOptions,
        proxy: DenyProxy,
        loading: Loading,
    ) -> Self {
        let policy = Arc::new(AssetPolicy::new(options));
        let broker = Arc::new(AssetBroker::new(options.clone(), policy));
        let limit = usize::try_from(options.max_requests)
            .map_or(MAX_UNDER_WAY, |own| own.max(MAX_UNDER_WAY));
        let places = Arc::new(Semaphore::new(limit));
        let (sender, work) = mpsc::channel(limit);
        let judge = Arc::clone(&broker);
        session.subscribe(move |session, method, parameters| {
            match method {
                // Some Chromium versions reject these before they contact the proxy. The attempt
                // still breaks the policy.
                "Page.windowOpen" | "Network.webSocketCreated" | "Network.webTransportCreated" => {
                    session.fail(&EngineError::PolicyDenied);
                }
                "Fetch.requestPaused" => {
                    let Ok(place) = Arc::clone(&places).try_acquire_owned() else {
                        session.fail(&EngineError::TooManyRequests(limit));
                        return Ok(());
                    };
                    match judge_request(session, &judge, &loading, parameters)? {
                        // Whoever has a place finds room. This fails once the page is being disposed,
                        // and the request with it.
                        Some(work) => drop(sender.try_send(Pending {
                            work,
                            _place: place,
                        })),
                        None => session.fail(&EngineError::PolicyDenied),
                    }
                }
                _ => {}
            }
            Ok(())
        });
        proxy.guard(session);

        let stop = CancellationToken::new();
        let task = tokio::spawn(serve(session.clone(), broker, work, stop.clone()));
        Self {
            proxy,
            stop: stop.drop_guard(),
            task,
        }
    }

    /// Turns interception on, on a page whose `Page` domain is enabled. No content may load if this fails.
    pub(crate) async fn enable(&self, session: &Session) -> Result<(), EngineError> {
        // One at a time: enabled before the page has answered, Fetch misses beacons. Without patterns it
        // pauses every request.
        for method in ["Network.enable", "Fetch.enable"] {
            session.send(session.message(method)).await?;
        }
        Ok(())
    }

    /// Cancels the fetches under way and stops the proxy.
    pub(crate) async fn dispose(self) {
        drop(self.stop);
        let _ = self.task.await;
        self.proxy.dispose().await;
    }
}

/// `None` denies the request.
fn judge_request(
    session: &Session,
    broker: &AssetBroker,
    loading: &Loading,
    parameters: &Bytes,
) -> Result<Option<Work>, EngineError> {
    let paused: RequestPaused<'_> = serde_json::from_slice(parameters)
        .map_err(|error| EngineError::Unexpected(error.to_string()))?;
    let url = paused.request.url.as_ref();
    // Before parsing, which would copy a data URI of any size.
    let is_local = ["data:", "blob:"].iter().any(|scheme| {
        url.get(..scheme.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
    });
    if is_local || url == "about:blank" {
        let resume = session
            .message("Fetch.continueRequest")
            .string("requestId", &paused.request_id);
        return Ok(session.start(resume).ok().map(Work::Continued));
    }

    // Never load an external document: that would allow frame navigation and turn the service into a
    // URL-to-PDF API.
    let method = paused.request.method;
    let kind = paused.resource_type.as_deref().unwrap_or_default();
    Ok(Url::parse(url)
        .ok()
        .filter(|url| kind != "Document" && broker.may_fetch(url, &method))
        .map(|url| Work::Fetch {
            request_id: paused.request_id.into_owned(),
            url,
            method: method.into_owned(),
            _awaited: matches!(kind, "Image" | "Stylesheet" | "Font" | "Script")
                .then(|| loading.asset()),
        }))
}

async fn serve(
    session: Session,
    broker: Arc<AssetBroker>,
    mut work: mpsc::Receiver<Pending>,
    stop: CancellationToken,
) {
    // Dropping the set, when the page is disposed, cancels what is under way.
    let mut running = JoinSet::new();
    let serve = async {
        loop {
            tokio::select! {
                next = work.recv() => match next {
                    Some(work) => {
                        running.spawn(finish(session.clone(), Arc::clone(&broker), work));
                    }
                    None => return,
                },
                Some(_) = running.join_next() => {}
            }
        }
    };
    tokio::select! {
        biased;
        () = stop.cancelled() => {}
        () = serve => {}
    }
}

/// Whether nothing is left to do for a request, given the browser's answer. It no longer knows one that the
/// page has given up meanwhile, by removing an image for example. That one got nothing.
fn is_over(answer: &Result<Bytes, EngineError>) -> bool {
    match answer {
        Err(EngineError::Protocol { message, .. }) => message.contains("Invalid InterceptionId"),
        answer => answer.is_ok(),
    }
}

/// Finishes a request; whatever goes wrong denies it. The URL is never logged: it may hold a secret.
async fn finish(session: Session, broker: Arc<AssetBroker>, pending: Pending) {
    let finished = match pending.work {
        Work::Continued(reply) => is_over(&reply.wait().await),
        Work::Fetch {
            request_id,
            url,
            method,
            _awaited,
        } => match broker.fetch(url, &method).await {
            Err(_) => false,
            Ok(asset) => {
                // Only headers the engine controls cross over: no cookies, no authentication
                // challenges, nothing arbitrary from upstream.
                let headers = format!(
                    "Content-Type: {}\0Cache-Control: no-store\0Access-Control-Allow-Origin: *",
                    asset.content_type
                );
                let fulfill = session
                    .message("Fetch.fulfillRequest")
                    .string("requestId", &request_id)
                    .int("responseCode", 200)
                    .base64("body", &asset.body)
                    .base64("binaryResponseHeaders", headers.as_bytes());
                is_over(&session.send(fulfill).await)
            }
        },
    };
    if !finished {
        // Does nothing if the session has ended for another reason.
        session.fail(&EngineError::PolicyDenied);
    }
}
