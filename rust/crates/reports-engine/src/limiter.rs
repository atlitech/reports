use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Instant,
};

use reports_core::TimeSpan;
use tokio::sync::oneshot;

use crate::{ConcurrencyOptions, error::EngineError, format::seconds, telemetry::Metrics};

/// Bounds how many conversions run at once and queues the rest, taking turns by caller.
///
/// A released slot goes to the caller with the fewest conversions running, so that nobody holds every
/// slot while somebody else waits. Among equals the one that got a slot longest ago is next, and within a
/// caller the oldest conversion. The slot passes straight to the waiter, so arrivals cannot overtake.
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
    /// The conversions running, by caller. Callers without any are not in it.
    active: HashMap<Arc<str>, usize>,
    peak_active: usize,
    /// The callers with conversions waiting, the one to serve first in front. Each has at least one.
    queue: VecDeque<(Arc<str>, VecDeque<Waiter>)>,
    last_waiter: u64,
}

#[derive(Debug)]
struct Waiter {
    id: u64,
    enqueued: Instant,
    turn: oneshot::Sender<Result<(), EngineError>>,
}

/// What asking for a slot led to.
#[derive(Debug)]
pub(crate) enum Admission {
    Granted(Permit),
    Queued(Waiting),
}

impl State {
    fn running(&self) -> usize {
        self.active.values().sum()
    }

    fn waiting(&self) -> usize {
        self.queue.iter().map(|(_, waiters)| waiters.len()).sum()
    }

    fn start(&mut self, caller: &Arc<str>) {
        *self.active.entry(Arc::clone(caller)).or_default() += 1;
        self.peak_active = self.peak_active.max(self.running());
    }

    fn end(&mut self, caller: &str) {
        if let Some(active) = self.active.get_mut(caller) {
            *active -= 1;
            if *active == 0 {
                self.active.remove(caller);
            }
        }
    }

    /// Takes the waiter whose turn it is after a conversion of `last` has ended.
    fn next(&mut self, last: &str) -> Option<(Arc<str>, Waiter)> {
        // Whoever had a slot just now stands behind those who did not.
        if let Some(index) = self.queue.iter().position(|(caller, _)| **caller == *last) {
            let entry = self.queue.remove(index)?;
            self.queue.push_back(entry);
        }
        let running = |caller: &Arc<str>| self.active.get(caller).copied().unwrap_or(0);
        // The first of the smallest.
        let index = (0..self.queue.len()).min_by_key(|index| running(&self.queue[*index].0))?;
        let (caller, mut waiters) = self.queue.remove(index)?;
        let waiter = waiters.pop_front()?;
        if !waiters.is_empty() {
            self.queue.push_back((Arc::clone(&caller), waiters));
        }
        Some((caller, waiter))
    }

    fn busy(&self) -> EngineError {
        EngineError::Busy(format!(
            "The engine is busy: {} conversions are running and {} are waiting, the most allowed.",
            self.running(),
            self.waiting()
        ))
    }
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

    /// Takes a slot, or a place in the queue. When the queue is full, the caller with the most
    /// conversions waiting is refused: this one, or else the newest of the other caller's.
    pub(crate) fn admit(self: &Arc<Self>, caller: &Arc<str>) -> Result<Admission, EngineError> {
        let mut state = self.lock();
        if state.running() < self.max_concurrent && state.queue.is_empty() {
            state.start(caller);
            self.metrics.slot_taken();
            return Ok(Admission::Granted(Permit {
                limiter: Arc::clone(self),
                caller: Arc::clone(caller),
            }));
        }
        let mut place = state.queue.iter().position(|(known, _)| known == caller);
        if state.waiting() >= self.max_queue_length {
            let own = place.map_or(0, |index| state.queue[index].1.len());
            let refusal = state.busy();
            self.metrics.rejected("queue_full");
            let Some(refused) = (0..state.queue.len())
                .max_by_key(|index| state.queue[*index].1.len())
                .and_then(|index| state.queue.get_mut(index))
                // It would still have the most with one less.
                .filter(|(_, waiters)| waiters.len() > own + 1)
                .and_then(|(_, waiters)| waiters.pop_back())
            else {
                return Err(refusal);
            };
            self.metrics.dequeued(refused.enqueued.elapsed());
            let _ = refused.turn.send(Err(refusal));
        }

        let (turn, granted) = oneshot::channel();
        state.last_waiter += 1;
        let id = state.last_waiter;
        let place = *place.get_or_insert_with(|| {
            state.queue.push_back((Arc::clone(caller), VecDeque::new()));
            state.queue.len() - 1
        });
        state.queue[place].1.push_back(Waiter {
            id,
            enqueued: Instant::now(),
            turn,
        });
        self.metrics.enqueued();
        Ok(Admission::Queued(Waiting {
            limiter: Some(Arc::clone(self)),
            caller: Arc::clone(caller),
            id,
            granted,
        }))
    }

    fn release(&self, caller: &str) {
        let mut state = self.lock();
        state.end(caller);
        if let Some((caller, waiter)) = state.next(caller) {
            state.start(&caller);
            self.metrics.dequeued(waiter.enqueued.elapsed());
            // A waiter that is being dropped has not left the queue yet, and will find it has the
            // slot when it tries to.
            let _ = waiter.turn.send(Ok(()));
        } else {
            self.metrics.slot_released();
        }
    }

    /// Whether the waiter was still queued. If not, its turn or its refusal has been sent.
    fn leave_queue(&self, caller: &str, id: u64) -> bool {
        let mut state = self.lock();
        let Some(index) = state.queue.iter().position(|(known, _)| **known == *caller) else {
            return false;
        };
        let waiters = &mut state.queue[index].1;
        let Some(waiter) = waiters
            .iter()
            .position(|waiter| waiter.id == id)
            .and_then(|position| waiters.remove(position))
        else {
            return false;
        };
        if waiters.is_empty() {
            state.queue.remove(index);
        }
        self.metrics.dequeued(waiter.enqueued.elapsed());
        true
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
impl Limiter {
    pub(crate) fn active(&self) -> usize {
        self.lock().running()
    }

    pub(crate) fn queued(&self) -> usize {
        self.lock().waiting()
    }

    pub(crate) fn peak_active(&self) -> usize {
        self.lock().peak_active
    }
}

/// A held slot; dropping it releases it.
#[derive(Debug)]
pub(crate) struct Permit {
    limiter: Arc<Limiter>,
    caller: Arc<str>,
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.limiter.release(&self.caller);
    }
}

/// A place in the queue; dropping it leaves the queue, or gives back the slot it was just handed.
#[derive(Debug)]
pub(crate) struct Waiting {
    /// `None` once the wait has ended.
    limiter: Option<Arc<Limiter>>,
    caller: Arc<str>,
    id: u64,
    granted: oneshot::Receiver<Result<(), EngineError>>,
}

impl Waiting {
    pub(crate) async fn turn(mut self) -> Result<Permit, EngineError> {
        let timeout = self
            .limiter
            .as_ref()
            .map_or(TimeSpan::ZERO, |limiter| limiter.queue_timeout);
        let in_time = match timeout.limit() {
            Some(limit) => tokio::time::timeout(limit, &mut self.granted).await.ok(),
            None => Some((&mut self.granted).await),
        };
        let limiter = self
            .limiter
            .take()
            .ok_or_else(|| EngineError::Unexpected("the wait had already ended".to_owned()))?;
        if in_time.is_none() && limiter.leave_queue(&self.caller, self.id) {
            limiter.metrics.rejected("queue_timeout");
            return Err(EngineError::Busy(format!(
                "The engine is busy: the conversion waited {}s for a turn.",
                seconds(timeout)
            )));
        }
        // An answer that came just as the wait timed out still counts.
        let answer = in_time
            .and_then(Result::ok)
            .or_else(|| self.granted.try_recv().ok())
            .ok_or_else(|| EngineError::Unexpected("the turn was never decided".to_owned()))?;
        answer.map(|()| Permit {
            limiter,
            caller: Arc::clone(&self.caller),
        })
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        if let Some(limiter) = self.limiter.take()
            && !limiter.leave_queue(&self.caller, self.id)
            && matches!(self.granted.try_recv(), Ok(Ok(())))
        {
            limiter.release(&self.caller);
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

    fn admit(limiter: &Arc<Limiter>, caller: &str) -> Result<Admission, EngineError> {
        limiter.admit(&Arc::from(caller))
    }

    fn granted(limiter: &Arc<Limiter>) -> Permit {
        match admit(limiter, "a") {
            Ok(Admission::Granted(permit)) => permit,
            other => panic!("expected a slot, got {other:?}"),
        }
    }

    fn queued(limiter: &Arc<Limiter>) -> Waiting {
        queued_for(limiter, "a")
    }

    fn queued_for(limiter: &Arc<Limiter>, caller: &str) -> Waiting {
        match admit(limiter, caller) {
            Ok(Admission::Queued(waiting)) => waiting,
            other => panic!("expected a place in the queue, got {other:?}"),
        }
    }

    fn busy(limiter: &Arc<Limiter>) -> String {
        match admit(limiter, "a") {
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

    /// Queues a conversion for each caller, a letter, and ends one after the other. Returns the order in
    /// which they ran. `held` are the callers of those that run already.
    async fn order(held: &str, waiting: &str) -> String {
        let limiter = limiter(i32::try_from(held.len()).unwrap(), 100, LONG);
        let mut running: VecDeque<_> = held
            .split("")
            .filter(|caller| !caller.is_empty())
            .map(|caller| match admit(&limiter, caller) {
                Ok(Admission::Granted(permit)) => permit,
                other => panic!("{other:?}"),
            })
            .collect();
        let (started, mut order) = tokio::sync::mpsc::unbounded_channel();
        for caller in waiting.chars() {
            let (turn, started) = (
                queued_for(&limiter, &caller.to_string()).turn(),
                started.clone(),
            );
            tokio::spawn(async move { drop(started.send((caller, turn.await.unwrap()))) });
        }
        let mut callers = String::new();
        for _ in waiting.chars() {
            // The oldest ends.
            drop(running.pop_front());
            let (caller, permit) = order.recv().await.unwrap();
            callers.push(caller);
            running.push_back(permit);
        }
        assert_eq!(limiter.queued(), 0);
        drop(running);
        assert_eq!(limiter.active(), 0);
        callers
    }

    #[tokio::test]
    async fn callers_take_turns() {
        for (held, waiting, expected) in [
            ("a", "aaaa", "aaaa"),
            ("a", "aaaab", "baaaa"),
            ("a", "aaaabbb", "bababaa"),
            ("a", "aaabbcc", "bcabcaa"),
            // With several slots, whoever runs the fewest is next.
            ("aa", "aaab", "baaa"),
            ("aa", "aaabbb", "bababa"),
            ("aaaa", "aabbcc", "bcbaca"),
        ] {
            assert_eq!(order(held, waiting).await, expected, "{held} {waiting}");
        }
    }

    #[tokio::test]
    async fn no_caller_keeps_every_slot_while_another_waits() {
        let limiter = limiter(2, 100, LONG);
        let first = granted(&limiter);
        let _second = granted(&limiter);
        let _more = [queued(&limiter), queued(&limiter)];
        let other = queued_for(&limiter, "b");
        drop(first);
        let _other = tokio::time::timeout(Duration::from_secs(5), other.turn())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(limiter.lock().active.len(), 2);
    }

    #[tokio::test]
    async fn a_full_queue_refuses_the_caller_with_the_most_waiting() {
        let limiter = limiter(1, 4, LONG);
        let held = granted(&limiter);
        let oldest = queued(&limiter);
        let mut rest: Vec<_> = (0..3).map(|_| queued(&limiter)).collect();
        // It has the most itself.
        busy(&limiter);

        let other = queued_for(&limiter, "b");
        let refused = rest.pop().unwrap().turn().await.unwrap_err();
        assert_eq!(
            refused.to_string(),
            "The engine is busy: 1 conversions are running and 4 are waiting, the most allowed."
        );
        // With two each and three for the arrival, the arrival has the most.
        let second = queued_for(&limiter, "b");
        let dropped = rest.pop().unwrap();
        assert!(admit(&limiter, "b").is_err());
        assert_eq!((limiter.active(), limiter.queued()), (1, 4));

        // The refused one holds no slot, so dropping it before it has seen the refusal gives none back.
        drop(dropped);
        assert_eq!((limiter.active(), limiter.queued()), (1, 4));
        drop(held);
        drop(other.turn().await.unwrap());
        drop(oldest.turn().await.unwrap());
        drop(second.turn().await.unwrap());
        drop(rest);
        assert_eq!((limiter.active(), limiter.queued()), (0, 0));
    }
}
