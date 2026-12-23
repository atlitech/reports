//! Who decides how one response ends.

use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

use crate::connection::ConnectionState;

/// The response has not started: a failure becomes a problem.
const OPEN: u8 = 0;
/// The PDF is on its way: a failure breaks the connection off.
const STREAMING: u8 = 1;
const COMPLETE: u8 = 2;
const FAILED: u8 = 3;
const BROKEN_OFF: u8 = 4;

/// The end of one request's response. The conversion, the deadline, and the response body all get to
/// call it, at the same moment too. Every move is one atomic step from a known stage, so exactly one of
/// them decides, and a failure that comes late cannot reach the connection's next request.
pub(crate) struct Ending {
    stage: AtomicU8,
    connection: Arc<ConnectionState>,
}

impl Ending {
    pub(crate) fn new(connection: Arc<ConnectionState>) -> Self {
        Self {
            stage: AtomicU8::new(OPEN),
            connection,
        }
    }

    fn step(&self, from: u8, to: u8) -> bool {
        self.stage
            .compare_exchange(from, to, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// The PDF starts. `false`: the conversion failed first, and its outcome says why.
    pub(crate) fn start(&self) -> bool {
        self.step(OPEN, STREAMING)
    }

    /// The whole PDF was sent. `false`: it was broken off.
    pub(crate) fn complete(&self) -> bool {
        self.step(STREAMING, COMPLETE)
    }

    /// The conversion failed or ran out of time. `true`: too late for a problem, so the connection is
    /// broken off.
    pub(crate) fn fail(&self) -> bool {
        if self.step(OPEN, FAILED) {
            return false;
        }
        let broken_off = self.step(STREAMING, BROKEN_OFF);
        if broken_off {
            self.connection.abort();
        }
        broken_off
    }

    pub(crate) fn is_broken_off(&self) -> bool {
        self.stage.load(Ordering::Acquire) == BROKEN_OFF
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every order of up to four events, repeated ones included: s(tart), c(omplete), f(ail).
    #[test]
    fn whatever_the_order_the_first_verdict_stands() {
        let mut orders = vec![String::new()];
        for from in 0..40 {
            for event in ["s", "c", "f"] {
                orders.push(format!("{}{event}", orders[from]));
            }
        }
        for order in orders {
            let connection = Arc::new(ConnectionState::default());
            let ending = Ending::new(Arc::clone(&connection));
            let (mut started, mut verdict) = (false, None);
            for event in order.chars() {
                match event {
                    's' => {
                        let starts = !started && verdict.is_none();
                        assert_eq!(ending.start(), starts, "{order}");
                        started |= starts;
                    }
                    'c' => {
                        let completes = started && verdict.is_none();
                        assert_eq!(ending.complete(), completes, "{order}");
                        verdict = verdict.or(completes.then_some("complete"));
                    }
                    _ => {
                        let breaks_off = started && verdict.is_none();
                        assert_eq!(ending.fail(), breaks_off, "{order}");
                        verdict = verdict.or(Some(if started { "broken off" } else { "failed" }));
                    }
                }
                let broken_off = verdict == Some("broken off");
                assert_eq!(ending.is_broken_off(), broken_off, "{order}");
                assert_eq!(connection.is_cut_off(), broken_off, "{order}");
            }
        }
    }

    #[test]
    fn at_the_same_moment_one_side_decides() {
        for _ in 0..2000 {
            let connection = Arc::new(ConnectionState::default());
            let ending = Ending::new(Arc::clone(&connection));
            assert!(ending.start());
            let (completed, broken_off) = std::thread::scope(|scope| {
                let failure = scope.spawn(|| ending.fail());
                (ending.complete(), failure.join().unwrap())
            });
            assert_ne!(completed, broken_off);
            assert_eq!(connection.is_cut_off(), broken_off);
        }
    }
}
