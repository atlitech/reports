//! A server whose latency is known, to check the generator against.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread;
use std::time::Duration;

/// Answers every request, `wait` after reading it, with a body of `bytes` bytes that passes for a PDF.
pub(crate) fn serve(listener: &TcpListener, wait: Duration, bytes: usize) {
    let mut body = b"%PDF-1.4".to_vec();
    body.resize(bytes.max(13) - 5, b' ');
    body.extend(b"%%EOF");
    let mut response =
        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
    response.extend(body);
    for stream in listener.incoming().flatten() {
        let response = response.clone();
        // The client closing its connection ends the thread; nothing else is of interest here.
        thread::spawn(move || answer(stream, wait, &response));
    }
}

fn answer(stream: TcpStream, wait: Duration, response: &[u8]) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let mut reader = BufReader::new(stream);
    loop {
        let mut length = 0;
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                return Ok(());
            }
            if line.trim().is_empty() {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse().map_err(io::Error::other)?;
            }
        }
        io::copy(&mut (&mut reader).take(length), &mut io::sink())?;
        thread::sleep(wait);
        reader.get_mut().write_all(response)?;
    }
}
