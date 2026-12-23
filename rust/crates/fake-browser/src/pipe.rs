//! The framing of `--remote-debugging-pipe`: JSON text and a zero byte. As cheap as `ws`, for the same
//! reason.

use crate::ws::{Message, TAIL, TEXT};
use std::io::{self, BufRead, IoSlice, Write};

/// Chromium's `kWritePacketSize`: it writes a message in pieces of at most this size, and then its
/// terminator by itself. The server wakes up as often as it would for Chromium.
const PACKET: usize = 64 * 1024;

/// Reads the next message and keeps at most `head_limit` leading bytes of it. `false` at the end of the
/// stream.
pub fn read(
    reader: &mut impl BufRead,
    head_limit: usize,
    message: &mut Message,
) -> io::Result<bool> {
    message.head.clear();
    message.tail.clear();
    message.len = 0;
    message.opcode = TEXT;
    let tail_limit = usize::try_from(TAIL).unwrap_or(usize::MAX);
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return if message.len == 0 {
                Ok(false)
            } else {
                Err(io::ErrorKind::UnexpectedEof.into())
            };
        }
        let end = memchr::memchr(0, available);
        let piece = &available[..end.unwrap_or(available.len())];
        message.len += piece.len() as u64;
        let (head, rest) = piece.split_at(piece.len().min(head_limit - message.head.len()));
        message.head.extend_from_slice(head);
        message
            .tail
            .extend_from_slice(&rest[rest.len().saturating_sub(tail_limit)..]);
        let surplus = message.tail.len().saturating_sub(tail_limit);
        message.tail.drain(..surplus);
        let used = piece.len() + usize::from(end.is_some());
        reader.consume(used);
        if end.is_some() {
            return Ok(true);
        }
    }
}

/// Writes one message made of `parts`, as Chromium does.
pub fn write(writer: &mut impl Write, parts: &[&[u8]]) -> io::Result<()> {
    let mut parts = parts.iter().copied().filter(|part| !part.is_empty());
    let mut current = parts.next().unwrap_or_default();
    while !current.is_empty() {
        // One packet, which can end one part and hold others.
        let mut packet = Vec::with_capacity(3);
        let mut room = PACKET;
        while room > 0 && !current.is_empty() {
            let (taken, rest) = current.split_at(current.len().min(room));
            packet.push(IoSlice::new(taken));
            room -= taken.len();
            current = if rest.is_empty() {
                parts.next().unwrap_or_default()
            } else {
                rest
            };
        }
        let mut left = PACKET - room;
        let mut slices = packet.as_mut_slice();
        while left > 0 {
            let written = writer.write_vectored(slices)?;
            if written == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            left -= written;
            IoSlice::advance_slices(&mut slices, written);
        }
    }
    writer.write_all(&[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_survive_any_split() {
        let large = "y".repeat(3 * PACKET);
        let mut stream = Vec::new();
        write(&mut stream, &[b"{\"id\":1}"]).unwrap();
        write(&mut stream, &[b"start", b"", large.as_bytes(), b"end"]).unwrap();
        for capacity in [1, 7, 4096, stream.len()] {
            let mut reader = io::BufReader::with_capacity(capacity, stream.as_slice());
            let mut message = Message::default();
            assert!(read(&mut reader, 16, &mut message).unwrap());
            assert_eq!(
                (message.head.as_slice(), message.tail.len()),
                (&b"{\"id\":1}"[..], 0)
            );
            assert!(read(&mut reader, 16, &mut message).unwrap());
            assert_eq!(message.len, 5 + large.len() as u64 + 3);
            assert_eq!(message.head, b"startyyyyyyyyyyy");
            assert_eq!(message.tail.len() as u64, TAIL);
            assert!(message.tail.ends_with(b"yyend"));
            assert!(!read(&mut reader, 16, &mut message).unwrap());
        }
    }
}
