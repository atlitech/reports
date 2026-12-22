//! A blocking HTTP/1.1 client that keeps one connection open and checks PDFs as they arrive.

use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

/// Longer than any deadline of the servers, so theirs is the one that fires.
const TIMEOUT: Duration = Duration::from_secs(120);
/// How much of the end of a body is kept to look for the PDF's trailer, as the load driver does.
const TAIL: usize = 1024;

pub(crate) struct Target {
    pub address: String,
    pub path: String,
}

impl Target {
    /// Parses `http://host:port/path`.
    pub(crate) fn parse(url: &str) -> Option<Self> {
        let (address, path) = url.strip_prefix("http://")?.split_once('/')?;
        Some(Self {
            address: address.to_owned(),
            path: format!("/{path}"),
        })
    }
}

/// A complete request: head and body.
pub(crate) fn request(target: &Target, body: &[u8]) -> Vec<u8> {
    let mut head = String::new();
    let _ = write!(
        head,
        "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        target.path,
        target.address,
        body.len()
    );
    let mut request = head.into_bytes();
    request.extend_from_slice(body);
    request
}

pub(crate) struct Connection {
    reader: BufReader<TcpStream>,
}

#[derive(Debug)]
pub(crate) struct Response {
    pub status: u16,
    pub first_byte: Duration,
    pub total: Duration,
    pub body: Body,
    pub reusable: bool,
}

/// What is kept of a response body.
#[derive(Debug, Default)]
pub(crate) struct Body {
    pub len: u64,
    head: Vec<u8>,
    tail: Vec<u8>,
}

impl Body {
    fn add(&mut self, bytes: &[u8]) {
        let missing = 512_usize.saturating_sub(self.head.len()).min(bytes.len());
        self.head.extend_from_slice(&bytes[..missing]);
        self.len += bytes.len() as u64;
        if bytes.len() >= TAIL {
            self.tail.clear();
            self.tail.extend_from_slice(&bytes[bytes.len() - TAIL..]);
        } else {
            self.tail.extend_from_slice(bytes);
            let extra = self.tail.len().saturating_sub(TAIL);
            self.tail.drain(..extra);
        }
    }

    /// Why this is not a complete PDF of `expected` bytes, if it is not.
    pub(crate) fn defect(&self, expected: Option<u64>) -> Option<&'static str> {
        if !self.head.starts_with(b"%PDF-") {
            Some("no_pdf_header")
        } else if !self.tail.windows(5).any(|window| window == b"%%EOF") {
            Some("no_pdf_trailer")
        } else if expected.is_some_and(|expected| expected != self.len) {
            Some("wrong_length")
        } else {
            None
        }
    }

    /// The start of the body, for an error message.
    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.head).into_owned()
    }
}

impl Connection {
    pub(crate) fn open(target: &Target) -> io::Result<Self> {
        let stream = TcpStream::connect(&target.address)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        Ok(Self {
            reader: BufReader::with_capacity(256 * 1024, stream),
        })
    }

    pub(crate) fn send(&mut self, request: &[u8]) -> io::Result<Response> {
        let started = Instant::now();
        self.reader.get_mut().write_all(request)?;
        self.reader.fill_buf()?;
        let first_byte = started.elapsed();

        let mut line = String::new();
        self.line(&mut line)?;
        let status = line
            .split(' ')
            .nth(1)
            .and_then(|status| status.parse().ok())
            .ok_or_else(|| invalid("status line"))?;
        let (mut length, mut chunked, mut reusable) = (None, false, true);
        loop {
            self.line(&mut line)?;
            let Some((name, value)) = line.split_once(':') else {
                break;
            };
            let value = value.trim();
            if name.eq_ignore_ascii_case("content-length") {
                length = Some(value.parse().map_err(|_| invalid("content length"))?);
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                chunked = value.eq_ignore_ascii_case("chunked");
            } else if name.eq_ignore_ascii_case("connection") {
                reusable = !value.eq_ignore_ascii_case("close");
            }
        }

        let mut body = Body::default();
        if chunked {
            loop {
                self.line(&mut line)?;
                let size = line.split(';').next().unwrap_or_default().trim();
                let size = u64::from_str_radix(size, 16).map_err(|_| invalid("chunk size"))?;
                if size == 0 {
                    // The trailer section: nothing but its blank line is expected.
                    while !line.is_empty() {
                        self.line(&mut line)?;
                    }
                    break;
                }
                self.copy(size, &mut body)?;
                self.line(&mut line)?;
            }
        } else if let Some(length) = length {
            self.copy(length, &mut body)?;
        } else {
            return Err(invalid("a response without a length"));
        }
        Ok(Response {
            status,
            first_byte,
            total: started.elapsed(),
            body,
            reusable,
        })
    }

    fn line(&mut self, line: &mut String) -> io::Result<()> {
        line.clear();
        if (&mut self.reader).take(16 * 1024).read_line(line)? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        line.truncate(line.trim_end().len());
        Ok(())
    }

    fn copy(&mut self, mut left: u64, body: &mut Body) -> io::Result<()> {
        while left > 0 {
            let buffer = self.reader.fill_buf()?;
            if buffer.is_empty() {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            let taken = usize::try_from(left)
                .unwrap_or(usize::MAX)
                .min(buffer.len());
            body.add(&buffer[..taken]);
            self.reader.consume(taken);
            left -= taken as u64;
        }
        Ok(())
    }
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("unreadable {what}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    /// Answers every request on one connection with `response`.
    fn serve(response: &'static [u8]) -> Target {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0; 1024];
            while stream.read(&mut buffer).unwrap_or(0) > 0 {
                stream.write_all(response).unwrap();
            }
        });
        Target {
            address,
            path: "/convert".to_owned(),
        }
    }

    #[test]
    fn parses_urls() {
        let target = Target::parse("http://server:8080/convert").unwrap();
        assert_eq!(
            (target.address.as_str(), target.path.as_str()),
            ("server:8080", "/convert")
        );
        assert!(Target::parse("server:8080").is_none());
    }

    #[test]
    fn reads_chunked_and_sized_bodies_on_one_connection() {
        for response in [
            &b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n6\r\n%PDF-1\r\n7;x=y\r\n.4%%EOF\r\n0\r\n\r\n"[..],
            b"HTTP/1.1 200 OK\r\ncontent-length: 13\r\n\r\n%PDF-1.4%%EOF",
        ] {
            let target = serve(response);
            let mut connection = Connection::open(&target).unwrap();
            for _ in 0..3 {
                let response = connection.send(&request(&target, b"{}")).unwrap();
                assert_eq!((response.status, response.body.len), (200, 13));
                assert_eq!(response.body.defect(Some(13)), None);
                assert_eq!(response.body.defect(Some(14)), Some("wrong_length"));
                assert!(response.reusable);
            }
        }
    }

    #[test]
    fn a_body_cut_short_is_an_error() {
        let target = serve(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n6\r\n%PDF-1\r\nzz\r\n");
        let mut connection = Connection::open(&target).unwrap();
        assert!(connection.send(&request(&target, b"{}")).is_err());
    }

    #[test]
    fn finds_defects() {
        let body = |parts: &[&[u8]]| {
            let mut body = Body::default();
            for part in parts {
                body.add(part);
            }
            body
        };
        assert_eq!(body(&[b"<html>"]).defect(None), Some("no_pdf_header"));
        assert_eq!(
            body(&[b"%PDF-", &[0; 5000]]).defect(None),
            Some("no_pdf_trailer")
        );
        assert_eq!(
            body(&[b"%PDF-", &[0; 5000], b"%%E", b"OF\n"]).defect(Some(5011)),
            None
        );
    }
}
