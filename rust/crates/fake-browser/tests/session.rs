//! Drives the stub's executable as an engine does.

use fake_browser::ws;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Browser {
    process: Child,
    writer: TcpStream,
    reader: ws::Reader<BufReader<TcpStream>>,
    last_id: u32,
}

impl Browser {
    fn launch(environment: &[(&str, &str)]) -> Self {
        let mut process = Command::new(env!("CARGO_BIN_EXE_fake-browser"))
            .args([
                "--remote-debugging-port=0",
                "--headless",
                "--user-data-dir=/nowhere",
            ])
            .envs(environment.iter().copied())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let address = BufReader::new(process.stderr.take().unwrap())
            .lines()
            .map_while(Result::ok)
            .find_map(|line| {
                let url = line.strip_prefix("DevTools listening on ws://")?.to_owned();
                Some(url.split('/').next()?.to_owned())
            })
            .unwrap();
        let mut writer = TcpStream::connect(address).unwrap();
        writer
            .write_all(b"GET / HTTP/1.1\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n")
            .unwrap();
        let response = ws::read_http_head(&mut writer).unwrap().unwrap();
        assert!(response.starts_with(b"HTTP/1.1 101 "));
        let reader = BufReader::new(writer.try_clone().unwrap());
        Self {
            process,
            writer,
            reader: ws::Reader::new(reader, usize::MAX),
            last_id: 0,
        }
    }

    /// Sends a command and returns its reply and the events that came before it.
    fn send(&mut self, method: &str, session: &str, params: &str) -> (String, Vec<String>) {
        self.last_id += 1;
        let session = if session.is_empty() {
            String::new()
        } else {
            format!("\"sessionId\":\"{session}\",")
        };
        let id = self.last_id;
        let command =
            format!("{{\"id\":{id},\"method\":\"{method}\",{session}\"params\":{params}}}");
        ws::write(&mut self.writer, ws::TEXT, true, &[command.as_bytes()]).unwrap();
        let mut events = Vec::new();
        loop {
            let message = self.next();
            if message.starts_with(&format!("{{\"id\":{id},")) {
                return (message, events);
            }
            events.push(message);
        }
    }

    fn next(&mut self) -> String {
        let mut message = ws::Message::default();
        assert!(self.reader.read(&mut message).unwrap());
        String::from_utf8(message.head).unwrap()
    }

    fn open_page(&mut self) -> String {
        let (reply, _) = self.send("Target.createBrowserContext", "", "{}");
        let context = value(&reply, "browserContextId");
        let params = format!("{{\"url\":\"about:blank\",\"browserContextId\":\"{context}\"}}");
        let (reply, _) = self.send("Target.createTarget", "", &params);
        let params = format!(
            "{{\"targetId\":\"{}\",\"flatten\":true}}",
            value(&reply, "targetId")
        );
        let (reply, events) = self.send("Target.attachToTarget", "", &params);
        let session = value(&reply, "sessionId");
        assert_eq!(value(&events[0], "sessionId"), session);
        session
    }

    fn print(&mut self, session: &str) -> usize {
        let (reply, _) = self.send("Page.printToPDF", session, "{}");
        let read = format!(
            "{{\"handle\":\"{}\",\"size\":1048576}}",
            value(&reply, "stream")
        );
        let mut length = 0;
        loop {
            let (reply, _) = self.send("IO.read", session, &read);
            let data = value(&reply, "data");
            if reply.contains("\"eof\":true") {
                assert_eq!(data, "");
                return length;
            }
            length += data.len() / 4 * 3 - data.matches('=').count();
        }
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// The string `name` holds anywhere in `message`.
fn value(message: &str, name: &str) -> String {
    let start = message.find(&format!("\"{name}\":\"")).unwrap() + name.len() + 4;
    message[start..].split('"').next().unwrap().to_owned()
}

#[test]
fn converts_a_document_of_any_size() {
    let mut browser = Browser::launch(&[("FAKE_BROWSER_PDF_BYTES", "3000000")]);
    let session = browser.open_page();
    let html = "x".repeat(700_000);
    browser.send(
        "Page.setDocumentContent",
        &session,
        &format!("{{\"frameId\":\"F\",\"html\":\"{html}\"}}"),
    );
    assert_eq!(browser.print(&session), 3_000_000);

    let html = "<!--fake-browser pdf=2000 delay=50--><p>";
    browser.send(
        "Page.setDocumentContent",
        &session,
        &format!("{{\"frameId\":\"F\",\"html\":\"{html}\"}}"),
    );
    let started = Instant::now();
    assert_eq!(browser.print(&session), 2000);
    assert!(started.elapsed() >= Duration::from_millis(50));
}

#[test]
fn reports_signals_and_images_only_to_the_domains_enabled() {
    let mut browser = Browser::launch(&[("FAKE_BROWSER_IMAGES", "5000,60")]);
    let session = browser.open_page();
    let content = "{\"frameId\":\"F\",\"html\":\"<p>\"}";
    let (_, events) = browser.send("Page.setDocumentContent", &session, content);
    assert_eq!(events, [""; 0]);

    browser.send("Network.enable", &session, "{}");
    browser.send("Runtime.addBinding", &session, "{\"name\":\"__signal\"}");
    let (_, events) = browser.send("Page.setDocumentContent", &session, content);
    assert_eq!(events.len(), 10);
    assert_eq!(value(&events[0], "url").len(), 5000);
    assert_eq!(value(&events[7], "url").len(), 60);
    let signal = browser.next();
    assert!(
        signal
            .starts_with("{\"method\":\"Runtime.bindingCalled\",\"params\":{\"name\":\"__signal\"")
    );

    // Another page has its own domains, and one that is turned off is silent again.
    let other = browser.open_page();
    let (_, events) = browser.send("Page.setDocumentContent", &other, content);
    assert_eq!(events, [""; 0]);
    browser.send("Network.enable", &other, "{}");
    browser.send("Network.disable", &other, "{}");
    let (_, events) = browser.send("Page.setDocumentContent", &other, content);
    assert_eq!(events, [""; 0]);
}

#[test]
fn rejects_and_records_what_it_does_not_know() {
    let log =
        std::env::temp_dir().join(format!("rustexp-bench-fake-browser-{}", std::process::id()));
    let mut browser = Browser::launch(&[("FAKE_BROWSER_LOG", log.to_str().unwrap())]);
    let (reply, _) = browser.send("Browser.fly", "", "{\"up\":1}");
    assert!(reply.contains("\"error\":{\"code\":-32601,"));
    let (reply, _) = browser.send("Page.enable", "gone", "{}");
    assert!(reply.contains("\"error\":{\"code\":-32001,"));
    let logged = std::fs::read_to_string(&log).unwrap();
    std::fs::remove_file(&log).unwrap();
    assert!(logged.contains("unknown method Browser.fly"));
    assert!(logged.contains("Session with given id not found."));
}

#[test]
fn exits_when_told_to_close() {
    let mut browser = Browser::launch(&[]);
    assert_eq!(
        browser.send("Browser.close", "", "{}").0,
        "{\"id\":1,\"result\":{}}"
    );
    assert!(browser.process.wait().unwrap().success());
}

/// The replies are chrome-headless-shell 158's, word for word.
#[test]
fn keeps_a_window_for_each_page() {
    let mut browser = Browser::launch(&[]);
    let (first, second) = (browser.open_page(), browser.open_page());
    let bounds = |id: u32, state: &str| {
        format!(
            "\"result\":{{\"windowId\":{id},\"bounds\":{{\"left\":0,\"top\":0,\"width\":800,\"height\":600,\"windowState\":\"{state}\"}}}}"
        )
    };
    let (reply, _) = browser.send("Browser.getWindowForTarget", &second, "{}");
    assert!(reply.contains(&bounds(2, "normal")), "{reply}");
    let minimize = "{\"windowId\":2,\"bounds\":{\"windowState\":\"minimized\"}}";
    let (reply, events) = browser.send("Browser.setWindowBounds", &second, minimize);
    assert!(reply.contains("\"result\":{},"), "{reply}");
    assert_eq!(events, [""; 0]);
    let (reply, _) = browser.send("Browser.getWindowForTarget", &second, "{}");
    assert!(reply.contains(&bounds(2, "minimized")), "{reply}");
    let (reply, _) = browser.send("Browser.getWindowForTarget", &first, "{}");
    assert!(reply.contains(&bounds(1, "normal")), "{reply}");

    let nowhere = "{\"windowId\":9,\"bounds\":{\"windowState\":\"minimized\"}}";
    let (reply, _) = browser.send("Browser.setWindowBounds", &first, nowhere);
    assert!(reply.contains("{\"code\":-32000,\"message\":\"Browser window not found\"}"));
}

#[test]
fn has_no_dialog_to_close() {
    let log =
        std::env::temp_dir().join(format!("rustexp-bench-fake-dialog-{}", std::process::id()));
    let mut browser = Browser::launch(&[("FAKE_BROWSER_LOG", log.to_str().unwrap())]);
    let session = browser.open_page();
    let (reply, _) = browser.send(
        "Page.handleJavaScriptDialog",
        &session,
        "{\"accept\":false}",
    );
    assert!(reply.contains("{\"code\":-32602,\"message\":\"No dialog is showing\"}"));
    assert!(!log.exists(), "an answer Chrome gives is not a problem");
}

#[test]
fn tells_a_debugger_of_every_script() {
    let mut browser = Browser::launch(&[]);
    let session = browser.open_page();
    let (reply, _) = browser.send("Page.createIsolatedWorld", &session, "{\"frameId\":\"F\"}");
    assert!(reply.contains("{\"executionContextId\":2}"), "{reply}");
    let expression = "{\"expression\":\"1\",\"contextId\":2}";
    let (reply, events) = browser.send("Runtime.evaluate", &session, expression);
    assert_eq!(events, [""; 0]);
    // Otherwise the engine would take the page for one that never comes to rest, and ask ten times.
    assert!(
        reply.contains("{\"type\":\"boolean\",\"value\":false}"),
        "{reply}"
    );
    let (reply, _) = browser.send("Debugger.enable", &session, "{}");
    assert!(reply.contains("\"debuggerId\""), "{reply}");
    let (_, events) = browser.send("Runtime.evaluate", &session, expression);
    assert_eq!(events.len(), 1);
    assert!(events[0].starts_with("{\"method\":\"Debugger.scriptParsed\""));
    assert_eq!(value(&events[0], "url"), "");
    // The engine knows its own by the name it gives them.
    let named = "{\"expression\":\"0\\n//# sourceURL=mine\",\"contextId\":2}";
    let (reply, events) = browser.send("Runtime.evaluate", &session, named);
    assert_eq!(value(&events[0], "url"), "mine");
    assert!(reply.contains("\"value\":0"), "{reply}");
}
