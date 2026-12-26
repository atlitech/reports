//! Request bodies: their size and their pace.

use std::sync::Arc;

use axum::body::Body;
use bytes::Bytes;
use futures_util::future::poll_fn;
use http_body::Body as _;
use reports_core::problem::{CLIENT_CLOSED_REQUEST, Problem};
use tokio::time::Instant;

use crate::{connection::ConnectionState, settings::DataRate};

/// The largest buffer set aside for a body before it arrives.
const MAX_INITIAL_CAPACITY: u64 = 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReadError {
    TooLarge,
    TooSlow,
    /// The transfer encoding is broken.
    Malformed,
    Disconnected,
}

impl From<ReadError> for Problem {
    fn from(error: ReadError) -> Self {
        Self::new(match error {
            ReadError::TooLarge => 413,
            ReadError::TooSlow => 408,
            ReadError::Malformed => 400,
            ReadError::Disconnected => CLIENT_CLOSED_REQUEST,
        })
    }
}

/// A request body with everything that bounds it, so that nothing can read one without.
pub(crate) struct Upload {
    body: Body,
    limit: u64,
    rate: Option<DataRate>,
    connection: Arc<ConnectionState>,
}

impl Upload {
    /// Fails when the body's declared length is over `limit`.
    pub(crate) fn new(
        body: Body,
        limit: u64,
        rate: Option<DataRate>,
        connection: Arc<ConnectionState>,
    ) -> Result<Self, ReadError> {
        if body.size_hint().lower() > limit {
            return Err(ReadError::TooLarge);
        }
        Ok(Self {
            body,
            limit,
            rate,
            connection,
        })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.body.is_end_stream()
    }

    pub(crate) async fn whole(self) -> Result<Bytes, ReadError> {
        let bytes = read(self.body, self.limit, self.rate).await?;
        self.connection.body_read();
        Ok(bytes)
    }
}

/// Reads a whole body of at most `limit` bytes.
async fn read(mut body: Body, limit: u64, rate: Option<DataRate>) -> Result<Bytes, ReadError> {
    let started = Instant::now();
    let mut pace = rate.map(|rate| (rate, started + rate.grace_period));
    let hint = body.size_hint().lower().min(MAX_INITIAL_CAPACITY);
    let mut whole = Vec::new();
    let mut length = 0_u64;
    loop {
        let next = poll_fn(|cx| std::pin::Pin::new(&mut body).poll_frame(cx));
        let frame = match pace {
            None => next.await,
            Some((_, deadline)) => tokio::time::timeout_at(deadline, next)
                .await
                .map_err(|_| ReadError::TooSlow)?,
        };
        let Some(frame) = frame else {
            return Ok(whole.into());
        };
        let frame = frame.map_err(|error| classify(&error))?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        length += data.len() as u64;
        if length > limit {
            return Err(ReadError::TooLarge);
        }
        // Most bodies arrive in one piece, which needs no copy.
        if whole.is_empty() && body.is_end_stream() {
            return Ok(data);
        }
        if whole.is_empty() {
            whole.reserve(usize::try_from(hint).unwrap_or(0).max(data.len()));
        }
        whole.extend_from_slice(&data);
        if let Some((rate, deadline)) = &mut pace {
            #[expect(clippy::cast_precision_loss, reason = "a pace, not an account")]
            let allowed = length as f64 / rate.bytes_per_second;
            let allowed = std::time::Duration::from_secs_f64(allowed.min(1e9));
            *deadline = started + allowed.max(rate.grace_period);
        }
    }
}

fn classify(error: &axum::Error) -> ReadError {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(error) = source {
        if let Some(error) = error.downcast_ref::<hyper::Error>()
            && (error.is_incomplete_message() || error.is_closed() || error.is_canceled())
        {
            return ReadError::Disconnected;
        }
        if let Some(error) = error.downcast_ref::<std::io::Error>() {
            use std::io::ErrorKind::{
                BrokenPipe, ConnectionAborted, ConnectionReset, UnexpectedEof,
            };
            return match error.kind() {
                BrokenPipe | ConnectionAborted | ConnectionReset | UnexpectedEof => {
                    ReadError::Disconnected
                }
                _ => ReadError::Malformed,
            };
        }
        source = error.source();
    }
    ReadError::Malformed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bodies_in_pieces_are_joined_up_to_the_limit() {
        let body = |sizes: &[usize]| {
            let chunks: Vec<_> = sizes
                .iter()
                .map(|&size| Ok::<_, std::convert::Infallible>(Bytes::from(vec![b'x'; size])))
                .collect();
            Body::from_stream(futures_util::stream::iter(chunks))
        };
        assert_eq!(read(body(&[3, 4]), 7, None).await.unwrap().len(), 7);
        assert_eq!(read(body(&[3, 5]), 7, None).await, Err(ReadError::TooLarge));
        assert_eq!(read(Body::from("abc"), 3, None).await.unwrap(), "abc");
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_that_stalls_is_too_slow() {
        let body =
            Body::from_stream(futures_util::stream::pending::<Result<Bytes, std::io::Error>>());
        let rate = DataRate {
            bytes_per_second: 240.0,
            grace_period: std::time::Duration::from_secs(5),
        };
        let started = Instant::now();
        assert_eq!(read(body, 10, Some(rate)).await, Err(ReadError::TooSlow));
        assert_eq!(started.elapsed().as_secs(), 5);
    }
}
