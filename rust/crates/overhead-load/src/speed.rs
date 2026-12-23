//! Whether the CPU does as much work in a second when it is mostly idle as when it is busy.
//!
//! It does not on every machine. macOS moves a virtual CPU with little to do to its slow cores, and a laptop
//! lowers the clock; the CPU time of a fixed amount of work then grows several times, for no reason that is in
//! the program.

use serde_json::{Value, json};
use std::fs;
use std::hint::black_box;
use std::io;
use std::thread;
use std::time::{Duration, Instant};

/// Some milliseconds of work: the kernel updates a running thread's time only once in a few.
const STEPS: u32 = 3_000_000;
/// The share of time a conversion leaves the CPU idle varies; this leaves about nine tenths.
const PAUSE: Duration = Duration::from_millis(50);

pub(crate) fn check(duration: Duration) -> io::Result<Value> {
    let busy = sample(duration / 4, Duration::ZERO)?;
    let idle = sample(duration * 3 / 4, PAUSE)?;
    Ok(json!({
        "busy_us": busy,
        "idle_us": idle,
        // 1 when idling costs nothing.
        "slowdown": idle / busy,
    }))
}

/// The mean CPU time of the work, in microseconds.
fn sample(duration: Duration, pause: Duration) -> io::Result<f64> {
    let (started, before) = (Instant::now(), cpu_time()?);
    let mut rounds = 0;
    while rounds == 0 || started.elapsed() < duration {
        work();
        rounds += 1;
        thread::sleep(pause);
    }
    Ok(Duration::from_nanos(cpu_time()? - before).as_secs_f64() * 1e6 / f64::from(rounds))
}

fn work() {
    let mut state = 1_u64;
    for _ in 0..STEPS {
        state = black_box(state.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1));
    }
}

/// Nanoseconds this thread has run.
fn cpu_time() -> io::Result<u64> {
    fs::read_to_string("/proc/thread-self/schedstat")?
        .split(' ')
        .next()
        .and_then(|time| time.parse().ok())
        .ok_or_else(|| io::Error::other("unreadable schedstat"))
}
