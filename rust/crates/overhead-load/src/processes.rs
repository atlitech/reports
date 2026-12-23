//! CPU time from `/proc`: of this process, and of the whole machine.

use std::fs;
use std::io;

/// `USER_HZ`, the unit of the times in `/proc`: 100 on every architecture Linux runs on now.
const TICKS_PER_SECOND: f64 = 100.0;

/// CPU time this process has used, in seconds.
pub(crate) fn own_cpu() -> io::Result<f64> {
    read("/proc/self/stat", own)
}

fn own(text: &str) -> Option<f64> {
    // The command name is in parentheses and may itself hold spaces and parentheses.
    let (_, rest) = text.rsplit_once(')')?;
    let times: Option<Vec<f64>> = rest
        .split_whitespace()
        .skip(11)
        .take(2)
        .map(|time| time.parse().ok())
        .collect();
    Some(times?.iter().sum::<f64>() / TICKS_PER_SECOND)
}

/// CPU time the whole machine has spent working, low-priority work included: `/proc/stat` is not confined to the
/// container.
pub(crate) fn machine_busy() -> io::Result<f64> {
    read("/proc/stat", busy)
}

fn busy(text: &str) -> Option<f64> {
    let line = text.lines().next()?.strip_prefix("cpu ")?;
    let times: Option<Vec<f64>> = line.split_whitespace().map(|n| n.parse().ok()).collect();
    // user nice system idle iowait irq softirq steal; guest time is already part of user time.
    let times = times?;
    let idle = times.get(3)? + times.get(4)?;
    Some((times.iter().take(8).sum::<f64>() - idle) / TICKS_PER_SECOND)
}

/// The part of it that ran at a low priority, as the scripts' spinners do.
pub(crate) fn machine_nice() -> io::Result<f64> {
    read("/proc/stat", nice)
}

fn nice(text: &str) -> Option<f64> {
    let line = text.lines().next()?.strip_prefix("cpu ")?;
    Some(line.split_whitespace().nth(1)?.parse::<f64>().ok()? / TICKS_PER_SECOND)
}

fn read(path: &str, parse: impl Fn(&str) -> Option<f64>) -> io::Result<f64> {
    parse(&fs::read_to_string(path)?).ok_or_else(|| io::Error::other(format!("unreadable {path}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(found: Option<f64>, expected: f64) {
        assert!(
            found.is_some_and(|found| (found - expected).abs() < 1e-9),
            "{found:?}"
        );
    }

    #[test]
    fn an_awkward_name_does_not_shift_the_fields() {
        let line =
            "42 (a) b (c) S 7 42 42 0 -1 4194304 100 200 0 0 250 50 30 20 20 0 12 0 987654 1000";
        close(own(line), 3.0);
    }

    #[test]
    fn waiting_is_not_work_and_guests_count_once() {
        let text = "cpu  100 20 30 5000 700 4 6 10 50 0\ncpu0 1 1 1 1 1 1 1 1 1 1\n";
        close(busy(text), 1.7);
        close(nice(text), 0.2);
        assert_eq!(busy("intr 1"), None);
    }
}
