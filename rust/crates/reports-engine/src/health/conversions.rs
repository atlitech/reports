use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use reports_core::{BoxFuture, HealthCheck, HealthReport};
use tokio::time::Instant;

const MAX_RESULTS: usize = 20;
const EXPIRY: Duration = Duration::from_mins(2);

/// Remembers how recent conversions went.
#[derive(Debug, Default)]
pub(crate) struct ConversionTracker(Mutex<VecDeque<(Instant, bool)>>);

impl ConversionTracker {
    pub(crate) fn record(&self, success: bool) {
        let mut results = self.lock();
        if results.len() == MAX_RESULTS {
            results.pop_front();
        }
        results.push_back((Instant::now(), success));
    }

    pub(crate) fn describe(&self) -> String {
        let now = Instant::now();
        let recent: Vec<bool> = self
            .lock()
            .iter()
            .filter(|(at, _)| now - *at <= EXPIRY)
            .map(|(_, success)| *success)
            .collect();
        let total = recent.len();
        if total == 0 {
            return "No conversions yet.".to_owned();
        }
        let successes = recent.iter().filter(|success| **success).count();
        // Rounded half up, like the .NET format `P0`.
        let percent = (200 * successes + total) / (2 * total);
        let streak = match recent.iter().rev().take_while(|success| !**success).count() {
            0 => String::new(),
            failures => format!(" — {failures} consecutive failure(s)"),
        };
        format!("{successes}/{total} succeeded ({percent} %){streak}")
    }

    fn lock(&self) -> MutexGuard<'_, VecDeque<(Instant, bool)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Reports the outcomes of recent conversions. Always healthy: whether they can succeed is for the check of
/// the browser to say, and what else failed them came with them.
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
        Box::pin(async { HealthReport::healthy(self.0.describe()) })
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

    #[test]
    fn recent_results_are_described() {
        for (results, description) in [
            (&[][..], "No conversions yet."),
            (&[true], "1/1 succeeded (100 %)"),
            (
                &[true, false, false],
                "1/3 succeeded (33 %) — 2 consecutive failure(s)",
            ),
            (&[false, false, true, true], "2/4 succeeded (50 %)"),
            (
                &[false, false],
                "0/2 succeeded (0 %) — 2 consecutive failure(s)",
            ),
        ] {
            assert_eq!(tracker(results).describe(), description);
        }
        // 12.5 % rounds up.
        let one_of_eight = [&[false; 7][..], &[true]].concat();
        assert_eq!(tracker(&one_of_eight).describe(), "1/8 succeeded (13 %)");
        let older_and_newer = [[false; 20], [true; 20]].concat();
        assert_eq!(
            tracker(&older_and_newer).describe(),
            "20/20 succeeded (100 %)"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn results_older_than_two_minutes_are_forgotten() {
        let tracker = tracker(&[false; 3]);
        advance(Duration::from_secs(121)).await;
        assert_eq!(tracker.describe(), "No conversions yet.");
        tracker.record(false);
        assert_eq!(
            tracker.describe(),
            "0/1 succeeded (0 %) — 1 consecutive failure(s)"
        );
    }
}
