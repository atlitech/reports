use std::{
    hash::{BuildHasher, RandomState},
    path::Path,
    sync::{Arc, LazyLock},
    time::Duration,
};

use reports_core::{PdfOptions, PdfSink, TimeSpan};
use serde::Deserialize;
use tokio::{runtime::Handle, sync::Notify, time::timeout};
use tracing::{Instrument, Span};

use crate::{
    devtools::{
        Connection, Message, Session,
        json::{members, string_contents},
    },
    document::Life,
    error::EngineError,
    loading::Loading,
    network::NetworkController,
    pdf::{self, PdfStream},
    signal,
    telemetry::{self, category::BROWSER_INSTANCE, engine_span},
};

/// JSON-RPC's code for invalid parameters.
const INVALID_PARAMETERS: i64 = -32602;

/// Takes the document in one frame to the end of what moves in it, and says whether anything did. Its
/// arguments: how many drawn frames to wait for first, and whether to wait for images and fonts as well.
///
/// - The load event says nothing of images that a script added after it.
/// - What ends is ended: animations and transitions of CSS and scripts, also of pseudo-elements and in open
///   shadow trees, and those in SVG. What repeats for ever, is paused, or follows the scroll position stays
///   as it is.
const SETTLE_SCRIPT: &str = include_str!("settle.js");

/// The same for a document in which nothing moves.
const FONTS_SCRIPT: &str = "document.fonts.ready.then(() => false)";

/// A function that names fonts for text in the scripts that Liberation does not have, after those that the document
/// names, where Chrome would choose badly by itself. When the document's fonts lack a character, Chrome
///
/// - does not ask for a weight: it takes a regular font and thickens it. A font with a name gets its own bold.
/// - remembers the answer for a character, whatever the language of the next text with it. So in a document in two of
///   Chinese, Japanese, and Korean, the first would decide for both.
///
/// Everything else stays as it is. The image has these fonts (the stage `fonts` of the Dockerfile). Where one is
/// missing, nothing changes.
const NAME_FONTS_SCRIPT: &str = include_str!("fonts.js");

/// The name of the engine's own JavaScript world in every frame. It shares the document with the page, but
/// no global: whatever a page does to `Promise` or `getAnimations`, the engine's are intact.
pub(crate) const WORLD: &str = "atli-reports";

/// What V8 calls the engine's own scripts, so that they can be told from all others, including those without
/// any name, such as `javascript:` URLs. Nobody can guess it: it is another one in each process.
static SCRIPT_NAME: LazyLock<String> =
    LazyLock::new(|| format!("reports-engine-{:016x}", RandomState::new().hash_one(0)));

/// The frames drawn before looking for animations. Scripts often start them in the next frame, or the one
/// after it so that the browser notices the change, and events such as `animationend` come with a frame.
const DRAWN_FRAMES: u32 = 2;

/// How often the end of one animation may start another. A chain without an end is one that repeats.
const MAX_ROUNDS: u32 = 10;

/// How often the document may be replaced by another while the engine looks at it.
const MAX_NAVIGATIONS: u32 = 2;

/// How often a page is printed again because an asset came too late.
const MAX_REPRINTS: u32 = 2;

/// How long the news that a page crashed may arrive after the error it caused. They come together.
const CRASH_DELAY: Duration = Duration::from_millis(100);

/// A page in a browser context of its own, created for one conversion and discarded with everything
/// it stored. Dropping it discards the context in the background.
pub(crate) struct IsolatedPage {
    session: Session,
    pdf_read_chunk_size: i32,
    signal: Arc<Notify>,
    setup: PageSetup,
    /// `None` once disposal has started.
    resources: Option<PageResources>,
    runtime: Handle,
}

/// What was found out about a page while it was made ready.
pub(crate) struct PageSetup {
    /// The page's window, if it may be minimized.
    pub(crate) window: Option<i32>,
    /// The engine's world in the page's first document, which `Page.setDocumentContent` keeps.
    pub(crate) world: i32,
    pub(crate) loading: Loading,
    /// Whether nothing can arrive from outside.
    pub(crate) is_offline: bool,
    /// Where the browser keeps a PDF until it has been read.
    pub(crate) directory: Arc<Path>,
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
        setup: PageSetup,
        network: Option<NetworkController>,
    ) -> Self {
        Self {
            session: session.clone(),
            pdf_read_chunk_size,
            signal: Arc::default(),
            setup,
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

    /// Whether nothing can be done with the page any more, because it crashed for example.
    pub(crate) fn has_ended(&self) -> bool {
        self.session.reason().is_some()
    }

    /// The page's window, if a document that is static may have it minimized.
    pub(crate) const fn window(&self) -> Option<i32> {
        self.setup.window
    }

    /// Spares Chrome the work nobody sees, for a document that cannot run a script. Call it right before
    /// [`Self::set_content`]; the commands run in order.
    ///
    /// - A minimized window draws no frames. Printing does not need them.
    /// - The `Network` domain repeats every `data:` URL of the document twice. It is needed for scripts
    ///   alone: only it reports a WebSocket that Chrome refuses before the proxy sees it. Requests are
    ///   still intercepted, and the proxy and the browser's switches still close every other way out.
    ///   It is turned off here, not on for the others, so that a waiting page is never without it.
    /// - In exchange, V8 tells when it compiles anything but the engine's own scripts, which nothing can run
    ///   without. That document was misjudged, and its conversion fails instead of going on with less
    ///   protection than it needs.
    pub(crate) async fn hold_still(&self, window: i32) -> Result<(), EngineError> {
        let session = &self.session;
        session.subscribe(|session, method, parameters| {
            let is_own = |(name, value): (&[u8], std::ops::Range<usize>)| {
                name == b"url"
                    && string_contents(&parameters[value]) == Some(SCRIPT_NAME.as_bytes())
            };
            if matches!(
                method,
                "Debugger.scriptParsed" | "Debugger.scriptFailedToParse"
            ) && !members(parameters).flatten().any(is_own)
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

    /// Waits until the page is finished: nothing in it loads any more, and nothing in it moves that comes to
    /// an end by itself. After a signal it is the document that decides what has loaded, so `loads` is false.
    /// Only for scripts something has to be drawn. `other_scripts` is what [`crate::document::has_other_scripts`] says, and
    /// counts only for a document without life: in others, text can come from anywhere.
    ///
    /// Fails if that takes longer than one command may.
    pub(crate) async fn settle(
        &self,
        loads: bool,
        life: Life,
        other_scripts: bool,
    ) -> Result<(), EngineError> {
        let settled = self.settle_in_rounds(loads, life, other_scripts);
        self.in_time(settled).await
    }

    async fn settle_in_rounds(
        &self,
        loads: bool,
        life: Life,
        other_scripts: bool,
    ) -> Result<(), EngineError> {
        let mut world = Some(self.setup.world);
        let drawn = if life == Life::Scripts {
            DRAWN_FRAMES
        } else {
            0
        };
        let mut frames = if loads { drawn } else { 0 };
        let (mut rounds, mut navigations) = (0, 0);
        loop {
            if loads {
                self.loaded(life).await?;
            }
            // What still loads after it was given up never arrives.
            let loads = loads && !self.setup.loading.is_given_up();
            let script = match life {
                Life::None if other_scripts => {
                    format!("document.fonts.ready.then({NAME_FONTS_SCRIPT}).then(() => false)")
                }
                Life::None => FONTS_SCRIPT.to_owned(),
                _ => format!("{SETTLE_SCRIPT}({frames}, {loads}, {NAME_FONTS_SCRIPT})"),
            };
            let ended = match self
                .settle_frame(self.session.target_id(), world, &script)
                .await
            {
                // The page went on to another document, whose world is a new one.
                Err(EngineError::Protocol { .. }) if navigations < MAX_NAVIGATIONS => {
                    navigations += 1;
                    world = None;
                    continue;
                }
                ended => ended? | self.settle_children(loads).await?,
            };
            if ended && rounds < MAX_ROUNDS {
                rounds += 1;
            } else if !loads || self.setup.loading.is_finished() {
                return Ok(());
            }
            frames = drawn;
        }
    }

    /// Waits until the page has loaded, or until it is clear that it never will: see [`Loading`].
    async fn loaded(&self, life: Life) -> Result<(), EngineError> {
        let loading = &self.setup.loading;
        // Only scripts can keep the load event from coming, and only with them the requests are known.
        let may_give_up = self.setup.is_offline && life == Life::Scripts;
        loop {
            let silent = async {
                if may_give_up {
                    loading.silent().await
                } else {
                    std::future::pending().await
                }
            };
            let since = tokio::select! {
                biased;
                finished = loading.finished(&self.session) => return finished,
                since = silent => since,
            };
            let question = evaluate(&self.session, "0", self.setup.world);
            match self.session.send(question).await {
                // The page may be another one by now. That is an answer, too.
                Ok(_) | Err(EngineError::Protocol { .. }) => loading.give_up(since),
                Err(error) => return Err(error),
            }
        }
    }

    /// Settles the frames in the page, those of other processes excepted.
    async fn settle_children(&self, loads: bool) -> Result<bool, EngineError> {
        let mut ended = false;
        for frame in self.setup.loading.children() {
            // They are drawn with the page.
            let script = format!("{SETTLE_SCRIPT}(0, {loads}, {NAME_FONTS_SCRIPT})");
            match self.settle_frame(&frame, None, &script).await {
                // It is gone, or loads another document.
                Err(EngineError::Protocol { .. }) => {}
                settled => ended |= settled?,
            }
        }
        Ok(ended)
    }

    /// Runs `script` in the engine's own world of a frame, which is made if it is not known.
    async fn settle_frame(
        &self,
        frame: &str,
        world: Option<i32>,
        script: &str,
    ) -> Result<bool, EngineError> {
        #[derive(Deserialize)]
        struct Evaluated {
            #[serde(default)]
            result: RemoteObject,
            #[serde(rename = "exceptionDetails")]
            exception: Option<ExceptionDetails>,
        }
        #[derive(Deserialize)]
        struct ExceptionDetails {
            text: Option<String>,
            exception: Option<RemoteObject>,
        }
        #[derive(Deserialize, Default)]
        struct RemoteObject {
            value: Option<bool>,
            description: Option<String>,
        }

        let session = &self.session;
        let world = match world {
            Some(world) => world,
            None => create_world(session, frame).await?,
        };
        let evaluate = evaluate(session, script, world)
            .bool("awaitPromise", true)
            .bool("returnByValue", true);
        let evaluated: Evaluated = serde_json::from_slice(&session.send(evaluate).await?)
            .map_err(|error| EngineError::Unexpected(error.to_string()))?;
        if let Some(details) = evaluated.exception {
            // Nothing in the page can cause this.
            let error = details
                .exception
                .and_then(|exception| exception.description)
                .or(details.text);
            return Err(EngineError::Unexpected(error.unwrap_or_default()));
        }
        Ok(evaluated.result.value == Some(true))
    }

    /// Waits for `work`, which consists of several steps, for as long as the browser may take for one.
    async fn in_time<T>(
        &self,
        work: impl Future<Output = Result<T, EngineError>>,
    ) -> Result<T, EngineError> {
        let limit = self.session.command_timeout();
        let Some(duration) = limit.limit() else {
            return work.await;
        };
        if let Ok(done) = timeout(duration, work).await {
            return done;
        }
        self.session.check_browser().await;
        let reason = self.session.reason();
        Err(reason.unwrap_or(EngineError::LoadTimeout(limit)))
    }

    /// Prints the page and streams the PDF into `sink`. Nothing is sent unless printing succeeded. `loads` is
    /// as in [`Self::settle`].
    pub(crate) async fn print(
        &self,
        options: &PdfOptions,
        sink: &PdfSink,
        loads: bool,
        printed_all: impl FnOnce(),
    ) -> Result<u64, EngineError> {
        let loading = &self.setup.loading;
        loading.take_missed_asset();
        let mut stream = self.print_once(options).await?;
        // Style sheets for print can ask for assets that nothing has asked for before.
        for _ in 0..MAX_REPRINTS {
            if !loads || !loading.take_missed_asset() {
                break;
            }
            drop(stream);
            self.in_time(loading.finished(&self.session)).await?;
            stream = self.print_once(options).await?;
        }

        // The browser has printed; what remains is moving the PDF out of it.
        printed_all();
        // A request that the document made up to now may be reported after the PDF. The page answers in turn,
        // and nothing is sent before it has. In the engine's world, because a page without scripts has no
        // other one, and making one takes a millisecond.
        let last_word = evaluate(&self.session, "0", self.setup.world);
        let last_word = self.session.start(last_word)?;
        let span = engine_span!(
            parent: Span::current().id(),
            "atli.reports.pdf.stream",
            atli.reports.pdf.size = tracing::field::Empty,
        );
        let streamed = pdf::stream_to(
            stream,
            last_word,
            sink,
            self.pdf_read_chunk_size,
            &self.setup.directory,
        )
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

    async fn print_once(&self, options: &PdfOptions) -> Result<PdfStream<'_>, EngineError> {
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
        Ok(PdfStream::new(&self.session, handle))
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

/// The command that runs a script of the engine in a world of its own.
fn evaluate(session: &Session, script: &str, world: i32) -> Message {
    session
        .message("Runtime.evaluate")
        .string(
            "expression",
            &format!("{script}\n//# sourceURL={}", *SCRIPT_NAME),
        )
        .int("contextId", world)
}

/// Makes the engine's own JavaScript world in a frame.
pub(crate) async fn create_world(session: &Session, frame: &str) -> Result<i32, EngineError> {
    #[derive(Deserialize)]
    struct World {
        #[serde(rename = "executionContextId")]
        id: i32,
    }
    let create = session
        .message("Page.createIsolatedWorld")
        .string("frameId", frame)
        .string("worldName", WORLD);
    let world: World = serde_json::from_slice(&session.send(create).await?)
        .map_err(|error| EngineError::Unexpected(error.to_string()))?;
    Ok(world.id)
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
