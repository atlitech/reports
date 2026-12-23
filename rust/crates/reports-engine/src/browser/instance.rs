use std::{
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use bytes::Bytes;
use futures_util::{FutureExt, future::Shared};
use serde::{Deserialize, de::DeserializeOwned};
use tokio::{
    sync::oneshot,
    task::JoinHandle,
    time::{Instant, timeout},
};
use tokio_util::sync::CancellationToken;

use super::process::BrowserProcess;
use crate::{
    EngineOptions, NetworkMode, NetworkOptions,
    devtools::{Connection, Session},
    error::EngineError,
    loading::Loading,
    network::{DenyProxy, NetworkController},
    options::Tuning,
    page::{IsolatedPage, PageSetup, create_world, dispose_context},
    telemetry::category::BROWSER_INSTANCE,
};

/// A page being opened.
struct Opening {
    page: JoinHandle<Result<IsolatedPage, EngineError>>,
    /// How that went, for those who do not want the page.
    outcome: Shared<oneshot::Receiver<Result<(), EngineError>>>,
}

/// One running browser and its connection, shared by many conversions.
pub(crate) struct BrowserInstance {
    generation: u32,
    started: Instant,
    process: BrowserProcess,
    connection: Connection,
    pages: PageFactory,
    prepared: Mutex<Prepared>,
}

#[derive(Default)]
struct Prepared {
    /// The next conversion's page, opened in advance.
    page: Option<Opening>,
    closing: bool,
}

impl BrowserInstance {
    /// Launches a browser and connects to it.
    pub(super) async fn launch(
        options: &EngineOptions,
        tuning: Tuning,
        generation: u32,
        cancel: &CancellationToken,
    ) -> Result<Self, EngineError> {
        let browser = &options.browser;
        let restrict_network = options.network.mode != NetworkMode::Unrestricted;
        let memory = options.memory_limits();
        let process = BrowserProcess::launch(browser, memory, restrict_network, cancel).await?;

        let limit = browser.startup_timeout.limit().unwrap_or(Duration::MAX);
        let connected = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(EngineError::Canceled),
            connected = timeout(limit, async {
                match process.pipe() {
                    Some(connection) => Ok(connection.clone()),
                    None => Connection::connect(process.endpoint(), browser.command_timeout).await,
                }
            }) => connected
                .unwrap_or(Err(EngineError::Canceled))
                .map_err(|error| EngineError::unavailable(format!(
                    "Could not connect to the browser's DevTools endpoint: {error}"
                ))),
        };
        let connection = match connected {
            Ok(connection) => connection,
            Err(error) => {
                process.dispose().await;
                return Err(error);
            }
        };

        tracing::info!(
            target: BROWSER_INSTANCE,
            event_id = 300,
            "Browser {generation} started (process {})",
            process.id()
        );
        Ok(Self {
            generation,
            started: Instant::now(),
            pages: PageFactory {
                // On the same file system as the browser's temporary files.
                directory: Arc::from(process.profile_directory()),
                connection: connection.clone(),
                network: options.network.clone(),
                pdf_read_chunk_size: tuning.pdf_read_chunk_size,
            },
            process,
            connection,
            prepared: Mutex::default(),
        })
    }

    /// Counts the browsers the engine has launched; the first is 1.
    pub(crate) const fn generation(&self) -> u32 {
        self.generation
    }

    pub(super) const fn started(&self) -> Instant {
        self.started
    }

    pub(crate) const fn process_id(&self) -> u32 {
        self.process.id()
    }

    /// Whether the browser is still running and reachable.
    pub(crate) fn is_alive(&self) -> bool {
        self.connection.is_open() && !self.process.has_exited()
    }

    /// Completes when the process exits or its connection drops. Does not keep the browser alive.
    pub(crate) fn terminated(&self) -> impl Future<Output = ()> + Send + use<> {
        let (exited, closed) = (self.process.exited(), self.connection.closed());
        async move {
            tokio::select! {
                _ = exited => {}
                () = closed.cancelled() => {}
            }
        }
    }

    /// Opens a page in a browser context of its own, or takes the one prepared in advance.
    ///
    /// Dropping the future is safe: pages open in tasks of their own, and a page nobody takes
    /// disposes of itself.
    pub(super) async fn create_page(&self) -> Result<IsolatedPage, EngineError> {
        let (page, was_prepared) = {
            let mut prepared = self.lock_prepared();
            let ready = prepared.page.take();
            let was_prepared = ready.is_some();
            (ready.unwrap_or_else(|| self.pages.open()), was_prepared)
        };
        match join(page).await {
            // Preparing the page failed (a command timed out under load, say), but the browser is
            // still there: open one now rather than failing the conversion.
            Err(_) if was_prepared && self.is_alive() => join(self.pages.open()).await,
            page => page,
        }
    }

    /// Opens the page for the next conversion, unless there is one. For when a conversion has ended: while
    /// one renders, the two would compete for the processor.
    pub(super) fn prepare(&self) {
        let mut prepared = self.lock_prepared();
        if prepared.page.is_none() && !prepared.closing && self.is_alive() {
            prepared.page = Some(self.pages.open());
        }
    }

    /// Finds out whether the browser opens the page for the next conversion.
    pub(super) async fn check(&self) -> Result<(), EngineError> {
        let outcome = {
            let mut prepared = self.lock_prepared();
            let page = prepared.page.get_or_insert_with(|| self.pages.open());
            page.outcome.clone()
        };
        let outcome = outcome
            .await
            .unwrap_or_else(|error| Err(EngineError::Unexpected(error.to_string())));
        if outcome.is_err() {
            // The next check needs another page. Should there be one already, it is no loss.
            self.lock_prepared().page = None;
        }
        outcome
    }

    /// Closes the connection, kills the process tree, and deletes the profile directory.
    pub(super) async fn dispose(&self) {
        let prepared = {
            let mut prepared = self.lock_prepared();
            prepared.closing = true;
            prepared.page.take()
        };
        self.connection.close();
        // With the connection closed, this only releases the page's own resources.
        drop(prepared);
        self.process.dispose().await;
    }

    fn lock_prepared(&self) -> MutexGuard<'_, Prepared> {
        self.prepared.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for BrowserInstance {
    fn drop(&mut self) {
        // The connection's tasks hold on to it until it closes.
        self.connection.close();
    }
}

#[cfg(test)]
impl BrowserInstance {
    pub(crate) fn profile_directory(&self) -> &std::path::Path {
        self.process.profile_directory()
    }

    /// A connection for a test to look at the browser with: another one, or the only one a pipe has.
    pub(crate) async fn probe(&self) -> Connection {
        match self.process.pipe() {
            Some(connection) => connection.clone(),
            None => Connection::connect(
                self.process.endpoint(),
                reports_core::TimeSpan::from_secs(30),
            )
            .await
            .unwrap(),
        }
    }

    pub(crate) fn pending_commands(&self) -> usize {
        self.connection.pending()
    }
}

async fn join(opening: Opening) -> Result<IsolatedPage, EngineError> {
    opening
        .page
        .await
        .unwrap_or_else(|error| Err(EngineError::Unexpected(error.to_string())))
}

/// Opens isolated pages.
#[derive(Clone)]
struct PageFactory {
    connection: Connection,
    network: NetworkOptions,
    pdf_read_chunk_size: i32,
    directory: Arc<Path>,
}

impl PageFactory {
    /// Opens a page in a task, because abandoning the commands halfway could leave a browser context
    /// the engine does not know about. The command timeout bounds them.
    fn open(&self) -> Opening {
        let factory = self.clone();
        let (report, outcome) = oneshot::channel();
        Opening {
            page: tokio::spawn(async move {
                let page = factory.create().await;
                let _ = report.send(page.as_ref().map(drop).map_err(Clone::clone));
                page
            }),
            outcome: outcome.shared(),
        }
    }

    async fn create(self) -> Result<IsolatedPage, EngineError> {
        let mut create_context = self.connection.message("Target.createBrowserContext");
        let proxy = if self.network.mode == NetworkMode::Unrestricted {
            None
        } else {
            let proxy = DenyProxy::start().await?;
            create_context = create_context
                .string("proxyServer", proxy.address())
                // Chromium otherwise bypasses proxies for loopback and link-local destinations.
                .string("proxyBypassList", "<-loopback>");
            Some(proxy)
        };
        let context: BrowserContext = result(&self.connection.send(create_context).await?)?;

        match self.create_in(&context.id, proxy).await {
            Ok(page) => Ok(page),
            Err(error) => {
                dispose_context(&self.connection, &context.id).await;
                Err(error)
            }
        }
    }

    async fn create_in(
        &self,
        context_id: &str,
        proxy: Option<DenyProxy>,
    ) -> Result<IsolatedPage, EngineError> {
        let create_target = self
            .connection
            .message("Target.createTarget")
            .string("url", "about:blank")
            .string("browserContextId", context_id);
        let target: Target = result(&self.connection.send(create_target).await?)?;

        let attach = self
            .connection
            .message("Target.attachToTarget")
            .string("targetId", &target.id)
            .bool("flatten", true);
        let attached: Attached = result(&self.connection.send(attach).await?)?;

        let session = self.connection.attach(&attached.session_id, target.id);
        let loading = Loading::follow(&session);
        let network = proxy
            .map(|proxy| NetworkController::start(&session, &self.network, proxy, loading.clone()));
        let setup = match self.set_up(&session, network.as_ref(), loading).await {
            Ok(setup) => setup,
            Err(error) => {
                if let Some(network) = network {
                    network.dispose().await;
                }
                session.detach();
                return Err(error);
            }
        };
        Ok(IsolatedPage::new(
            self.connection.clone(),
            session,
            Arc::from(context_id),
            self.pdf_read_chunk_size,
            setup,
            network,
        ))
    }

    /// Makes a new page ready for a document of any kind.
    async fn set_up(
        &self,
        session: &Session,
        network: Option<&NetworkController>,
        loading: Loading,
    ) -> Result<PageSetup, EngineError> {
        session.subscribe(|session, method, _| {
            // Nobody will answer a dialog, and the page waits until somebody does.
            if method == "Page.javascriptDialogOpening" {
                let dismiss = session.message("Page.handleJavaScriptDialog");
                session.post(dismiss.bool("accept", false));
            }
            Ok(())
        });
        session.send(session.message("Page.enable")).await?;
        if let Some(network) = network {
            network.enable(session).await?;
        }
        Ok(PageSetup {
            world: create_world(session, session.target_id()).await?,
            window: self.window(session).await,
            loading,
            directory: Arc::clone(&self.directory),
        })
    }

    /// The page's window, which is minimized only for documents without networking. Without it, they only
    /// take a little longer.
    async fn window(&self, session: &Session) -> Option<i32> {
        if self.network.mode != NetworkMode::Disabled {
            return None;
        }
        let window = session.message("Browser.getWindowForTarget");
        let window = session.send(window).await.ok()?;
        result::<Window>(&window).ok().map(|window| window.id)
    }
}

#[derive(Deserialize)]
struct BrowserContext {
    #[serde(rename = "browserContextId")]
    id: String,
}

#[derive(Deserialize)]
struct Target {
    #[serde(rename = "targetId")]
    id: String,
}

#[derive(Deserialize)]
struct Attached {
    #[serde(rename = "sessionId")]
    session_id: String,
}

#[derive(Deserialize)]
struct Window {
    #[serde(rename = "windowId")]
    id: i32,
}

fn result<T: DeserializeOwned>(json: &Bytes) -> Result<T, EngineError> {
    serde_json::from_slice(json).map_err(|error| EngineError::Unexpected(error.to_string()))
}
