//! Stands between a server and a real browser and writes down every `DevTools` message.
//!
//! Set it as the server's browser executable, with `RECORDER_BROWSER` naming the real one and
//! `RECORDER_LOG` the file to append to. The recordings are what the stub's replies and events are
//! modelled on, and how to check that they still match.

use fake_browser::ws;
use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

const MARKER: &str = "DevTools listening on ";
/// What the log keeps of each end of a message that is longer than both; its length is recorded too.
const LOGGED_BYTES: usize = 900;

fn main() -> io::Result<()> {
    let browser = std::env::var("RECORDER_BROWSER").map_err(io::Error::other)?;
    let log = std::env::var("RECORDER_LOG").map_err(io::Error::other)?;
    let log = Arc::new(Mutex::new(
        OpenOptions::new().create(true).append(true).open(log)?,
    ));

    let mut child = Command::new(browser)
        .args(std::env::args_os().skip(1))
        .stderr(Stdio::piped())
        .spawn()?;
    let mut errors = BufReader::new(child.stderr.take().ok_or(io::ErrorKind::BrokenPipe)?);
    let endpoint = loop {
        let mut line = String::new();
        if errors.read_line(&mut line)? == 0 {
            return Err(io::Error::other("the browser exited before listening"));
        }
        if let Some(endpoint) = line.trim().strip_prefix(MARKER) {
            break endpoint.to_owned();
        }
        eprint!("{line}");
    };
    thread::spawn(move || {
        for line in errors.lines().map_while(Result::ok) {
            eprintln!("{line}");
        }
    });

    let (host, path) = endpoint
        .trim_start_matches("ws://")
        .split_once('/')
        .ok_or(io::ErrorKind::InvalidData)?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    eprintln!("{MARKER}ws://{}/{path}", listener.local_addr()?);
    let (server, _) = listener.accept()?;
    relay(server, TcpStream::connect(host)?, &log)?;
    stop(&mut child)
}

fn stop(child: &mut Child) -> io::Result<()> {
    child.kill()?;
    child.wait().map(|_| ())
}

fn relay(
    mut server: TcpStream,
    mut browser: TcpStream,
    log: &Arc<Mutex<std::fs::File>>,
) -> io::Result<()> {
    server.set_nodelay(true)?;
    browser.set_nodelay(true)?;
    let request = ws::read_http_head(&mut server)?.ok_or(io::ErrorKind::UnexpectedEof)?;
    browser.write_all(&request)?;
    let response = ws::read_http_head(&mut browser)?.ok_or(io::ErrorKind::UnexpectedEof)?;
    server.write_all(&response)?;

    let started = Instant::now();
    let commands = {
        let (from, to, log) = (server.try_clone()?, browser.try_clone()?, Arc::clone(log));
        thread::spawn(move || copy(from, to, true, started, &log))
    };
    let replies = copy(browser, server, false, started, log);
    let _ = commands.join();
    replies
}

fn copy(
    from: TcpStream,
    mut to: TcpStream,
    to_browser: bool,
    started: Instant,
    log: &Mutex<std::fs::File>,
) -> io::Result<()> {
    let mut reader = ws::Reader::new(BufReader::new(from), usize::MAX);
    let mut message = ws::Message::default();
    while reader.read(&mut message)? {
        if let Ok(mut log) = log.lock() {
            let text = &message.head;
            let (start, end) = if text.len() > 2 * LOGGED_BYTES {
                (&text[..LOGGED_BYTES], &text[text.len() - LOGGED_BYTES..])
            } else {
                (text.as_slice(), &[][..])
            };
            writeln!(
                log,
                "{:>9.3} {} {:>8} {}{}{}",
                started.elapsed().as_secs_f64() * 1000.0,
                if to_browser { "->" } else { "<-" },
                message.len,
                String::from_utf8_lossy(start).replace('\n', " "),
                if end.is_empty() { "" } else { " ~~~ " },
                String::from_utf8_lossy(end).replace('\n', " ")
            )?;
        }
        ws::write(&mut to, message.opcode, to_browser, &[&message.head])?;
    }
    to.shutdown(std::net::Shutdown::Write)
}
