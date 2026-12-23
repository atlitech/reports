use std::{sync::Arc, time::Duration};

use reports_core::{PdfOptions, PdfSink, TimeSpan};
use serde::Deserialize;
use tokio::{runtime::Handle, sync::Notify, time::timeout};
use tracing::{Instrument, Span};

use crate::{
    devtools::{Connection, Session, json::members},
    error::EngineError,
    network::NetworkController,
    pdf, signal,
    telemetry::{self, category::BROWSER_INSTANCE, engine_span},
};

/// JSON-RPC's code for invalid parameters.
const INVALID_PARAMETERS: i64 = -32602;

/// Resolves once the document has loaded and its fonts are ready.
const LOADED_SCRIPT: &str = "\
new Promise(function (resolve) {
  if (document.readyState === 'complete') { resolve(); return; }
  window.addEventListener('load', function () { resolve(); }, { once: true });
}).then(function () {
  return document.fonts ? document.fonts.ready : null;
}).then(function () { return true; })";

const MAX_LOAD_WAIT_ATTEMPTS: u32 = 3;

/// How long the news that a page crashed may arrive after the error it caused. They come together.
const CRASH_DELAY: Duration = Duration::from_millis(100);

/// A page in a browser context of its own, created for one conversion and discarded with everything
/// it stored. Dropping it discards the context in the background.
pub(crate) struct IsolatedPage {
    session: Session,
    pdf_read_chunk_size: i32,
    signal: Arc<Notify>,
    /// The page's window, if it may be minimized.
    window: Option<i32>,
    /// `None` once disposal has started.
    resources: Option<PageResources>,
    runtime: Handle,
}

/// What has to be given back when the page is done.
struct PageResources {
    connection: Connection,
    session: Session,
    context_id: Arc<str>,
    network: Option<NetworkController>,
}

impl IsolatedPage {
    pub(crate) fn new(
        connection: Connection,
        session: Session,
        context_id: Arc<str>,
        pdf_read_chunk_size: i32,
        window: Option<i32>,
        network: Option<NetworkController>,
    ) -> Self {
        Self {
            session: session.clone(),
            pdf_read_chunk_size,
            signal: Arc::default(),
            window,
            resources: Some(PageResources {
                connection,
                session,
                context_id,
                network,
            }),
            runtime: Handle::current(),
        }
    }

    /// Exposes `window.<signal_name>()` to every document the page loads from now on, and to the
    /// blank one it already has, whose window `Page.setDocumentContent` keeps.
    pub(crate) async fn enable_signal(&self, signal_name: &str) -> Result<(), EngineError> {
        let signal = Arc::clone(&self.signal);
        self.session.subscribe(move |_, method, parameters| {
            let is_signal = |(name, value): (&[u8], std::ops::Range<usize>)| {
                name == b"name"
                    && serde_json::from_slice::<&str>(&parameters[value])
                        .is_ok_and(|name| name == signal::BINDING_NAME)
            };
            if method == "Runtime.bindingCalled" && members(parameters).flatten().any(is_signal) {
                signal.notify_one();
            }
            Ok(())
        });

        let session = &self.session;
        // The Page (enabled for every page) and Runtime domains must be enabled for the script and the
        // binding to reach documents the page navigates to. The commands run in order, so send them
        // together.
        let replies = [
            session.message("Runtime.enable"),
            session
                .message("Runtime.addBinding")
                .string("name", signal::BINDING_NAME),
            session
                .message("Page.addScriptToEvaluateOnNewDocument")
                .string("source", &signal::script(signal_name))
                .bool("runImmediately", true),
        ]
        .map(|message| session.start(message));
        for reply in replies {
            reply?.wait().await?;
        }
        Ok(())
    }

    /// The page's window, if a document that is static may have it minimized.
    pub(crate) const fn window(&self) -> Option<i32> {
        self.window
    }

    /// Spares Chrome the work nobody sees, for a document that cannot run a script. Call it right before
    /// [`Self::set_content`]; the commands run in order.
    ///
    /// - A minimized window draws no frames. Printing does not need them.
    /// - The `Network` domain repeats every `data:` URL of the document twice. It is needed for scripts
    ///   alone: only it reports a WebSocket that Chrome refuses before the proxy sees it. Requests are
    ///   still intercepted, and the proxy and the browser's switches still close every other way out.
    ///   It is turned off here, not on for the others, so that a waiting page is never without it.
    /// - In exchange, V8 tells when it compiles anything, which nothing can run without. That document was
    ///   misjudged, and its conversion fails instead of going on with less protection than it needs.
    pub(crate) async fn hold_still(&self, window: i32) -> Result<(), EngineError> {
        let session = &self.session;
        session.subscribe(|session, method, parameters| {
            // The engine's own script, which waits for the page to load, has no URL.
            let is_foreign = |(name, value): (&[u8], std::ops::Range<usize>)| {
                name == b"url" && &parameters[value] != b"\"\""
            };
            if matches!(
                method,
                "Debugger.scriptParsed" | "Debugger.scriptFailedToParse"
            ) && members(parameters).flatten().any(is_foreign)
            {
                session.fail(&EngineError::Unexpected(
                    "The document ran a script, but was taken for one without any.".to_owned(),
                ));
            }
            Ok(())
        });
        session.send(session.message("Debugger.enable")).await?;
        session.post(session.message("Network.disable"));
        session.post(
            session
                .message("Browser.setWindowBounds")
                .int("windowId", window)
                .object("bounds", r#"{"windowState":"minimized"}"#),
        );
        Ok(())
    }

    /// Replaces the page's document. Takes the HTML so that its memory is free while it renders.
    pub(crate) async fn set_content(&self, html: String) -> Result<(), EngineError> {
        let message = self
            .session
            .message("Page.setDocumentContent")
            .string("frameId", self.session.target_id())
            .string("html", &html);
        drop(html);
        self.session.send(message).await.map(drop)
    }

    /// Waits for the signal. `false` means that `limit` elapsed first.
    pub(crate) async fn wait_for_signal(&self, limit: TimeSpan) -> Result<bool, EngineError> {
        let signaled = async {
            tokio::select! {
                biased;
                () = self.signal.notified() => Ok(()),
                // The page crashed or the browser went away.
                reason = self.session.terminated() => Err(reason),
            }
        };
        match limit.limit() {
            None => signaled.await.map(|()| true),
            Some(limit) => match timeout(limit, signaled).await {
                Ok(signaled) => signaled.map(|()| true),
                Err(_) => Ok(false),
            },
        }
    }

    /// Waits until the document has loaded and its fonts are ready.
    pub(crate) async fn wait_for_load(&self) -> Result<(), EngineError> {
        #[derive(Deserialize)]
        struct Evaluated {
            #[serde(rename = "exceptionDetails")]
            exception: Option<ExceptionDetails>,
        }
        #[derive(Deserialize)]
        struct ExceptionDetails {
            text: Option<String>,
            exception: Option<RemoteObject>,
        }
        #[derive(Deserialize)]
        struct RemoteObject {
            description: Option<String>,
        }

        let mut attempt = 1;
        let reply = loop {
            let evaluate = self
                .session
                .message("Runtime.evaluate")
                .string("expression", LOADED_SCRIPT)
                .bool("awaitPromise", true)
                .bool("returnByValue", true);
            match self.session.send(evaluate).await {
                // The document navigated, which destroyed the script's context. Wait for the new
                // document instead.
                Err(EngineError::Protocol { .. }) if attempt < MAX_LOAD_WAIT_ATTEMPTS => {
                    attempt += 1;
                }
                reply => break reply?,
            }
        };

        let evaluated: Evaluated = serde_json::from_slice(&reply)
            .map_err(|error| EngineError::Unexpected(error.to_string()))?;
        if let Some(details) = evaluated.exception {
            // The page broke the globals the script relies on. Print what is there.
            let error = details
                .exception
                .and_then(|exception| exception.description)
                .or(details.text)
                .unwrap_or_else(|| "unknown error".to_owned());
            tracing::debug!(
                target: BROWSER_INSTANCE,
                event_id = 401,
                "Waiting for the page to load failed in the page ({error}); printing it as it is"
            );
        }
        Ok(())
    }

    /// Prints the page and streams the PDF into `sink`. Nothing is sent unless printing succeeded.
    pub(crate) async fn print(
        &self,
        options: &PdfOptions,
        sink: &PdfSink,
        printed_all: impl FnOnce(),
    ) -> Result<u64, EngineError> {
        #[derive(Deserialize)]
        struct Printed {
            stream: Option<String>,
        }
        let message = pdf::print_message(self.session.message("Page.printToPDF"), options);
        let printed = match self.session.send(message).await {
            Err(EngineError::Protocol { code, message }) if code == INVALID_PARAMETERS => {
                return Err(EngineError::InvalidOptions(message));
            }
            Err(error @ EngineError::Protocol { .. }) => {
                // "Printing failed" is all it says when the page crashed.
                let crashed = timeout(CRASH_DELAY, self.session.terminated()).await;
                return Err(crashed.unwrap_or(error));
            }
            printed => printed?,
        };
        let printed: Printed = serde_json::from_slice(&printed)
            .map_err(|error| EngineError::Unexpected(error.to_string()))?;
        let handle = printed.stream.ok_or_else(|| EngineError::Protocol {
            code: 0,
            message: "Page.printToPDF returned no PDF stream.".to_owned(),
        })?;

        // The browser has printed; what remains is moving the PDF out of it.
        printed_all();
        let span = engine_span!(
            parent: Span::current().id(),
            "atli.reports.pdf.stream",
            atli.reports.pdf.size = tracing::field::Empty,
        );
        let streamed = pdf::stream_to(&self.session, handle, sink, self.pdf_read_chunk_size)
            .instrument(span.clone())
            .await;
        match &streamed {
            Ok(size) => {
                span.record("atli.reports.pdf.size", telemetry::integer(*size));
            }
            Err(error) => telemetry::failed(&span, &error.to_string()),
        }
        streamed
    }

    /// Discards the page and waits until the browser has done so.
    pub(crate) async fn close(mut self) {
        if let Some(resources) = self.resources.take() {
            resources.dispose().await;
        }
    }
}

impl Drop for IsolatedPage {
    fn drop(&mut self) {
        if let Some(resources) = self.resources.take() {
            self.runtime.spawn(resources.dispose());
        }
    }
}

impl PageResources {
    async fn dispose(self) {
        if let Some(network) = self.network {
            network.dispose().await;
        }
        self.session.detach();
        dispose_context(&self.connection, &self.context_id).await;
    }
}

/// Disposes of a browser context and everything in it. Best effort: failures are logged.
pub(crate) async fn dispose_context(connection: &Connection, context_id: &str) {
    if !connection.is_open() {
        return;
    }
    let dispose = connection
        .message("Target.disposeBrowserContext")
        .string("browserContextId", context_id);
    if let Err(error) = connection.send(dispose).await {
        tracing::debug!(
            target: BROWSER_INSTANCE,
            event_id = 400,
            exception = %error,
            "Disposing browser context {context_id} failed"
        );
    }
}
