use std::{
    collections::{HashMap, HashSet},
    io,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
    task::{Context, Poll, Waker},
};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    task::JoinHandle,
};
use tokio_websockets::{Limits, Message, ServerBuilder};

use super::{FakeBrowser, eventually};

pub(crate) const PDF: &[u8] = b"%PDF-1.4 fake %%EOF";

/// A scripted browser: a `DevTools` server in the test, and a script the engine launches that
/// reports the server's address. By default it answers like a browser that renders [`PDF`].
pub(crate) struct FakeDevTools {
    address: String,
    state: Arc<Mutex<State>>,
    task: JoinHandle<()>,
}

/// How the browser answers a command.
#[derive(Clone)]
pub(crate) enum Answer {
    Default,
    Result(Value),
    Error(i32, &'static str),
    /// Answer only once the test calls [`FakeDevTools::release`].
    Hold,
}

#[derive(Debug, Clone)]
pub(crate) struct Command {
    connection: usize,
    pub(crate) id: i64,
    pub(crate) method: String,
    pub(crate) session: Option<String>,
    pub(crate) params: Value,
}

type Responder = Box<dyn FnMut(&Command) -> Answer + Send>;

#[derive(Default)]
struct State {
    responders: HashMap<&'static str, Responder>,
    commands: Vec<Command>,
    held: Vec<Command>,
    contexts: HashSet<String>,
    last_id: usize,
    /// One per connection. Several browsers can be connected while one replaces another.
    outgoing: Vec<mpsc::UnboundedSender<Option<String>>>,
    paused: bool,
    reader: Option<Waker>,
}

impl FakeDevTools {
    pub(crate) async fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = format!(
            "ws://{}/devtools/browser/fake",
            listener.local_addr().unwrap()
        );
        let state = Arc::new(Mutex::new(State::default()));
        let serving = Arc::clone(&state);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                // Or Linux holds each answer back for 40 ms.
                stream.set_nodelay(true).unwrap();
                tokio::spawn(serve(stream, Arc::clone(&serving)));
            }
        });
        Self {
            address,
            state,
            task,
        }
    }

    pub(crate) fn address(&self) -> &str {
        &self.address
    }

    /// A script that reports this server as its `DevTools` endpoint and keeps running.
    pub(crate) fn script(&self) -> FakeBrowser {
        FakeBrowser::new(&format!(
            "echo 'DevTools listening on {}' >&2; exec sleep 600",
            self.address
        ))
    }

    /// Answers `method` with `respond` from now on.
    pub(crate) fn on(
        &self,
        method: &'static str,
        respond: impl FnMut(&Command) -> Answer + Send + 'static,
    ) {
        self.lock().responders.insert(method, Box::new(respond));
    }

    /// Answers the commands held back, and `method` normally from now on.
    pub(crate) fn release(&self, method: &'static str) {
        let mut state = self.lock();
        state.responders.remove(method);
        for command in std::mem::take(&mut state.held) {
            state.answer(&command, Answer::Default);
        }
    }

    /// Answers `method` normally from now on, but never the commands held back.
    pub(crate) fn forget(&self, method: &'static str) {
        let mut state = self.lock();
        state.responders.remove(method);
        state.held.clear();
    }

    /// Sends a message on the newest connection.
    pub(crate) fn emit(&self, message: &Value) {
        self.emit_raw(&message.to_string());
    }

    pub(crate) fn emit_raw(&self, message: &str) {
        let state = self.lock();
        state.send(state.outgoing.len() - 1, message.to_owned());
    }

    /// Drops the newest connection without a close handshake.
    pub(crate) fn abort(&self) {
        let _ = self.lock().outgoing.last().unwrap().send(None);
    }

    /// Stops reading from the socket, so what the engine writes piles up.
    pub(crate) fn pause_reading(&self) {
        self.lock().paused = true;
    }

    pub(crate) fn resume_reading(&self) {
        let mut state = self.lock();
        state.paused = false;
        if let Some(reader) = state.reader.take() {
            reader.wake();
        }
    }

    pub(crate) fn commands(&self) -> Vec<Command> {
        self.lock().commands.clone()
    }

    pub(crate) fn methods(&self) -> Vec<String> {
        self.commands().into_iter().map(|c| c.method).collect()
    }

    pub(crate) fn count(&self, method: &str) -> usize {
        self.methods()
            .iter()
            .filter(|known| *known == method)
            .count()
    }

    pub(crate) async fn received(&self, method: &str) -> Command {
        eventually(method, || self.count(method) > 0).await;
        self.commands()
            .into_iter()
            .rfind(|command| command.method == method)
            .unwrap()
    }

    /// The browser contexts that exist.
    pub(crate) fn contexts(&self) -> usize {
        self.lock().contexts.len()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }
}

impl Drop for FakeDevTools {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl State {
    fn handle(&mut self, command: &Command) {
        let answer = self
            .responders
            .get_mut(command.method.as_str())
            .map_or(Answer::Default, |respond| respond(command));
        self.commands.push(command.clone());
        self.answer(command, answer);
    }

    fn answer(&mut self, command: &Command, answer: Answer) {
        if matches!(answer, Answer::Default) && command.method == "Page.setDocumentContent" {
            for (event, parameters) in [
                ("Page.documentOpened", json!({"frame": {"id": "target"}})),
                ("Page.loadEventFired", json!({"timestamp": 1})),
            ] {
                self.send(
                    command.connection,
                    json!({"method": event, "params": parameters, "sessionId": command.session})
                        .to_string(),
                );
            }
        }
        let reply = match answer {
            Answer::Default => json!({"id": command.id, "result": self.default_result(command)}),
            Answer::Result(result) => json!({"id": command.id, "result": result}),
            Answer::Error(code, message) => {
                json!({"id": command.id, "error": {"code": code, "message": message}})
            }
            Answer::Hold => return self.held.push(command.clone()),
        };
        self.send(command.connection, reply.to_string());
    }

    fn default_result(&mut self, command: &Command) -> Value {
        self.last_id += 1;
        let id = self.last_id;
        match command.method.as_str() {
            "Target.createBrowserContext" => {
                let context = format!("context-{id}");
                self.contexts.insert(context.clone());
                json!({"browserContextId": context})
            }
            "Target.disposeBrowserContext" => {
                let context = command.params["browserContextId"].as_str().unwrap();
                assert!(self.contexts.remove(context), "{context} does not exist");
                json!({})
            }
            "Target.createTarget" => json!({"targetId": format!("target-{id}")}),
            "Target.attachToTarget" => json!({"sessionId": format!("session-{id}")}),
            "Browser.getWindowForTarget" => json!({"windowId": id}),
            "Page.createIsolatedWorld" => json!({"executionContextId": id}),
            "Page.printToPDF" => json!({"stream": format!("pdf-{id}")}),
            "IO.read" => json!({
                "base64Encoded": true,
                "data": base64_simd::STANDARD.encode_to_string(PDF),
                "eof": true
            }),
            _ => json!({}),
        }
    }

    fn send(&self, connection: usize, message: String) {
        let _ = self.outgoing[connection].send(Some(message));
    }
}

async fn serve(stream: TcpStream, state: Arc<Mutex<State>>) {
    let gated = Gated {
        stream,
        state: Arc::clone(&state),
    };
    let Ok((_, socket)) = ServerBuilder::new()
        .limits(Limits::unlimited())
        .accept(gated)
        .await
    else {
        return;
    };
    let (mut sink, mut stream) = socket.split();
    let (outgoing, mut messages) = mpsc::unbounded_channel();
    let connection = {
        let mut state = state.lock().unwrap();
        state.outgoing.push(outgoing);
        state.outgoing.len() - 1
    };
    let write = async move {
        while let Some(Some(message)) = messages.recv().await {
            if sink.send(Message::text(message)).await.is_err() {
                return;
            }
        }
    };
    let read = async {
        while let Some(Ok(message)) = stream.next().await {
            let Some(text) = message.as_text() else {
                continue;
            };
            let command: Value = serde_json::from_str(text).expect("the engine writes valid JSON");
            state.lock().unwrap().handle(&Command {
                connection,
                id: command["id"].as_i64().unwrap(),
                method: command["method"].as_str().unwrap().to_owned(),
                session: command["sessionId"].as_str().map(str::to_owned),
                params: command["params"].clone(),
            });
        }
    };
    tokio::select! {
        () = write => {}
        () = read => {}
    }
}

/// A socket that reads nothing while the browser is paused.
struct Gated {
    stream: TcpStream,
    state: Arc<Mutex<State>>,
}

impl AsyncRead for Gated {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        {
            let mut state = self.state.lock().unwrap();
            if state.paused {
                state.reader = Some(context.waker().clone());
                return Poll::Pending;
            }
        }
        Pin::new(&mut self.stream).poll_read(context, buffer)
    }
}

impl AsyncWrite for Gated {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(context, data)
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(context)
    }
}
