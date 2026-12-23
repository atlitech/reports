use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use reports_core::{BoxFuture, HealthCheck, HealthReport};
use tokio::time::Instant;

const MAX_RESULTS: usize = 20;
/// Results expire, or an engine whose readiness probe fails would never recover.
const EXPIRY: Duration = Duration::from_mins(2);
const MIN_SAMPLES: usize = 3;
const FAILURE_STREAK: u32 = 3;

/// Remembers how recent conversions went, as far as the browser is concerned.
#[derive(Debug, Default)]
pub(crate) struct ConversionTracker(Mutex<Recent>);

#[derive(Debug, Default)]
struct Recent {
    results: VecDeque<(Instant, bool)>,
    /// When documents failed on their own account. They only show in the description.
    document_failures: VecDeque<Instant>,
    consecutive_failures: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ConversionHealth {
    pub(crate) total: usize,
    pub(crate) successes: usize,
    pub(crate) consecutive_failures: u32,
    pub(crate) document_failures: usize,
}

impl ConversionTracker {
    pub(crate) fn record(&self, success: bool) {
        let mut recent = self.lock();
        let now = Instant::now();
        if recent
            .results
            .back()
            .is_some_and(|(last, _)| now - *last > EXPIRY)
        {
            recent.consecutive_failures = 0;
        }
        recent.consecutive_failures = if success {
            0
        } else {
            recent.consecutive_failures + 1
        };
        if recent.results.len() == MAX_RESULTS {
            recent.results.pop_front();
        }
        recent.results.push_back((now, success));
    }

    pub(crate) fn record_document_failure(&self) {
        let failures = &mut self.lock().document_failures;
        if failures.len() == MAX_RESULTS {
            failures.pop_front();
        }
        failures.push_back(Instant::now());
    }

    pub(crate) fn health(&self) -> ConversionHealth {
        let recent = self.lock();
        let now = Instant::now();
        let results = || recent.results.iter().filter(|(at, _)| now - *at <= EXPIRY);
        ConversionHealth {
            total: results().count(),
            successes: results().filter(|(_, success)| *success).count(),
            consecutive_failures: recent.consecutive_failures,
            document_failures: recent
                .document_failures
                .iter()
                .filter(|at| now - **at <= EXPIRY)
                .count(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Recent> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl ConversionHealth {
    /// With enough samples, at least half must have succeeded. With fewer, only an unbroken streak
    /// of failures counts. Without any, the engine gets the benefit of the doubt.
    pub(crate) const fn is_healthy(self) -> bool {
        if self.total >= MIN_SAMPLES {
            self.successes * 2 >= self.total
        } else {
            self.total == 0 || self.consecutive_failures < FAILURE_STREAK
        }
    }

    fn describe(self) -> String {
        let browser = self.describe_browser();
        match self.document_failures {
            0 => browser,
            failures => format!("{browser} — {failures} document failure(s)"),
        }
    }

    fn describe_browser(self) -> String {
        if self.total == 0 {
            return "No conversions yet.".to_owned();
        }
        // Rounded half up, like the .NET format `P0`.
        let percent = (200 * self.successes + self.total) / (2 * self.total);
        let streak = match self.consecutive_failures {
            0 => String::new(),
            failures => format!(" — {failures} consecutive failure(s)"),
        };
        format!(
            "{}/{} succeeded ({percent} %){streak}",
            self.successes, self.total
        )
    }
}

/// Reports the outcomes of recent conversions.
pub(crate) struct ConversionHealthCheck(Arc<ConversionTracker>);

impl ConversionHealthCheck {
    pub(crate) const fn new(tracker: Arc<ConversionTracker>) -> Self {
        Self(tracker)
    }
}

impl HealthCheck for ConversionHealthCheck {
    fn name(&self) -> &'static str {
        "conversion_health"
    }

    fn check(&self) -> BoxFuture<'_, HealthReport> {
        let health = self.0.health();
        Box::pin(async move {
            if health.is_healthy() {
                HealthReport::healthy(health.describe())
            } else {
                HealthReport::unhealthy(health.describe())
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use tokio::time::advance;

    use super::*;

    fn tracker(results: &[bool]) -> ConversionTracker {
        let tracker = ConversionTracker::default();
        for success in results {
            tracker.record(*success);
        }
        tracker
    }

    #[tokio::test(start_paused = true)]
    async fn failures_of_documents_are_shown_but_do_not_count() {
        let tracker = tracker(&[true]);
        for _ in 0..30 {
            tracker.record_document_failure();
        }
        let health = tracker.health();
        assert!(health.is_healthy());
        assert_eq!(
            health.describe(),
            "1/1 succeeded (100 %) — 20 document failure(s)"
        );
        advance(Duration::from_secs(121)).await;
        assert_eq!(tracker.health().describe(), "No conversions yet.");
    }

    #[tokio::test(start_paused = true)]
    async fn health_follows_recent_results() {
        for (results, healthy, description) in [
            (&[][..], true, "No conversions yet."),
            (&[true], true, "1/1 succeeded (100 %)"),
            (
                &[true, false, false],
                false,
                "1/3 succeeded (33 %) — 2 consecutive failure(s)",
            ),
            (&[false, false, true, true], true, "2/4 succeeded (50 %)"),
            (
                &[false, false],
                true,
                "0/2 succeeded (0 %) — 2 consecutive failure(s)",
            ),
        ] {
            let health = tracker(results).health();
            assert_eq!(health.is_healthy(), healthy, "{results:?}");
            assert_eq!(health.describe(), description);
        }
        // 12.5 % rounds up.
        let one_of_eight = [&[true][..], &[false; 7]].concat();
        assert!(
            tracker(&one_of_eight)
                .health()
                .describe()
                .contains("(13 %)")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn failures_older_than_two_minutes_expire() {
        let tracker = tracker(&[false; 3]);
        assert!(!tracker.health().is_healthy());
        advance(Duration::from_secs(121)).await;
        assert!(tracker.health().is_healthy());
        assert_eq!(tracker.health().describe(), "No conversions yet.");
        tracker.record(false);
        assert_eq!(tracker.health().consecutive_failures, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_success_ends_the_failure_streak() {
        let tracker = tracker(&[false, false]);
        tracker.record(true);
        assert_eq!(tracker.health().consecutive_failures, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unbroken_streak_stays_unhealthy_as_samples_expire() {
        let tracker = tracker(&[false]);
        advance(Duration::from_mins(1)).await;
        tracker.record(false);
        advance(Duration::from_secs(61)).await;
        tracker.record(false);

        let health = tracker.health();
        assert_eq!((health.total, health.consecutive_failures), (2, 3));
        assert!(!health.is_healthy());
    }

    #[tokio::test(start_paused = true)]
    async fn only_the_last_twenty_results_count() {
        let tracker = tracker(&[false; 20]);
        for _ in 0..20 {
            tracker.record(true);
        }
        assert_eq!(tracker.health().describe(), "20/20 succeeded (100 %)");
    }
}
