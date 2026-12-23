//! Chromium's `--remote-debugging-pipe`: each message is JSON text followed by a zero byte, which JSON
//! text never contains.

use std::io;

use bytes::{Bytes, BytesMut};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::unix::{OwnedReadHalf, OwnedWriteHalf},
};

/// The least room to offer a read. Chromium writes at most as much at once.
const READ_SIZE: usize = 64 * 1024;

pub(super) struct PipeReader {
    stream: OwnedReadHalf,
    /// The bytes received and not returned yet.
    buffer: BytesMut,
    /// How many of them are known to hold no terminator.
    scanned: usize,
    max_message_size: usize,
}

impl PipeReader {
    pub(super) fn new(stream: OwnedReadHalf, max_message_size: usize) -> Self {
        Self {
            stream,
            buffer: BytesMut::new(),
            scanned: 0,
            max_message_size,
        }
    }

    /// The next message, a slice of what was received. `None` at the end of the stream.
    pub(super) async fn next(&mut self) -> io::Result<Option<Bytes>> {
        loop {
            if let Some(length) = memchr::memchr(0, &self.buffer[self.scanned..]) {
                let mut message = self.buffer.split_to(self.scanned + length + 1);
                message.truncate(message.len() - 1);
                self.scanned = 0;
                return Ok(Some(message.freeze()));
            }
            self.scanned = self.buffer.len();
            if self.scanned > self.max_message_size {
                return Err(io::Error::other("the message is too long"));
            }
            if self.buffer.capacity() - self.scanned < READ_SIZE {
                // Doubling keeps the copying of a large message in proportion to its size.
                self.buffer.reserve(self.scanned.max(READ_SIZE));
            }
            if self.stream.read_buf(&mut self.buffer).await? == 0 {
                return Ok(None);
            }
        }
    }
}

pub(super) async fn write(stream: &mut OwnedWriteHalf, mut json: Vec<u8>) -> io::Result<()> {
    json.push(0);
    stream.write_all(&json).await
}
