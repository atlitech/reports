//! Two servers that are up at the same time and take turns under load, a second or so each.
//!
//! What starting, warming up, and the machine's drift do to a number is the same for both, or gone. Each turn
//! ends when its container has come to rest: a conversion is not over with its answer, because the page is
//! disposed of and the next one prepared after it.

use crate::load::{self, Plan};
use crate::pod::{MemorySampler, Pod};
use crate::{Failure, wait_for};
use serde_json::{Value, json};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// A container that uses less than a hundredth of a CPU for this long is at rest.
const REST: Duration = Duration::from_millis(60);
const REST_LIMIT: Duration = Duration::from_secs(2);

pub(crate) struct Turns {
    pub warmup: Duration,
    pub turn: Duration,
    pub total: Duration,
}

/// Runs the turns A B B A until `total` is over. `started` is called before each server is awaited, so that
/// they start one after the other and each is known by being new.
pub(crate) fn fight(
    plans: [Plan; 2],
    turns: &Turns,
    mut started: impl FnMut(usize),
) -> Result<Value, Failure> {
    let mut pods: Vec<(Arc<Plan>, Pod)> = Vec::new();
    for (side, plan) in plans.into_iter().enumerate() {
        started(side);
        wait_for(
            &plan.target.address,
            "/health/ready",
            Duration::from_secs(60),
        )?;
        let known: Vec<u32> = pods.iter().map(|(_, pod)| pod.first).collect();
        pods.push((Arc::new(plan), Pod::find(&known)?));
    }
    for (plan, _) in &pods {
        load::run(plan, turns.warmup);
    }
    for (_, pod) in &pods {
        rest(pod)?;
    }
    let begun = Instant::now();
    let mut done = Vec::new();
    while begun.elapsed() < turns.total {
        for side in [0, 1, 1, 0] {
            let (plan, pod) = &pods[side];
            let before = pod.read()?;
            let memory = MemorySampler::start(pod.cgroup.clone());
            let phase = load::run(plan, turns.turn);
            let rested = rest(pod)?;
            let after = pod.read()?;
            done.push(json!({
                "side": side,
                "ok": phase.ok,
                "errors": phase.errors,
                "first_error": phase.first_error,
                "wall_s": phase.wall_s,
                "p50_ms": phase.latency_ms.p50,
                "cpu_us": after.cpu - before.cpu,
                "server_cpu_ns": after.server - before.server,
                "memory_peak": memory.stop(),
                "oom_kills": after.oom_kills - before.oom_kills,
                "rested": rested,
            }));
        }
    }
    Ok(json!({ "turns": done }))
}

/// Waits until the container hardly uses the CPU. `false` when it does not come to rest.
fn rest(pod: &Pod) -> Result<bool, Failure> {
    let limit = Instant::now() + REST_LIMIT;
    let mut before = pod.read()?.cpu;
    while Instant::now() < limit {
        thread::sleep(REST);
        let now = pod.read()?.cpu;
        if u128::from(now - before) < REST.as_micros() / 100 {
            return Ok(true);
        }
        before = now;
    }
    Ok(false)
}
