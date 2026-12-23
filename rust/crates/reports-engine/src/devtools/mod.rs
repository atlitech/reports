//! The `DevTools` protocol over one WebSocket or pipe.

mod connection;
pub(crate) mod json;
mod message;
mod pipe;
mod session;

#[cfg(test)]
pub(crate) use connection::MAX_MESSAGE_SIZE;
pub(crate) use connection::{Connection, Reply};
pub(crate) use message::Message;
pub(crate) use session::Session;
