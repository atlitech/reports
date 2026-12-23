//! One pod's life as its clients see it: ready, its first PDF, then PDFs under load, with the counters of its
//! container read at the first and the last request.
//!
//! The server shares this container's network, so that it can be polled before it exists. It cannot also lend
//! its PID namespace then; with `--pid host` it is found as the process in the same network.

use crate::load::{self, Phase, Plan};
use crate::processes::{self, Stat};
use crate::{Failure, unix_seconds, wait_for};
use serde_json::{Value, json};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

/// How often the container's memory is read: Kubernetes' own view, but often enough to see a peak.
const MEMORY_INTERVAL: Duration = Duration::from_millis(50);

pub(crate) fn live(plan: Plan, warmup: Duration, duration: Duration) -> Result<Value, Failure> {
    wait_for(
        &plan.target.address,
        "/health/ready",
        Duration::from_secs(60),
    )?;
    let ready = unix_seconds();
    let concurrency = plan.concurrency;
    let plan = Arc::new(plan);
    // Long enough to begin one request, and too short to finish it and begin another.
    let first = load::run_with(&plan, 1, Duration::from_millis(5));
    let first_done = unix_seconds();
    let warmup = (!warmup.is_zero()).then(|| load::run_with(&plan, concurrency, warmup));

    let pod = Pod::find(&[])?;
    let memory = MemorySampler::start(pod.cgroup.clone());
    let own = Stat::read("self")?;
    let (busy, nice) = (processes::machine_busy()?, processes::machine_nice()?);
    let before = pod.read()?;
    let measured: Phase = load::run_with(&plan, concurrency, duration);
    let after = pod.read()?;
    let machine = (processes::machine_busy()? - busy) - (processes::machine_nice()? - nice);
    let generator = Stat::read("self")?.cpu() - own.cpu();
    let memory_peak = memory.stop();

    Ok(json!({
        "ready_unix_s": ready,
        "first_unix_s": first_done,
        "first": first,
        "warmup": warmup,
        "measured": measured,
        "container": {
            "cpu_us": after.cpu - before.cpu,
            "throttled_us": after.throttled - before.throttled,
            "memory_peak": memory_peak,
            "oom_kills": after.oom_kills,
        },
        "server": { "cpu_ns": after.server - before.server, "peak_rss": after.server_peak },
        "generator_cpu_s": generator,
        // What the rest of the machine did meanwhile, apart from low-priority work.
        "machine_cpu_s": machine,
    }))
}

pub(crate) struct Pod {
    /// The container's first process.
    pub(crate) first: u32,
    server: PathBuf,
    pub(crate) cgroup: PathBuf,
}

pub(crate) struct Reading {
    pub(crate) cpu: u64,
    throttled: u64,
    pub(crate) oom_kills: u64,
    pub(crate) server: u64,
    server_peak: u64,
}

impl Pod {
    /// The container in this network whose first process is not one of `known`.
    pub(crate) fn find(known: &[u32]) -> io::Result<Self> {
        let network = fs::read_link("/proc/self/ns/net")?;
        let own = std::process::id();
        let mut others = Vec::new();
        for entry in fs::read_dir("/proc")? {
            let path = entry?.path();
            // Not a process, one that has ended, or one of another container.
            if fs::read_link(path.join("ns/net")).is_ok_and(|other| other == network)
                && let Ok(status) = fs::read_to_string(path.join("status"))
                && let Some(process) = Process::parse(&status)
                && process.pid != own
                && !known.contains(&process.pid)
            {
                others.push(process);
            }
        }
        let (first, server) =
            server_of(&others).ok_or_else(|| io::Error::other("no server in this network"))?;
        let server = PathBuf::from(format!("/proc/{server}"));
        // The container's own view of its cgroup, which has the same path in every container.
        let cgroup = server.join("root/sys/fs/cgroup");
        Ok(Self {
            first,
            server,
            cgroup,
        })
    }

    pub(crate) fn read(&self) -> io::Result<Reading> {
        let cpu = fs::read_to_string(self.cgroup.join("cpu.stat"))?;
        let events = fs::read_to_string(self.cgroup.join("memory.events"))?;
        let status = fs::read_to_string(self.server.join("status"))?;
        Ok(Reading {
            cpu: field(&cpu, "usage_usec")?,
            throttled: field(&cpu, "throttled_usec").unwrap_or(0),
            oom_kills: field(&events, "oom_kill")?,
            server: thread_time(&self.server)?,
            server_peak: field(&status, "VmHWM:")? * 1024,
        })
    }
}

struct Process {
    pid: u32,
    parent: u32,
    name: String,
    /// Its number in its own container.
    inside: u32,
}

impl Process {
    fn parse(status: &str) -> Option<Self> {
        let words = |name| {
            status
                .lines()
                .find_map(|line| line.strip_prefix(name))
                .map(str::split_whitespace)
        };
        Some(Self {
            pid: words("Pid:")?.next()?.parse().ok()?,
            parent: words("PPid:")?.next()?.parse().ok()?,
            name: words("Name:")?.next()?.to_owned(),
            inside: words("NSpid:")?.next_back()?.parse().ok()?,
        })
    }
}

/// The first process of the container, and the server: the same, or the one that tini started there.
fn server_of(processes: &[Process]) -> Option<(u32, u32)> {
    let first = processes.iter().find(|process| process.inside == 1)?;
    if first.name != "tini" {
        return Some((first.pid, first.pid));
    }
    processes
        .iter()
        .filter(|process| process.parent == first.pid)
        .map(|process| process.pid)
        .min()
        .map(|server| (first.pid, server))
}

/// Nanoseconds the process's living threads have run. `stat` also has those that ended, but counts in
/// hundredths of a second, which is more than the server needs for a PDF.
fn thread_time(process: &Path) -> io::Result<u64> {
    let mut total = 0;
    for task in fs::read_dir(process.join("task"))? {
        // A thread may end between the listing and this read.
        let text = fs::read_to_string(task?.path().join("schedstat")).unwrap_or_default();
        total += text
            .split(' ')
            .next()
            .and_then(|time| time.parse::<u64>().ok())
            .unwrap_or(0);
    }
    Ok(total)
}

/// The number after `name` in a file of `name number` lines.
fn field(text: &str, name: &str) -> io::Result<u64> {
    text.lines()
        .find_map(|line| {
            let mut words = line.split_whitespace();
            (words.next()? == name).then(|| words.next()?.parse().ok())?
        })
        .ok_or_else(|| io::Error::other(format!("no {name}")))
}

/// Memory as Kubernetes counts it: without the page cache that the kernel could drop at once.
fn working_set(cgroup: &Path) -> io::Result<u64> {
    let current = fs::read_to_string(cgroup.join("memory.current"))?;
    let current: u64 = current.trim().parse().map_err(io::Error::other)?;
    let stat = fs::read_to_string(cgroup.join("memory.stat"))?;
    Ok(current.saturating_sub(field(&stat, "inactive_file")?))
}

pub(crate) struct MemorySampler {
    stop: Arc<AtomicBool>,
    thread: thread::JoinHandle<u64>,
}

impl MemorySampler {
    pub(crate) fn start(cgroup: PathBuf) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            let mut peak = 0;
            loop {
                peak = peak.max(working_set(&cgroup).unwrap_or(0));
                if stopped.load(Ordering::Relaxed) {
                    return peak;
                }
                thread::sleep(MEMORY_INTERVAL);
            }
        });
        Self { stop, thread }
    }

    pub(crate) fn stop(self) -> u64 {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.join().unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_whole_names_only() {
        let text = "usage_usec 12\nuser_usec 7\nVmHWM:\t  2048 kB\noom 1\noom_kill 3\n";
        assert_eq!(field(text, "usage_usec").unwrap(), 12);
        assert_eq!(field(text, "VmHWM:").unwrap(), 2048);
        assert_eq!(field(text, "oom_kill").unwrap(), 3);
        assert!(field(text, "usage").is_err());
    }

    #[test]
    fn finds_the_server_behind_tini() {
        let process = |pid, parent, inside, name: &str| {
            let status =
                format!("Name:\t{name}\nPid:\t{pid}\nPPid:\t{parent}\nNSpid:\t{pid}\t{inside}\n");
            Process::parse(&status).unwrap()
        };
        // The orphan 95 was adopted by tini after the server had started.
        let pod = [
            process(95, 80, 30, "chrome"),
            process(90, 87, 8, "chrome"),
            process(87, 80, 7, "reports-server"),
            process(80, 5, 1, "tini"),
        ];
        assert_eq!(server_of(&pod), Some((80, 87)));
        assert_eq!(server_of(&[process(80, 5, 1, "server")]), Some((80, 80)));
        assert_eq!(server_of(&pod[..2]), None);
    }
}
