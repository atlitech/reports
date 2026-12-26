//! A stand-in for Chromium that answers the engine's `DevTools` commands and renders nothing.
//!
//! Suite B puts it behind both servers, so what is left to measure is the server. Replies and events
//! copy what `devtools-recorder` saw chrome-headless-shell 158 send, in the same order and at the same
//! size, because receiving them is part of the server's work.
//!
//! The engine starts its browser with a minimal environment, so set these through
//! `ReportsEngine:Browser:EnvironmentVariables`:
//!
//! With `--remote-debugging-pipe` it uses descriptors 3 and 4, as Chromium does, and opens no port.
//!
//! | Variable | Meaning |
//! | --- | --- |
//! | `FAKE_BROWSER_PDF_BYTES` | Size of every PDF (default 65536) |
//! | `FAKE_BROWSER_DELAY_MS` | How long `Page.printToPDF` takes (default 0) |
//! | `FAKE_BROWSER_IMAGES` | Lengths of the document's `data:` image URLs, comma-separated. With the Network domain enabled, Chromium repeats each URL in two events |
//! | `FAKE_BROWSER_LOG` | File that problems are appended to, besides standard error |
//!
//! A document that starts with `<!--fake-browser pdf=1048576 delay=20-->` overrides the first two for
//! itself.

use fake_browser::{
    message::{self, Command},
    pdf, pipe, ws,
};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Display;
use std::io::{self, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{FromRawFd as _, OwnedFd};
use std::os::unix::net::UnixStream;
use std::str::FromStr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// What the engine asks `IO.read` for, encoded before the endpoint is announced.
const USUAL_CHUNK: usize = 1024 * 1024;
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/158.0.8127.91 Safari/537.36";
/// Enough of a message to hold its routing fields, a short command whole, and a document's marker.
const HEAD: usize = 4096;
/// How long the process outlives its last client, so that a server that was killed leaves none behind.
const LINGER: Duration = Duration::from_secs(10);

struct Config {
    pdf_bytes: usize,
    delay: Duration,
    images: Vec<usize>,
}

fn main() -> io::Result<()> {
    if std::env::args().any(|argument| argument == "--version") {
        println!("fake-browser {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let config = Config {
        pdf_bytes: variable("FAKE_BROWSER_PDF_BYTES").unwrap_or(64 * 1024),
        delay: Duration::from_millis(variable("FAKE_BROWSER_DELAY_MS").unwrap_or(0)),
        images: std::env::var("FAKE_BROWSER_IMAGES")
            .unwrap_or_default()
            .split(',')
            .filter_map(|length| length.trim().parse().ok())
            .collect(),
    };
    let shared = Arc::new(Shared {
        filler: vec![b'A'; config.images.iter().copied().max().unwrap_or(0)],
        config,
        pdfs: Mutex::default(),
    });
    shared.pdf(shared.config.pdf_bytes, USUAL_CHUNK);

    if std::env::args().any(|argument| argument == "--remote-debugging-pipe") {
        let served = serve_pipe(&shared);
        if let Err(error) = &served {
            problem(&format!("the pipe failed: {error}"));
        }
        return served;
    }
    let listener = TcpListener::bind("127.0.0.1:0")?;
    eprintln!(
        "\nDevTools listening on ws://{}/devtools/browser/fake-browser",
        listener.local_addr()?
    );
    let clients = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
        let stream = stream?;
        let (shared, clients) = (Arc::clone(&shared), Arc::clone(&clients));
        clients.fetch_add(1, Ordering::SeqCst);
        thread::spawn(move || {
            if let Err(error) = serve(stream, &shared) {
                problem(&format!("the connection failed: {error}"));
            }
            if clients.fetch_sub(1, Ordering::SeqCst) == 1 {
                thread::sleep(LINGER);
                if clients.load(Ordering::SeqCst) == 0 {
                    std::process::exit(0);
                }
            }
        });
    }
    Ok(())
}

fn variable<T: FromStr>(name: &str) -> Option<T> {
    let value = std::env::var(name).ok()?;
    let parsed = value.parse().ok();
    if parsed.is_none() {
        problem(&format!("{name}={value} is not a number"));
    }
    parsed
}

/// Reports what must not go unnoticed. The engine shows a browser's output only at debug level, hence
/// the file.
fn problem(text: &str) {
    // Not eprintln, which panics when the reader of standard error has gone.
    let _ = writeln!(io::stderr(), "FAKE-BROWSER PROBLEM: {text}");
    if let Ok(path) = std::env::var("FAKE_BROWSER_LOG")
        && let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    {
        let _ = writeln!(file, "{text}");
    }
}

type Chunks = Arc<Vec<Vec<u8>>>;

struct Shared {
    config: Config,
    /// The base64 stand-in for image data.
    filler: Vec<u8>,
    /// The encoded PDFs, by PDF size and chunk size.
    pdfs: Mutex<HashMap<(usize, usize), Chunks>>,
}

impl Shared {
    fn pdf(&self, bytes: usize, chunk: usize) -> Chunks {
        let mut pdfs = self.pdfs.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(
            pdfs.entry((bytes, chunk))
                .or_insert_with(|| Arc::new(pdf::encode(&pdf::build(bytes), chunk))),
        )
    }
}

/// The sending half of the connection, shared with the thread that sends delayed replies.
#[derive(Clone)]
struct Outbox(Arc<Mutex<Out>>);

enum Out {
    Socket(TcpStream),
    Pipe(UnixStream),
}

impl Outbox {
    fn send(&self, parts: &[&[u8]]) -> io::Result<()> {
        self.frame(ws::TEXT, parts)
    }

    fn frame(&self, opcode: u8, parts: &[&[u8]]) -> io::Result<()> {
        match &mut *self.0.lock().unwrap_or_else(PoisonError::into_inner) {
            Out::Socket(stream) => ws::write(stream, opcode, false, parts),
            Out::Pipe(stream) => pipe::write(stream, parts),
        }
    }
}

#[derive(Default)]
struct Session {
    context: String,
    target: String,
    /// Every target has a window of its own, whose state survives until the target closes.
    window: u64,
    window_state: &'static str,
    page: bool,
    network: bool,
    debugger: bool,
    binding: Option<String>,
    pdf_bytes: Option<usize>,
    delay: Option<Duration>,
}

impl Session {
    fn window(&self) -> String {
        format!(
            "{{\"windowId\":{},\"bounds\":{{\"left\":0,\"top\":0,\"width\":800,\"height\":600,\"windowState\":\"{}\"}}}}",
            self.window, self.window_state
        )
    }
}

struct Stream {
    pdf_bytes: usize,
    next: usize,
}

struct Connection<'a> {
    shared: &'a Shared,
    outbox: Outbox,
    delayed: mpsc::Sender<(Instant, String)>,
    /// Target id to browser context id, until the target is attached.
    targets: HashMap<String, String>,
    sessions: HashMap<String, Session>,
    streams: HashMap<String, Stream>,
    last_id: u64,
    last_window: u64,
    started: Instant,
}

fn serve(mut stream: TcpStream, shared: &Shared) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let Some(request) = ws::read_http_head(&mut stream)? else {
        return Ok(());
    };
    let Some(response) = ws::accept(&request) else {
        let line = String::from_utf8_lossy(&request);
        problem(&format!(
            "not a WebSocket request: {}",
            line.lines().next().unwrap_or_default()
        ));
        return stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
    };
    stream.write_all(&response)?;

    let outbox = Outbox(Arc::new(Mutex::new(Out::Socket(stream.try_clone()?))));
    let mut reader = ws::Reader::new(io::BufReader::with_capacity(64 * 1024, stream), HEAD);
    converse(|message| reader.read(message), outbox, shared)
}

fn serve_pipe(shared: &Shared) -> io::Result<()> {
    // SAFETY: a browser started with --remote-debugging-pipe is given these two, and nothing else in this
    // process has opened or closed a descriptor before this point that could be one of them.
    #[expect(
        unsafe_code,
        reason = "nothing safe takes over a descriptor by its number"
    )]
    let (commands, replies) = unsafe { (OwnedFd::from_raw_fd(3), OwnedFd::from_raw_fd(4)) };
    let outbox = Outbox(Arc::new(Mutex::new(Out::Pipe(UnixStream::from(replies)))));
    let mut reader = io::BufReader::with_capacity(256 * 1024, UnixStream::from(commands));
    converse(
        |message| pipe::read(&mut reader, HEAD, message),
        outbox,
        shared,
    )
}

/// Answers messages until there are no more.
fn converse(
    mut read: impl FnMut(&mut ws::Message) -> io::Result<bool>,
    outbox: Outbox,
    shared: &Shared,
) -> io::Result<()> {
    let (delayed, due) = mpsc::channel();
    let timer = outbox.clone();
    thread::spawn(move || send_when_due(&due, &timer));
    let mut connection = Connection {
        shared,
        outbox,
        delayed,
        targets: HashMap::new(),
        sessions: HashMap::new(),
        streams: HashMap::new(),
        last_id: 0,
        last_window: 0,
        started: Instant::now(),
    };
    let mut message = ws::Message::default();
    let served = loop {
        match read(&mut message) {
            Ok(true) => {}
            Ok(false) => break Ok(()),
            Err(error) => break Err(error),
        }
        let handled = match message.opcode {
            ws::TEXT => {
                if let Some(command) = message::route(&message.head, &message.tail) {
                    connection.handle(&command)
                } else {
                    problem("a message is not a DevTools command");
                    Ok(())
                }
            }
            ws::PING => connection.outbox.frame(ws::PONG, &[&message.head]),
            ws::CLOSE => break connection.outbox.frame(ws::CLOSE, &[&message.head]),
            _ => Ok(()),
        };
        if let Err(error) = handled {
            break Err(error);
        }
    };
    // The server drops the connection without a closing handshake when it shuts down.
    served.or_else(|error| match error.kind() {
        io::ErrorKind::ConnectionReset
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::UnexpectedEof => Ok(()),
        _ => Err(error),
    })
}

/// Sends each reply at its time, until the connection is gone.
fn send_when_due(due: &mpsc::Receiver<(Instant, String)>, outbox: &Outbox) {
    let mut waiting: BTreeMap<(Instant, u64), String> = BTreeMap::new();
    let mut sequence = 0;
    loop {
        let received = match waiting.first_key_value() {
            Some((&(at, _), _)) => due.recv_timeout(at.saturating_duration_since(Instant::now())),
            None => due.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match received {
            Ok((at, reply)) => {
                sequence += 1;
                waiting.insert((at, sequence), reply);
            }
            Err(RecvTimeoutError::Timeout) => {
                if let Some((_, reply)) = waiting.pop_first()
                    && outbox.send(&[reply.as_bytes()]).is_err()
                {
                    return;
                }
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

impl Connection<'_> {
    fn handle(&mut self, command: &Command) -> io::Result<()> {
        if let Some(session) = command.session {
            if !self.sessions.contains_key(session) {
                return self.fail(command, -32001, "Session with given id not found.");
            }
            return self.handle_page(command, session);
        }
        match command.method {
            "Target.createBrowserContext" => {
                let context = self.id();
                self.reply(
                    command,
                    format_args!("{{\"browserContextId\":\"{context}\"}}"),
                )
            }
            "Target.createTarget" => {
                let target = self.id();
                let context = message::field(command.params, "browserContextId");
                self.targets
                    .insert(target.clone(), context.unwrap_or_default().to_owned());
                self.reply(command, format_args!("{{\"targetId\":\"{target}\"}}"))
            }
            "Target.attachToTarget" => self.attach(command),
            "Target.disposeBrowserContext" => {
                let context =
                    message::field(command.params, "browserContextId").unwrap_or_default();
                let closed: Vec<String> = self
                    .sessions
                    .iter()
                    .filter(|(_, session)| session.context == context)
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in closed {
                    if let Some(session) = self.sessions.remove(&id) {
                        self.send(format_args!(
                            "{{\"method\":\"Target.detachedFromTarget\",\"params\":{{\"sessionId\":\"{id}\",\"targetId\":\"{}\"}}}}",
                            session.target
                        ))?;
                    }
                }
                self.reply(command, "{}")
            }
            // What the server asks to learn that a browser is up, and still answers.
            "Browser.getVersion" => self.reply(
                command,
                format_args!("{{\"protocolVersion\":\"1.3\",\"product\":\"HeadlessChrome/158.0.8127.91\",\"revision\":\"@c5a71dfdfc36ad35a0903e86a428da00c64661d8\",\"userAgent\":\"{USER_AGENT}\",\"jsVersion\":\"15.8.62.31\"}}"),
            ),
            "Browser.getWindowForTarget" => {
                let target = message::field(command.params, "targetId").unwrap_or_default();
                let window = self.sessions.values().find(|session| session.target == target);
                match window.map(Session::window) {
                    Some(window) => self.reply(command, window),
                    None => self.fail(command, -32602, "No target with given id found"),
                }
            }
            "Browser.setWindowBounds" => self.set_window(command),
            "Browser.close" => {
                self.reply(command, "{}")?;
                std::process::exit(0)
            }
            _ => self.unknown(command),
        }
    }

    fn attach(&mut self, command: &Command) -> io::Result<()> {
        let target = message::field(command.params, "targetId").unwrap_or_default();
        let Some(context) = self.targets.remove(target) else {
            return self.fail(command, -32602, "No target with given id found");
        };
        let id = self.id();
        self.last_window += 1;
        self.send(format_args!(
            "{{\"method\":\"Target.attachedToTarget\",\"params\":{{\"sessionId\":\"{id}\",\"targetInfo\":{{\"targetId\":\"{target}\",\"type\":\"page\",\"title\":\"\",\"url\":\"about:blank\",\"attached\":true,\"canAccessOpener\":false,\"browserContextId\":\"{context}\"}},\"waitingForDebugger\":false}}}}"
        ))?;
        self.reply(command, format_args!("{{\"sessionId\":\"{id}\"}}"))?;
        self.sessions.insert(
            id,
            Session {
                context,
                target: target.to_owned(),
                window: self.last_window,
                window_state: "normal",
                ..Session::default()
            },
        );
        Ok(())
    }

    fn handle_page(&mut self, command: &Command, id: &str) -> io::Result<()> {
        // `handle` found the session, and only this thread removes one.
        let Some(session) = self.sessions.get_mut(id) else {
            return Ok(());
        };
        match command.method {
            "Browser.getWindowForTarget" => {
                let window = session.window();
                self.reply(command, window)
            }
            "Browser.setWindowBounds" => self.set_window(command),
            // The stub runs no script, so no dialog is ever open.
            "Page.handleJavaScriptDialog" => self.reject(command, -32602, "No dialog is showing"),
            "Page.enable" => {
                if !std::mem::replace(&mut session.page, true) {
                    let event = format!("{{\"frameId\":\"{}\"}}", session.target);
                    self.event(id, "Page.frameStoppedLoading", event)?;
                }
                self.reply(command, "{}")
            }
            "Network.enable" => {
                session.network = true;
                self.reply(command, "{}")
            }
            "Network.disable" => {
                session.network = false;
                self.reply(command, "{}")
            }
            "Debugger.enable" => {
                session.debugger = true;
                self.reply(
                    command,
                    "{\"debuggerId\":\"-7869695920250563817.-3123774051736157992\"}",
                )
            }
            "Fetch.enable" | "Fetch.continueRequest" | "Fetch.fulfillRequest" => {
                self.reply(command, "{}")
            }
            "Runtime.enable" => {
                let event = format!(
                    "{{\"context\":{{\"id\":1,\"origin\":\"://\",\"name\":\"\",\"uniqueId\":\"-1608129797782376009.1189755236417704934\",\"auxData\":{{\"isDefault\":true,\"type\":\"default\",\"frameId\":\"{}\"}}}}}}",
                    session.target
                );
                self.event(id, "Runtime.executionContextCreated", event)?;
                self.reply(command, "{}")
            }
            "Runtime.addBinding" => {
                session.binding = message::field(command.params, "name").map(str::to_owned);
                self.reply(command, "{}")
            }
            "Page.addScriptToEvaluateOnNewDocument" => {
                self.reply(command, "{\"identifier\":\"1\"}")
            }
            // The page's own world is the first.
            "Page.createIsolatedWorld" => self.reply(command, "{\"executionContextId\":2}"),
            "Page.setDocumentContent" => self.set_content(command, id),
            "Runtime.evaluate" => {
                let expression = message::field(command.params, "expression").unwrap_or_default();
                // As it was sent: the end of the line is still escaped.
                let (script, url) = expression
                    .split_once("\\n//# sourceURL=")
                    .unwrap_or((expression, ""));
                if session.debugger {
                    // What Chrome says of a script of the engine's, which runs in the isolated world.
                    let event = format!(
                        "{{\"scriptId\":\"3\",\"url\":\"{url}\",\"startLine\":0,\"startColumn\":0,\"endLine\":0,\"endColumn\":{length},\"executionContextId\":1,\"hash\":\"bcc8369e24c8e8e4e6800fdd10a1990db03eb4975e151dad1e49d298ae60526d\",\"buildId\":\"\",\"executionContextAuxData\":{{\"isDefault\":false,\"type\":\"isolated\",\"frameId\":\"{target}\"}},\"isLiveEdit\":false,\"sourceMapURL\":\"\",\"hasSourceURL\":{named},\"isModule\":false,\"length\":{length},\"scriptLanguage\":\"JavaScript\",\"embedderName\":\"\"}}",
                        length = script.len(),
                        named = !url.is_empty(),
                        target = session.target
                    );
                    self.event(id, "Debugger.scriptParsed", event)?;
                }
                // The engine asks whether something still moves, and goes on asking while it does.
                self.reply(
                    command,
                    if script == "0" {
                        "{\"result\":{\"type\":\"number\",\"value\":0,\"description\":\"0\"}}"
                    } else {
                        "{\"result\":{\"type\":\"boolean\",\"value\":false}}"
                    },
                )
            }
            "Page.printToPDF" => {
                let config = &self.shared.config;
                let pdf_bytes = session.pdf_bytes.unwrap_or(config.pdf_bytes);
                let delay = session.delay.unwrap_or(config.delay);
                self.last_id += 1;
                let handle = self.last_id.to_string();
                let result = format!("{{\"data\":\"\",\"stream\":\"{handle}\"}}");
                self.streams.insert(handle, Stream { pdf_bytes, next: 0 });
                if delay.is_zero() {
                    return self.reply(command, result);
                }
                let _ = self
                    .delayed
                    .send((Instant::now() + delay, response(command, "result", result)));
                Ok(())
            }
            "IO.read" => self.read(command, id),
            "IO.close" => {
                let handle = message::field(command.params, "handle").unwrap_or_default();
                self.streams.remove(handle);
                self.reply(command, "{}")
            }
            _ => self.unknown(command),
        }
    }

    /// Knows the one change the engine makes: the window's state.
    fn set_window(&mut self, command: &Command) -> io::Result<()> {
        let id = message::field(command.params, "windowId").and_then(|id| id.parse().ok());
        let window = self
            .sessions
            .values_mut()
            .find(|session| Some(session.window) == id);
        let Some(session) = window else {
            return self.fail(command, -32000, "Browser window not found");
        };
        let minimize = message::find(command.params, b"\"minimized\"").is_some();
        session.window_state = if minimize { "minimized" } else { "normal" };
        self.reply(command, "{}")
    }

    /// Reads the marker, then reports the document as opened and loaded, and its signal as called.
    fn set_content(&mut self, command: &Command, id: &str) -> io::Result<()> {
        let marker = marker(command.params);
        let Some(session) = self.sessions.get_mut(id) else {
            return Ok(());
        };
        session.pdf_bytes = marker.0;
        session.delay = marker.1;
        let (page, network) = (session.page, session.network);
        let (target, binding) = (session.target.clone(), session.binding.clone());
        let loader = self.id();
        if page {
            self.event(id, "Page.documentOpened", format_args!(
                "{{\"frame\":{{\"id\":\"{target}\",\"loaderId\":\"{loader}\",\"url\":\"about:blank\",\"domainAndRegistry\":\"\",\"securityOrigin\":\"://\",\"securityOriginDetails\":{{\"isLocalhost\":false}},\"mimeType\":\"text/html\",\"adFrameStatus\":{{\"adFrameType\":\"none\"}},\"secureContextType\":\"InsecureScheme\",\"crossOriginIsolatedContextType\":\"NotIsolated\",\"gatedAPIFeatures\":[]}}}}"
            ))?;
            let at = self.timestamp();
            self.event(
                id,
                "Page.domContentEventFired",
                format_args!("{{\"timestamp\":{at}}}"),
            )?;
        }
        if network {
            for index in 0..self.shared.config.images.len() {
                self.image(id, &target, &loader, index)?;
            }
        }
        self.reply(command, "{}")?;
        if page {
            let at = self.timestamp();
            self.event(
                id,
                "Page.loadEventFired",
                format_args!("{{\"timestamp\":{at}}}"),
            )?;
        }
        if let Some(name) = binding {
            self.event(
                id,
                "Runtime.bindingCalled",
                format_args!(
                    "{{\"name\":\"{name}\",\"payload\":\"ready\",\"executionContextId\":1}}"
                ),
            )?;
        }
        Ok(())
    }

    /// The five events of one `data:` image, two of which repeat its URL.
    fn image(&self, id: &str, target: &str, loader: &str, index: usize) -> io::Result<()> {
        const SCHEME: &str = "data:image/png;base64,";
        let length = self.shared.config.images[index].saturating_sub(SCHEME.len());
        let data = &self.shared.filler[..length];
        let request = format!("137.{}", index + 1);
        let at = self.timestamp();
        self.outbox.send(&[
            format!("{{\"method\":\"Network.requestWillBeSent\",\"params\":{{\"requestId\":\"{request}\",\"loaderId\":\"{loader}\",\"documentURL\":\"about:blank\",\"request\":{{\"url\":\"{SCHEME}").as_bytes(),
            data,
            format!("\",\"method\":\"GET\",\"headers\":{{\"User-Agent\":\"{USER_AGENT}\",\"Referer\":\"\"}},\"mixedContentType\":\"none\",\"initialPriority\":\"Low\",\"referrerPolicy\":\"strict-origin-when-cross-origin\",\"isSameSite\":false}},\"timestamp\":{at},\"wallTime\":1797976167.866404,\"initiator\":{{\"type\":\"parser\",\"url\":\"about:blank\",\"lineNumber\":66,\"columnNumber\":1}},\"redirectHasExtraInfo\":false,\"type\":\"Image\",\"frameId\":\"{target}\",\"hasUserGesture\":false}},\"sessionId\":\"{id}\"}}").as_bytes(),
        ])?;
        self.event(
            id,
            "Network.requestServedFromCache",
            format_args!("{{\"requestId\":\"{request}\"}}"),
        )?;
        self.outbox.send(&[
            format!("{{\"method\":\"Network.responseReceived\",\"params\":{{\"requestId\":\"{request}\",\"loaderId\":\"{loader}\",\"timestamp\":{at},\"type\":\"Image\",\"response\":{{\"url\":\"{SCHEME}").as_bytes(),
            data,
            format!("\",\"status\":200,\"statusText\":\"OK\",\"headers\":{{\"Content-Type\":\"image/png\"}},\"mimeType\":\"image/png\",\"charset\":\"\",\"connectionReused\":false,\"connectionId\":0,\"fromDiskCache\":false,\"fromServiceWorker\":false,\"fromPrefetchCache\":false,\"encodedDataLength\":0,\"protocol\":\"data\",\"securityState\":\"unknown\"}},\"hasExtraInfo\":false,\"frameId\":\"{target}\"}},\"sessionId\":\"{id}\"}}").as_bytes(),
        ])?;
        let bytes = length / 4 * 3;
        self.event(id, "Network.dataReceived", format_args!(
            "{{\"requestId\":\"{request}\",\"timestamp\":{at},\"dataLength\":{bytes},\"encodedDataLength\":0}}"
        ))?;
        self.event(id, "Network.loadingFinished", format_args!(
            "{{\"requestId\":\"{request}\",\"timestamp\":{at},\"encodedDataLength\":0,\"encodedBodyLength\":0}}"
        ))
    }

    /// Returns the next chunk. As in Chromium, the end is a separate, empty read.
    fn read(&mut self, command: &Command, session: &str) -> io::Result<()> {
        let handle = message::field(command.params, "handle").unwrap_or_default();
        let size = message::field(command.params, "size")
            .and_then(|size| size.parse().ok())
            .unwrap_or(USUAL_CHUNK);
        let Some(stream) = self.streams.get_mut(handle) else {
            return self.fail(command, -32602, "Invalid stream handle");
        };
        let chunks = self.shared.pdf(stream.pdf_bytes, size);
        let Some(chunk) = chunks.get(stream.next) else {
            return self.reply(
                command,
                "{\"base64Encoded\":true,\"data\":\"\",\"eof\":true}",
            );
        };
        stream.next += 1;
        self.outbox.send(&[
            format!(
                "{{\"id\":{},\"result\":{{\"base64Encoded\":true,\"data\":\"",
                command.id
            )
            .as_bytes(),
            chunk,
            format!("\",\"eof\":false}},\"sessionId\":\"{session}\"}}").as_bytes(),
        ])
    }

    fn unknown(&self, command: &Command) -> io::Result<()> {
        problem(&format!(
            "unknown method {} (session: {:?}, params: {})",
            command.method,
            command.session,
            String::from_utf8_lossy(command.params)
        ));
        let text = format!("'{}' wasn't found", command.method);
        self.outbox
            .send(&[response(command, "error", error(-32601, &text)).as_bytes()])
    }

    /// An error that a right command cannot get, so it is recorded as well.
    fn fail(&self, command: &Command, code: i32, text: &str) -> io::Result<()> {
        problem(&format!("{}: {text}", command.method));
        self.reject(command, code, text)
    }

    fn reject(&self, command: &Command, code: i32, text: &str) -> io::Result<()> {
        self.outbox
            .send(&[response(command, "error", error(code, text)).as_bytes()])
    }

    fn reply(&self, command: &Command, result: impl Display) -> io::Result<()> {
        self.outbox
            .send(&[response(command, "result", result).as_bytes()])
    }

    fn event(&self, session: &str, method: &str, params: impl Display) -> io::Result<()> {
        self.send(format_args!(
            "{{\"method\":\"{method}\",\"params\":{params},\"sessionId\":\"{session}\"}}"
        ))
    }

    fn send(&self, message: impl Display) -> io::Result<()> {
        self.outbox.send(&[message.to_string().as_bytes()])
    }

    /// An identifier in Chromium's format.
    fn id(&mut self) -> String {
        self.last_id += 1;
        format!("{:032X}", u128::from(self.last_id) << 64 | 0xfa_4eb7)
    }

    fn timestamp(&self) -> f64 {
        1_183_551.0 + self.started.elapsed().as_secs_f64()
    }
}

fn response(command: &Command, outcome: &str, value: impl Display) -> String {
    match command.session {
        Some(session) => format!(
            "{{\"id\":{},\"{outcome}\":{value},\"sessionId\":\"{session}\"}}",
            command.id
        ),
        None => format!("{{\"id\":{},\"{outcome}\":{value}}}", command.id),
    }
}

fn error(code: i32, text: &str) -> String {
    format!("{{\"code\":{code},\"message\":\"{text}\"}}")
}

/// The PDF size and the delay a document asks for in its first comment.
fn marker(params: &[u8]) -> (Option<usize>, Option<Duration>) {
    const NAME: &[u8] = b"fake-browser ";
    let Some(start) = message::find(params, NAME) else {
        return (None, None);
    };
    let marker = String::from_utf8_lossy(&params[start + NAME.len()..]);
    let marker = marker.split("--").next().unwrap_or_default();
    let number = |name: &str| {
        marker
            .split_whitespace()
            .find_map(|word| word.strip_prefix(name)?.parse::<u64>().ok())
    };
    (
        number("pdf=").and_then(|bytes| usize::try_from(bytes).ok()),
        number("delay=").map(Duration::from_millis),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_marker_of_a_document() {
        let params = br#"{"frameId":"F","html":"<!--fake-browser pdf=2048 delay=20--><p>pdf=1"#;
        assert_eq!(
            marker(params),
            (Some(2048), Some(Duration::from_millis(20)))
        );
        assert_eq!(marker(br#"{"html":"<p>pdf=1</p>"}"#), (None, None));
    }
}
