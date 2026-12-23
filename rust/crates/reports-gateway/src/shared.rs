use std::{
    future::Future,
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use tokio::sync::watch;

/// Work that several requests wait for, such as a record lookup.
///
/// It runs as a task of its own, outside the request that happens to start it: under none of that
/// request's trace context, and not stopped when that request goes away. It bounds itself.
#[derive(Debug, Clone)]
pub(crate) struct Shared<T>(watch::Receiver<Option<T>>);

impl<T: Clone + Send + Sync + 'static> Shared<T> {
    pub(crate) fn start(work: impl Future<Output = T> + Send + 'static) -> Self {
        let (sender, receiver) = watch::channel(None);
        tokio::spawn(async move {
            let result = work.await;
            sender.send_replace(Some(result));
        });
        Self(receiver)
    }

    /// The result, or `None` when the work panicked. Dropping the future stops only this wait.
    pub(crate) async fn wait(mut self) -> Option<T> {
        self.0.wait_for(Option::is_some).await.ok()?.clone()
    }
}

/// A monotonic clock for cache lifetimes and budgets, which tests move by hand.
pub(crate) trait Clock: Send + Sync + 'static {
    /// The time since some fixed start.
    fn now(&self) -> Duration;
}

pub(crate) struct SystemClock(Instant);

impl Default for SystemClock {
    fn default() -> Self {
        Self(Instant::now())
    }
}

impl Clock for SystemClock {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }
}

/// Locks state that no holder leaves half changed, so a panic elsewhere does not spoil it.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs a clean-up however its scope ends.
pub(crate) struct Defer<F: FnMut()>(pub(crate) F);

impl<F: FnMut()> Drop for Defer<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

/// An optional value in a log message, as .NET formats a null.
pub(crate) fn or_null<T: ToString>(value: Option<T>) -> String {
    value.map_or_else(|| "(null)".to_owned(), |value| value.to_string())
}
