//! The closed loop: each worker sends a request, reads and checks the whole response, and repeats.

use crate::http::{Connection, Target};
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) struct Plan {
    pub target: Target,
    pub request: Vec<u8>,
    pub expected_bytes: Option<u64>,
    pub concurrency: usize,
}

#[derive(Default)]
struct Samples {
    /// End of the request since the phase began, and its latency.
    done: Vec<(Duration, Duration)>,
    first_bytes: Vec<Duration>,
    errors: BTreeMap<String, u64>,
    first_error: Option<String>,
    bytes: u64,
}

#[derive(Debug, Serialize)]
pub(crate) struct Phase {
    pub requests: u64,
    pub ok: u64,
    pub errors: BTreeMap<String, u64>,
    pub first_error: Option<String>,
    /// From the first request sent to the last response read.
    pub wall_s: f64,
    pub per_second: f64,
    pub response_bytes: u64,
    /// Requests that finished in each fifth of the phase: a trend means it was not warmed up.
    pub fifths: [u64; 5],
    pub latency_ms: Latency,
    pub first_byte_ms: Latency,
}

#[derive(Debug, Default, PartialEq, Serialize)]
pub(crate) struct Latency {
    pub min: f64,
    pub mean: f64,
    pub p50: f64,
    pub p90: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
}

impl Latency {
    /// Exact nearest-rank percentiles of every sample.
    pub(crate) fn of(mut samples: Vec<Duration>) -> Self {
        if samples.is_empty() {
            return Self::default();
        }
        samples.sort_unstable();
        let count = samples.len();
        let at = |percent: usize| milliseconds(samples[(count * percent).div_ceil(100).max(1) - 1]);
        Self {
            min: at(0),
            mean: samples.iter().copied().map(milliseconds).sum::<f64>() / as_f64(count),
            p50: at(50),
            p90: at(90),
            p95: at(95),
            p99: at(99),
            max: at(100),
        }
    }
}

/// Lossless for every count a phase can reach.
fn as_f64(count: usize) -> f64 {
    u32::try_from(count).map_or(f64::INFINITY, f64::from)
}

fn milliseconds(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// Runs the loop until `duration` has passed, then waits for the requests in flight.
pub(crate) fn run(plan: &Arc<Plan>, duration: Duration) -> Phase {
    run_with(plan, plan.concurrency, duration)
}

/// The same with another number of clients than the plan's.
pub(crate) fn run_with(plan: &Arc<Plan>, concurrency: usize, duration: Duration) -> Phase {
    let barrier = Arc::new(Barrier::new(concurrency + 1));
    let workers: Vec<_> = (0..concurrency)
        .map(|_| {
            let (plan, barrier) = (Arc::clone(plan), Arc::clone(&barrier));
            thread::spawn(move || {
                // Connecting is not part of any latency.
                let connection = Connection::open(&plan.target).ok();
                barrier.wait();
                work(&plan, connection, Instant::now(), duration)
            })
        })
        .collect();
    barrier.wait();
    let mut total = Samples::default();
    for worker in workers {
        match worker.join() {
            Ok(samples) => total.merge(samples),
            Err(_) => total.fail("worker_panicked", ""),
        }
    }
    total.summarize()
}

fn work(
    plan: &Plan,
    mut connection: Option<Connection>,
    started: Instant,
    duration: Duration,
) -> Samples {
    let mut samples = Samples::default();
    while started.elapsed() < duration {
        let open = match connection.take() {
            Some(open) => Ok(open),
            None => Connection::open(&plan.target),
        };
        let sent = open.and_then(|mut open| Ok((open.send(&plan.request)?, open)));
        match sent {
            Ok((response, open)) => {
                if response.reusable {
                    connection = Some(open);
                }
                let defect = if response.status == 200 {
                    response.body.defect(plan.expected_bytes).map(str::to_owned)
                } else {
                    Some(format!("http_{}", response.status))
                };
                if let Some(defect) = defect {
                    samples.fail(&defect, &response.body.text());
                } else {
                    samples.done.push((started.elapsed(), response.total));
                    samples.first_bytes.push(response.first_byte);
                    samples.bytes += response.body.len;
                }
            }
            Err(error) => {
                samples.fail(&format!("transport_{:?}", error.kind()), &error.to_string());
                // Do not hammer a server that is gone.
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
    samples
}

impl Samples {
    fn fail(&mut self, kind: &str, detail: &str) {
        *self.errors.entry(kind.to_owned()).or_default() += 1;
        self.first_error
            .get_or_insert_with(|| format!("{kind}: {detail}"));
    }

    fn merge(&mut self, other: Self) {
        self.done.extend(other.done);
        self.first_bytes.extend(other.first_bytes);
        for (kind, count) in other.errors {
            *self.errors.entry(kind).or_default() += count;
        }
        self.first_error = self.first_error.take().or(other.first_error);
        self.bytes += other.bytes;
    }

    fn summarize(self) -> Phase {
        let count = self.done.len();
        let ok = count as u64;
        let wall = self
            .done
            .iter()
            .map(|(end, _)| *end)
            .max()
            .unwrap_or_default();
        let mut fifths = [0; 5];
        for (end, _) in &self.done {
            let fifth = (end.as_nanos() * 5 / wall.as_nanos().max(1)).min(4);
            fifths[usize::try_from(fifth).unwrap_or(4)] += 1;
        }
        let wall_s = wall.as_secs_f64();
        Phase {
            requests: ok + self.errors.values().sum::<u64>(),
            ok,
            errors: self.errors,
            first_error: self.first_error,
            wall_s,
            per_second: if ok == 0 { 0.0 } else { as_f64(count) / wall_s },
            response_bytes: self.bytes,
            fifths,
            latency_ms: Latency::of(self.done.into_iter().map(|(_, latency)| latency).collect()),
            first_byte_ms: Latency::of(self.first_bytes),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{delay, http};
    use std::net::TcpListener;

    #[test]
    fn percentiles_are_exact_nearest_ranks() {
        let latency = Latency::of((1..=200).rev().map(Duration::from_millis).collect());
        let expected = [1.0, 100.5, 100.0, 180.0, 190.0, 198.0, 200.0];
        let actual = [
            latency.min,
            latency.mean,
            latency.p50,
            latency.p90,
            latency.p95,
            latency.p99,
            latency.max,
        ];
        for (actual, expected) in actual.iter().zip(expected) {
            assert!((actual - expected).abs() < 1e-9, "{latency:?}");
        }
        assert_eq!(Latency::of(Vec::new()), Latency::default());
        assert!((Latency::of(vec![Duration::from_millis(7)]).p50 - 7.0).abs() < 1e-9);
    }

    fn plan(bytes: usize, wait: u64, expected: u64, concurrency: usize) -> Arc<Plan> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        thread::spawn(move || delay::serve(&listener, Duration::from_millis(wait), bytes));
        let target = http::Target {
            address,
            path: "/".to_owned(),
        };
        Arc::new(Plan {
            request: http::request(&target, b"{}"),
            target,
            expected_bytes: Some(expected),
            concurrency,
        })
    }

    #[test]
    fn measures_a_known_delay() {
        let phase = run(&plan(100_000, 20, 100_000, 4), Duration::from_millis(500));
        assert!(phase.errors.is_empty(), "{phase:?}");
        assert!(phase.latency_ms.min >= 20.0, "{phase:?}");
        assert!(phase.latency_ms.p50 < 30.0, "{phase:?}");
        assert!((50..=100).contains(&phase.ok), "{phase:?}");
        assert_eq!(phase.fifths.iter().sum::<u64>(), phase.ok);
    }

    #[test]
    fn counts_wrong_responses_as_errors() {
        let phase = run(&plan(5_000, 5, 5_001, 2), Duration::from_millis(100));
        assert_eq!(phase.ok, 0);
        assert!(phase.errors["wrong_length"] > 0);
        assert!(
            phase
                .first_error
                .unwrap()
                .starts_with("wrong_length: %PDF-")
        );
    }
}
