use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Instant,
};

use reports_core::TimeSpan;
use tokio::sync::oneshot;

use crate::{ConcurrencyOptions, error::EngineError, format::seconds, telemetry::Metrics};

/// Bounds how many conversions run at once and queues the rest in arrival order.
///
/// A released slot passes straight to the oldest waiter, so arrivals cannot overtake the queue.
#[derive(Debug)]
pub(crate) struct Limiter {
    max_concurrent: usize,
    max_queue_length: usize,
    queue_timeout: TimeSpan,
    metrics: Arc<Metrics>,
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    active: usize,
    peak_active: usize,
    queue: VecDeque<Waiter>,
    last_waiter: u64,
}

#[derive(Debug)]
struct Waiter {
    id: u64,
    enqueued: Instant,
    turn: oneshot::Sender<()>,
}

/// What asking for a slot led to.
#[derive(Debug)]
pub(crate) enum Admission {
    Granted(Permit),
    Queued(Waiting),
}

impl Limiter {
    pub(crate) fn new(options: &ConcurrencyOptions, metrics: Arc<Metrics>) -> Arc<Self> {
        // Validation rejects negative values.
        let count = |value: i32| usize::try_from(value).unwrap_or(0);
        Arc::new(Self {
            max_concurrent: count(options.max_concurrent_conversions),
            max_queue_length: count(options.max_queue_length),
            queue_timeout: options.queue_timeout,
            metrics,
            state: Mutex::default(),
        })
    }

    /// Takes a slot, or a place in the queue. Fails when the queue is full.
    pub(crate) fn admit(self: &Arc<Self>) -> Result<Admission, EngineError> {
        let mut state = self.lock();
        if state.active < self.max_concurrent && state.queue.is_empty() {
            state.active += 1;
            state.peak_active = state.peak_active.max(state.active);
            self.metrics.slot_taken();
            return Ok(Admission::Granted(Permit(Arc::clone(self))));
        }
        if state.queue.len() >= self.max_queue_length {
            self.metrics.rejected("queue_full");
            return Err(EngineError::Busy(format!(
                "The engine is busy: {} conversions are running and {} are waiting, the most allowed.",
                state.active,
                state.queue.len()
            )));
        }

        let (turn, granted) = oneshot::channel();
        state.last_waiter += 1;
        let id = state.last_waiter;
        state.queue.push_back(Waiter {
            id,
            enqueued: Instant::now(),
            turn,
        });
        self.metrics.enqueued();
        Ok(Admission::Queued(Waiting {
            limiter: Some(Arc::clone(self)),
            id,
            granted,
        }))
    }

    fn release(&self) {
        let mut state = self.lock();
        if let Some(waiter) = state.queue.pop_front() {
            self.metrics.dequeued(waiter.enqueued.elapsed());
            // A waiter that is being dropped has not left the queue yet, and will find it has the
            // slot when it tries to.
            let _ = waiter.turn.send(());
        } else {
            state.active -= 1;
            self.metrics.slot_released();
        }
    }

    /// Whether the waiter was still queued. If not, it holds a slot.
    fn leave_queue(&self, id: u64) -> bool {
        let mut state = self.lock();
        let Some(index) = state.queue.iter().position(|waiter| waiter.id == id) else {
            return false;
        };
        if let Some(waiter) = state.queue.remove(index) {
            self.metrics.dequeued(waiter.enqueued.elapsed());
        }
        true
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
impl Limiter {
    pub(crate) fn active(&self) -> usize {
        self.lock().active
    }

    pub(crate) fn queued(&self) -> usize {
        self.lock().queue.len()
    }

    pub(crate) fn peak_active(&self) -> usize {
        self.lock().peak_active
    }
}

/// A held slot; dropping it releases it.
#[derive(Debug)]
pub(crate) struct Permit(Arc<Limiter>);

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// A place in the queue; dropping it leaves the queue, or gives back the slot it was just handed.
#[derive(Debug)]
pub(crate) struct Waiting {
    /// `None` once the wait has ended.
    limiter: Option<Arc<Limiter>>,
    id: u64,
    granted: oneshot::Receiver<()>,
}

impl Waiting {
    pub(crate) async fn turn(mut self) -> Result<Permit, EngineError> {
        let timeout = self
            .limiter
            .as_ref()
            .map_or(TimeSpan::ZERO, |limiter| limiter.queue_timeout);
        let in_time = match timeout.limit() {
            Some(limit) => tokio::time::timeout(limit, &mut self.granted).await.is_ok(),
            None => (&mut self.granted).await.is_ok(),
        };
        let limiter = self
            .limiter
            .take()
            .ok_or_else(|| EngineError::Unexpected("the wait had already ended".to_owned()))?;
        // A slot handed over just as the wait timed out is kept: the conversion got its turn.
        if !in_time && limiter.leave_queue(self.id) {
            limiter.metrics.rejected("queue_timeout");
            return Err(EngineError::Busy(format!(
                "The engine is busy: the conversion waited {}s for a turn.",
                seconds(timeout)
            )));
        }
        Ok(Permit(limiter))
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        if let Some(limiter) = self.limiter.take()
            && !limiter.leave_queue(self.id)
        {
            limiter.release();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn limiter(max_concurrent: i32, max_queue: i32, queue_timeout: TimeSpan) -> Arc<Limiter> {
        Limiter::new(
            &ConcurrencyOptions {
                max_concurrent_conversions: max_concurrent,
                max_queue_length: max_queue,
                queue_timeout,
            },
            Arc::new(Metrics::global()),
        )
    }

    const LONG: TimeSpan = TimeSpan::from_secs(30);

    fn granted(limiter: &Arc<Limiter>) -> Permit {
        match limiter.admit() {
            Ok(Admission::Granted(permit)) => permit,
            other => panic!("expected a slot, got {other:?}"),
        }
    }

    fn queued(limiter: &Arc<Limiter>) -> Waiting {
        match limiter.admit() {
            Ok(Admission::Queued(waiting)) => waiting,
            other => panic!("expected a place in the queue, got {other:?}"),
        }
    }

    fn busy(limiter: &Arc<Limiter>) -> String {
        match limiter.admit() {
            Err(EngineError::Busy(message)) => message,
            other => panic!("expected a busy engine, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn slots_are_granted_up_to_the_limit() {
        let limiter = limiter(2, 10, LONG);
        let first = granted(&limiter);
        let _second = granted(&limiter);
        let third = queued(&limiter);
        assert_eq!((limiter.active(), limiter.queued()), (2, 1));

        drop(first);
        let _third = third.turn().await.unwrap();
        assert_eq!((limiter.active(), limiter.queued()), (2, 0));
        assert_eq!(limiter.peak_active(), 2);
    }

    #[tokio::test]
    async fn waiters_get_their_turn_in_arrival_order() {
        let limiter = limiter(1, 10, LONG);
        let held = granted(&limiter);
        let order = Arc::new(Mutex::new(Vec::new()));
        let waiters: Vec<_> = (0..5)
            .map(|index| {
                let (waiting, order) = (queued(&limiter), Arc::clone(&order));
                tokio::spawn(async move {
                    let _permit = waiting.turn().await.unwrap();
                    order.lock().unwrap().push(index);
                })
            })
            .collect();

        drop(held);
        for waiter in waiters {
            waiter.await.unwrap();
        }
        assert_eq!(*order.lock().unwrap(), [0, 1, 2, 3, 4]);
        assert_eq!(limiter.active(), 0);
    }

    #[tokio::test]
    async fn an_arrival_cannot_overtake_the_queue() {
        let limiter = limiter(1, 10, LONG);
        let held = granted(&limiter);
        let first = queued(&limiter);
        drop(held);
        // The slot already belongs to the waiter, although it has not run yet.
        let _late = queued(&limiter);
        assert_eq!((limiter.active(), limiter.queued()), (1, 1));
        drop(first.turn().await.unwrap());
    }

    #[tokio::test]
    async fn a_full_queue_rejects_at_once() {
        let one = limiter(1, 1, LONG);
        let _held = granted(&one);
        let _queued = queued(&one);
        assert_eq!(
            busy(&one),
            "The engine is busy: 1 conversions are running and 1 are waiting, the most allowed."
        );

        let none = limiter(1, 0, LONG);
        let _held = granted(&none);
        busy(&none);
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_too_long_is_busy_and_leaves_the_queue() {
        let limiter = limiter(1, 5, TimeSpan::from_millis(1500));
        let _held = granted(&limiter);
        let error = queued(&limiter).turn().await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "The engine is busy: the conversion waited 1.5s for a turn."
        );
        assert_eq!((limiter.active(), limiter.queued()), (1, 0));
    }

    #[tokio::test]
    async fn dropping_a_waiter_leaves_the_queue() {
        let limiter = limiter(1, 5, LONG);
        let held = granted(&limiter);
        let mut dropped = Box::pin(queued(&limiter).turn());
        let next = queued(&limiter);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut dropped)
                .await
                .is_err()
        );

        drop(dropped);
        assert_eq!(limiter.queued(), 1);
        drop(held);
        let _next = next.turn().await.unwrap();
        assert_eq!((limiter.active(), limiter.queued()), (1, 0));
    }

    #[tokio::test]
    async fn dropping_a_waiter_that_was_just_handed_a_slot_gives_it_back() {
        let limiter = limiter(1, 5, LONG);
        let held = granted(&limiter);
        let waiting = queued(&limiter);
        drop(held);
        assert_eq!(limiter.active(), 1);
        drop(waiting);
        assert_eq!(limiter.active(), 0);
    }
}
