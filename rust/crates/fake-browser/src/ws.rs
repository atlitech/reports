//! The little of RFC 6455 a loopback `DevTools` endpoint needs, over blocking streams.
//!
//! Hand-written rather than taken from a WebSocket crate because the stub must stay far cheaper than
//! the servers it serves: a 1.6 MB document is read and dropped without being unmasked, and a PDF
//! chunk is written from a buffer encoded once at start-up.

use base64::Engine as _;
use sha1::{Digest as _, Sha1};
use std::io::{self, IoSlice, Read, Write};

pub const TEXT: u8 = 1;
pub const CLOSE: u8 = 8;
pub const PING: u8 = 9;
pub const PONG: u8 = 10;

/// The bytes kept from the end of a message whose head was cut.
pub(crate) const TAIL: u64 = 512;
const MAX_HANDSHAKE: usize = 16 * 1024;

/// Reads an HTTP message head, up to and including its blank line. `None` when the peer closed the
/// connection without sending one.
pub fn read_http_head(reader: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut head = Vec::with_capacity(1024);
    let mut byte = [0; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() == MAX_HANDSHAKE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "handshake too long",
            ));
        }
        if reader.read(&mut byte)? == 0 {
            return if head.is_empty() {
                Ok(None)
            } else {
                Err(io::ErrorKind::UnexpectedEof.into())
            };
        }
        head.push(byte[0]);
    }
    Ok(Some(head))
}

/// The response that accepts the upgrade in `request`, or `None` when it is not a WebSocket request.
pub fn accept(request: &[u8]) -> Option<Vec<u8>> {
    let request = std::str::from_utf8(request).ok()?;
    let key = request.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("sec-websocket-key")
            .then(|| value.trim())
    })?;
    let mut hash = Sha1::new();
    hash.update(key.as_bytes());
    hash.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    let accept = base64::engine::general_purpose::STANDARD.encode(hash.finalize());
    Some(
        format!(
            "HTTP/1.1 101 WebSocket Protocol Handshake\r\nUpgrade: WebSocket\r\n\
             Connection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        )
        .into_bytes(),
    )
}

/// One message: its opcode, its first bytes, and, when those are not all of it, its last bytes.
#[derive(Debug, Default)]
pub struct Message {
    pub opcode: u8,
    pub len: u64,
    pub head: Vec<u8>,
    pub tail: Vec<u8>,
}

/// Reads messages and keeps at most `head_limit` leading bytes of each.
pub struct Reader<R> {
    inner: R,
    head_limit: usize,
    scratch: Vec<u8>,
}

impl<R: Read> Reader<R> {
    pub fn new(inner: R, head_limit: usize) -> Self {
        Self {
            inner,
            head_limit,
            scratch: vec![0; 256 * 1024],
        }
    }

    /// Reads the next message into `message`, reusing its buffers. `false` at the end of the stream.
    pub fn read(&mut self, message: &mut Message) -> io::Result<bool> {
        message.head.clear();
        message.tail.clear();
        message.len = 0;
        message.opcode = 0;
        loop {
            let mut start = [0; 2];
            if self.inner.read(&mut start[..1])? == 0 {
                return Ok(false);
            }
            self.inner.read_exact(&mut start[1..])?;
            let fin = start[0] & 0x80 != 0;
            let opcode = start[0] & 0x0f;
            let len = match start[1] & 0x7f {
                126 => {
                    let mut bytes = [0; 2];
                    self.inner.read_exact(&mut bytes)?;
                    u64::from(u16::from_be_bytes(bytes))
                }
                127 => {
                    let mut bytes = [0; 8];
                    self.inner.read_exact(&mut bytes)?;
                    u64::from_be_bytes(bytes)
                }
                len => u64::from(len),
            };
            let mut mask = [0; 4];
            if start[1] & 0x80 != 0 {
                self.inner.read_exact(&mut mask)?;
            }

            // A control frame may arrive between the fragments of a message. Only a ping matters
            // there, and no DevTools client sends one, so report it as the message.
            if opcode != 0 {
                message.opcode = opcode;
            }
            self.read_payload(message, len, mask, fin)?;
            message.len += len;
            if fin {
                return Ok(true);
            }
        }
    }

    fn read_payload(
        &mut self,
        message: &mut Message,
        len: u64,
        mask: [u8; 4],
        last: bool,
    ) -> io::Result<()> {
        let room = self.head_limit - message.head.len();
        let kept = usize::try_from(len).unwrap_or(usize::MAX).min(room);
        let start = message.head.len();
        message.head.resize(start + kept, 0);
        self.inner.read_exact(&mut message.head[start..])?;
        unmask(&mut message.head[start..], mask, 0);

        let mut position = kept as u64;
        let tail_start = if last {
            len.saturating_sub(TAIL).max(position)
        } else {
            len
        };
        while position < tail_start {
            let step = usize::try_from(tail_start - position)
                .unwrap_or(usize::MAX)
                .min(self.scratch.len());
            let read = self.inner.read(&mut self.scratch[..step])?;
            if read == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            position += read as u64;
        }
        if position < len {
            message
                .tail
                .resize(usize::try_from(len - position).unwrap_or(usize::MAX), 0);
            self.inner.read_exact(&mut message.tail)?;
            unmask(&mut message.tail, mask, position);
        }
        Ok(())
    }
}

fn unmask(bytes: &mut [u8], mask: [u8; 4], offset: u64) {
    if mask == [0; 4] {
        return;
    }
    let start = usize::try_from(offset % 4).unwrap_or_default();
    for (byte, mask) in bytes.iter_mut().zip(mask.iter().cycle().skip(start)) {
        *byte ^= mask;
    }
}

/// Writes one unfragmented frame whose payload is `parts`, in as few system calls as the socket allows.
/// `masked` marks it as sent by a client; the mask is zero, which leaves the payload as it is.
pub fn write(writer: &mut impl Write, opcode: u8, masked: bool, parts: &[&[u8]]) -> io::Result<()> {
    let len: usize = parts.iter().map(|part| part.len()).sum();
    let mut header = [0; 14];
    header[0] = 0x80 | opcode;
    let mask_bit = if masked { 0x80 } else { 0 };
    let mut size = if len < 126 {
        header[1] = mask_bit | u8::try_from(len).unwrap_or_default();
        2
    } else if let Ok(len) = u16::try_from(len) {
        header[1] = mask_bit | 0x7e;
        header[2..4].copy_from_slice(&len.to_be_bytes());
        4
    } else {
        header[1] = mask_bit | 0x7f;
        header[2..10].copy_from_slice(&(len as u64).to_be_bytes());
        10
    };
    if masked {
        size += 4;
    }

    let mut slices = Vec::with_capacity(parts.len() + 1);
    slices.push(IoSlice::new(&header[..size]));
    slices.extend(parts.iter().map(|part| IoSlice::new(part)));
    let mut rest = slices.as_mut_slice();
    let mut left = size + len;
    while left > 0 {
        let written = writer.write_vectored(rest)?;
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        left -= written;
        IoSlice::advance_slices(&mut rest, written);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn masked(opcode: u8, fin: bool, mask: [u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![if fin { 0x80 | opcode } else { opcode }];
        if payload.len() < 126 {
            frame.push(0x80 | u8::try_from(payload.len()).unwrap());
        } else {
            frame.push(0x80 | 127);
            frame.extend((payload.len() as u64).to_be_bytes());
        }
        frame.extend(mask);
        let start = frame.len();
        frame.extend(payload);
        unmask(&mut frame[start..], mask, 0);
        frame
    }

    #[test]
    fn accepts_the_key_of_the_rfc_example() {
        let response =
            accept(b"GET / HTTP/1.1\r\nsec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n")
                .unwrap();
        let response = String::from_utf8(response).unwrap();
        assert!(response.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n"));
        assert!(accept(b"GET /json/version HTTP/1.1\r\n\r\n").is_none());
    }

    #[test]
    fn keeps_the_head_and_the_tail_of_a_long_message() {
        let payload: Vec<u8> = (0..600_003_u32).map(|n| (n % 251) as u8).collect();
        let mut bytes = masked(TEXT, true, [1, 2, 3, 4], &payload);
        bytes.extend(masked(TEXT, true, [9, 8, 7, 6], b"next"));
        let mut reader = Reader::new(bytes.as_slice(), 1000);
        let mut message = Message::default();
        assert!(reader.read(&mut message).unwrap());
        assert_eq!(message.len, 600_003);
        assert_eq!(message.head, payload[..1000]);
        assert_eq!(message.tail, payload[payload.len() - 512..]);
        assert!(reader.read(&mut message).unwrap());
        assert_eq!(message.head, b"next");
        assert_eq!(message.tail, [] as [u8; 0]);
        assert!(!reader.read(&mut message).unwrap());
    }

    #[test]
    fn joins_fragments() {
        let mut bytes = masked(TEXT, false, [1, 2, 3, 4], b"one ");
        bytes.extend(masked(0, true, [5, 6, 7, 8], b"two"));
        let mut message = Message::default();
        assert!(
            Reader::new(bytes.as_slice(), 100)
                .read(&mut message)
                .unwrap()
        );
        assert_eq!(
            (message.opcode, message.head.as_slice()),
            (TEXT, &b"one two"[..])
        );
    }

    #[test]
    fn writes_what_it_reads() {
        for (len, masked) in [(5, false), (200, true), (70_000, false)] {
            let payload = vec![b'x'; len];
            let mut bytes = Vec::new();
            write(&mut bytes, TEXT, masked, &[&payload[..3], &payload[3..]]).unwrap();
            let mut message = Message::default();
            assert!(
                Reader::new(bytes.as_slice(), usize::MAX)
                    .read(&mut message)
                    .unwrap()
            );
            assert_eq!(message.head, payload);
        }
    }
}
