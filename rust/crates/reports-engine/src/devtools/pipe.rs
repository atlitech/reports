//! Chromium's `--remote-debugging-pipe`: each message is JSON text followed by a zero byte, which JSON
//! text never contains.

use std::io;

use bytes::{Buf as _, Bytes, BytesMut};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::unix::{OwnedReadHalf, OwnedWriteHalf},
};

/// The least room to offer a read. Chromium writes at most as much at once.
const READ_SIZE: usize = 64 * 1024;

/// The longest buffer to keep. A piece of a PDF takes 1.4 MB; the memory for anything longer is given back.
const KEPT_SIZE: usize = 2 * 1024 * 1024;

/// Up to this length a message is copied out of the buffer. Whoever waits for it would otherwise hold on to
/// all of the buffer, and the next read would need another one.
const SMALL_SIZE: usize = 4 * 1024;

/// How much is kept of each end of a message that is too long.
const END_SIZE: usize = 4 * 1024;

pub(super) struct PipeReader {
    stream: OwnedReadHalf,
    /// The bytes received and not returned yet.
    buffer: BytesMut,
    /// How many of them are known to hold no terminator.
    scanned: usize,
    /// The room the last message took that needed more than one read. The next one is probably as long:
    /// most are pieces of a PDF. Reserving it at once saves growing the buffer and copying it.
    expected: usize,
    max_message_size: usize,
}

/// What the pipe carried.
#[derive(Debug)]
pub(super) enum Received {
    /// A slice of what was received, unless it is small.
    Message(Bytes),
    TooLong(Ends),
}

/// The ends of a message that was longer than allowed and not stored.
#[derive(Debug)]
pub(super) struct Ends {
    pub(super) head: Bytes,
    pub(super) tail: BytesMut,
    pub(super) length: usize,
}

impl PipeReader {
    pub(super) fn new(stream: OwnedReadHalf, max_message_size: usize) -> Self {
        Self {
            stream,
            buffer: BytesMut::new(),
            scanned: 0,
            expected: 0,
            max_message_size,
        }
    }

    /// The next message. `None` at the end of the stream.
    pub(super) async fn next(&mut self) -> io::Result<Option<Received>> {
        loop {
            if let Some(length) = self.find_end() {
                if length <= SMALL_SIZE {
                    let message = Bytes::copy_from_slice(&self.buffer[..length]);
                    self.buffer.advance(length + 1);
                    return Ok(Some(Received::Message(message)));
                }
                let mut message = self.take(length);
                if length > self.max_message_size {
                    let tail = BytesMut::from(&message[length - END_SIZE..]);
                    message.truncate(END_SIZE);
                    let head = Bytes::copy_from_slice(&message);
                    self.start_afresh();
                    return Ok(Some(Received::TooLong(Ends { head, tail, length })));
                }
                if length > KEPT_SIZE {
                    self.start_afresh();
                } else if length > READ_SIZE {
                    // With the terminator, and with room for one more read until the last byte is there.
                    self.expected = length + 1 + READ_SIZE;
                }
                return Ok(Some(Received::Message(message.freeze())));
            }
            if self.scanned > self.max_message_size {
                return self.skip().await;
            }
            let known = match self.scanned {
                0 => 0,
                received => self.expected.saturating_sub(received),
            };
            // Doubling keeps the copying of a large message in proportion to its size.
            let allowed = self.max_message_size - self.scanned + READ_SIZE;
            if !self.receive(known, self.scanned.min(allowed)).await? {
                return Ok(None);
            }
        }
    }

    /// Reads the rest of a message that is too long, keeping only its ends.
    async fn skip(&mut self) -> io::Result<Option<Received>> {
        let head = Bytes::copy_from_slice(&self.buffer[..END_SIZE]);
        let mut length = self.scanned - END_SIZE;
        // What is stored so far goes, and its memory with it.
        self.buffer = BytesMut::from(&self.buffer[length..]);
        self.scanned = END_SIZE;
        loop {
            if let Some(rest) = self.find_end() {
                let mut message = self.take(rest);
                length += rest;
                let tail = message.split_off(message.len() - END_SIZE);
                return Ok(Some(Received::TooLong(Ends { head, tail, length })));
            }
            let excess = self.scanned - END_SIZE;
            self.buffer.advance(excess);
            self.scanned -= excess;
            length += excess;
            if !self.receive(0, 0).await? {
                return Ok(None);
            }
        }
    }

    /// The length of the message that ends in the buffer, if one does. Otherwise all of the buffer is scanned.
    fn find_end(&mut self) -> Option<usize> {
        let Some(length) = memchr::memchr(0, &self.buffer[self.scanned..]) else {
            self.scanned = self.buffer.len();
            return None;
        };
        Some(std::mem::take(&mut self.scanned) + length)
    }

    /// Takes a message of this length and its terminator out of the buffer.
    fn take(&mut self, length: usize) -> BytesMut {
        let mut message = self.buffer.split_to(length + 1);
        message.truncate(length);
        message
    }

    /// Lets go of the buffer's memory. What it holds of the next message is copied.
    fn start_afresh(&mut self) {
        self.buffer = BytesMut::from(&self.buffer[..]);
    }

    /// Reads once. Makes sure of room for `known` bytes, or else for one read, and then grows the buffer by
    /// at least `growth`. `false` at the end of the stream.
    async fn receive(&mut self, known: usize, growth: usize) -> io::Result<bool> {
        let free = self.buffer.capacity() - self.buffer.len();
        if known >= READ_SIZE && free < known {
            self.buffer.reserve(known);
        } else if free < READ_SIZE {
            self.buffer.reserve(growth.max(READ_SIZE));
        }
        Ok(self.stream.read_buf(&mut self.buffer).await? > 0)
    }
}

pub(super) async fn write(stream: &mut OwnedWriteHalf, mut json: Vec<u8>) -> io::Result<()> {
    json.push(0);
    stream.write_all(&json).await
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::net::UnixStream;

    use super::*;

    const LIMIT: usize = 1024 * 1024;

    fn message(received: io::Result<Option<Received>>) -> Bytes {
        match received.unwrap().unwrap() {
            Received::Message(message) => message,
            Received::TooLong(ends) => panic!("{} bytes were too long", ends.length),
        }
    }

    #[tokio::test]
    async fn a_message_that_is_too_long_is_skipped_without_being_stored() {
        for length in [LIMIT + 1, LIMIT + READ_SIZE, 32 * LIMIT, 32 * LIMIT + 4095] {
            let (ours, mut theirs) = UnixStream::pair().unwrap();
            let mut reader = PipeReader::new(ours.into_split().0, LIMIT);
            let write = async {
                let mut long = vec![b'x'; length];
                long[..5].copy_from_slice(b"start");
                long[length - 3..].copy_from_slice(b"end");
                long.push(0);
                theirs.write_all(&vec![b'a'; LIMIT]).await.unwrap();
                theirs.write_all(b"\0").await.unwrap();
                theirs.write_all(&long).await.unwrap();
                theirs.write_all(b"next\0").await.unwrap();
            };
            let read = async {
                assert_eq!(message(reader.next().await).len(), LIMIT);
                let Received::TooLong(ends) = reader.next().await.unwrap().unwrap() else {
                    panic!("a message of {length} bytes was stored");
                };
                assert_eq!(ends.length, length);
                assert_eq!((ends.head.len(), ends.tail.len()), (END_SIZE, END_SIZE));
                assert!(ends.head.starts_with(b"start") && ends.tail.ends_with(b"xend"));
                assert!(reader.buffer.capacity() < 4 * READ_SIZE);
                assert_eq!(message(reader.next().await), "next");
            };
            tokio::join!(write, read);
        }
    }

    #[tokio::test]
    async fn room_for_a_long_message_is_made_at_once() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let mut reader = PipeReader::new(ours.into_split().0, 8 * LIMIT);
        let long = vec![b'x'; LIMIT];
        // The first has to grow the buffer step by step, the second finds its size known.
        for known in [false, true] {
            let (start, rest) = long.split_at(4 * READ_SIZE);
            let read = tokio::time::timeout(Duration::from_millis(200), reader.next());
            let (written, more) = tokio::join!(theirs.write_all(start), read);
            written.unwrap();
            assert!(more.is_err() && reader.scanned == start.len());
            assert_eq!(reader.buffer.capacity() >= LIMIT, known);
            let write = async {
                theirs.write_all(rest).await.unwrap();
                theirs.write_all(b"\0").await.unwrap();
            };
            let read = async { assert_eq!(message(reader.next().await), long) };
            tokio::join!(write, read);
        }

        // One that is longer than any piece of a PDF leaves nothing behind.
        let longer = [vec![b'x'; 5 * LIMIT], b"\0next\0".to_vec()].concat();
        let write = async { theirs.write_all(&longer).await.unwrap() };
        let read = async {
            assert_eq!(message(reader.next().await).len(), 5 * LIMIT);
            assert!(reader.buffer.capacity() <= READ_SIZE);
            assert_eq!(message(reader.next().await), "next");
        };
        tokio::join!(write, read);
    }
}
