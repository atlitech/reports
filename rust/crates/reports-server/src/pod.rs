//! What the pod itself uses: CPU and memory of the server and of the browser's processes by type, and the
//! container's memory limit, throttling, and kills. Read from `/proc` and the cgroup when metrics are
//! collected, so conversions pay nothing for it.

use std::{
    collections::HashMap,
    fs,
    path::Path,
    sync::{Mutex, PoisonError},
};

use opentelemetry::{KeyValue, metrics::Meter};

/// `USER_HZ`: 100 on every architecture Linux runs on now.
const TICKS_PER_SECOND: f64 = 100.0;
const CGROUP: &str = "/sys/fs/cgroup";

/// The kinds of process a pod has, and so the values of `process.type`.
const TYPES: [&str; 6] = ["server", "browser", "renderer", "gpu", "utility", "zygote"];
const RENDERER: usize = 2;

/// A process of the server or its browser that is alive.
struct Process {
    pid: u32,
    /// In ticks since the machine started. IDs come again, but not with the same start.
    started: u64,
    /// An index into `TYPES`.
    kind: usize,
    cpu: f64,
}

/// The server, whose ID is `server`, and its descendants.
fn processes(server: u32) -> Vec<Process> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let stats: Vec<Stat> = entries
        .filter_map(|entry| parse_stat(&fs::read_to_string(entry.ok()?.path().join("stat")).ok()?))
        .collect();
    descendants(&stats, server, |pid| {
        fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default()
    })
}

fn descendants(stats: &[Stat], server: u32, command: impl Fn(u32) -> Vec<u8>) -> Vec<Process> {
    let parents: HashMap<u32, u32> = stats.iter().map(|one| (one.pid, one.parent)).collect();
    let belongs = |mut pid: u32| loop {
        if pid == server {
            return true;
        }
        match parents.get(&pid) {
            Some(&parent) if parent != 0 => pid = parent,
            _ => return false,
        }
    };
    stats
        .iter()
        .filter(|one| belongs(one.pid))
        .map(|one| Process {
            pid: one.pid,
            started: one.started,
            kind: if one.pid == server {
                0
            } else {
                kind_of(&command(one.pid))
            },
            cpu: one.cpu,
        })
        .collect()
}

/// CPU time by type, in seconds, from one collection to the next.
///
/// A renderer lives for one conversion and is mostly gone at the next collection. Where its time went then
/// depends on who reaped it: the zygote that started it, or, once its browser has ended, the server or the
/// container's first process, together with the browser's own. So the kernel's sums over children count some
/// time twice and lose other. The container's own total does neither: what no other process has used is the
/// renderers', and with it the last moments of processes that ended since the last collection.
#[derive(Default)]
struct CpuTime {
    /// What each process had used when it was last seen.
    seen: HashMap<(u32, u64), f64>,
    by_type: [f64; TYPES.len()],
}

impl CpuTime {
    /// `container` is its total, or `None` outside one: then only renderers that were seen count.
    fn collect(&mut self, processes: &[Process], container: Option<f64>) -> [f64; TYPES.len()] {
        let mut seen = HashMap::with_capacity(processes.len());
        for one in processes {
            let id = (one.pid, one.started);
            let before = self.seen.get(&id).copied().unwrap_or(0.0);
            if one.kind != RENDERER || container.is_none() {
                self.by_type[one.kind] += (one.cpu - before).max(0.0);
            }
            seen.insert(id, one.cpu.max(before));
        }
        self.seen = seen;
        if let Some(container) = container {
            let others = self.by_type.iter().sum::<f64>() - self.by_type[RENDERER];
            // The two clocks differ by a few milliseconds, and a counter must not fall.
            self.by_type[RENDERER] = self.by_type[RENDERER].max(container - others);
        }
        self.by_type
    }
}

/// Memory of the processes' own by type, in bytes: what they would give back by exiting. File pages, which
/// are shared and can be read again, are left out.
fn memory(processes: &[Process]) -> [u64; TYPES.len()] {
    let mut memory = [0; TYPES.len()];
    for one in processes {
        let status = fs::read_to_string(format!("/proc/{}/status", one.pid)).unwrap_or_default();
        memory[one.kind] += own_memory(&status);
    }
    memory
}

/// The CPU time of everything that ever ran in the container. The machine's own cgroup, which a server
/// without a container sees, has no type.
fn container_cpu() -> Option<f64> {
    if !Path::new(CGROUP).join("cgroup.type").exists() {
        return None;
    }
    #[expect(clippy::cast_precision_loss, reason = "exact for 285 years")]
    cgroup("cpu.stat", Some("usage_usec")).map(|used| used as f64 / 1e6)
}

struct Stat {
    pid: u32,
    parent: u32,
    cpu: f64,
    started: u64,
}

fn parse_stat(text: &str) -> Option<Stat> {
    // The command name is in parentheses and may itself hold spaces and parentheses.
    let (start, rest) = text.rsplit_once(')')?;
    // The first of these is the third field of proc(5).
    let fields: Vec<&str> = rest.split_ascii_whitespace().collect();
    let ticks = |field: usize| fields.get(field - 3)?.parse::<f64>().ok();
    Some(Stat {
        pid: start.split(' ').next()?.parse().ok()?,
        parent: fields.get(4 - 3)?.parse().ok()?,
        cpu: (ticks(14)? + ticks(15)?) / TICKS_PER_SECOND,
        started: fields.get(22 - 3)?.parse().ok()?,
    })
}

fn kind_of(command: &[u8]) -> usize {
    let text = String::from_utf8_lossy(command);
    let kind = text
        .split(['\0', ' '])
        .find_map(|argument| argument.strip_prefix("--type="));
    match kind {
        None => 1,
        Some("renderer") => RENDERER,
        Some("gpu-process") => 3,
        Some("zygote") => 5,
        Some(_) => 4,
    }
}

fn own_memory(status: &str) -> u64 {
    status
        .lines()
        .filter_map(|line| {
            line.strip_prefix("RssAnon:")
                .or_else(|| line.strip_prefix("RssShmem:"))
        })
        .filter_map(|value| value.split_whitespace().next()?.parse::<u64>().ok())
        .sum::<u64>()
        * 1024
}

/// A number from a cgroup file: the whole file, or the line that starts with `key`.
fn cgroup(file: &str, key: Option<&str>) -> Option<u64> {
    let text = fs::read_to_string(format!("{CGROUP}/{file}")).ok()?;
    match key {
        // `max`, for no limit, is not a number.
        None => text.trim().parse().ok(),
        Some(key) => text.lines().find_map(|line| {
            line.strip_prefix(key)?
                .strip_prefix(' ')?
                .trim()
                .parse()
                .ok()
        }),
    }
}

/// Registers the pod's instruments. Their callbacks run on the thread that collects.
pub(crate) fn observe(meter: &Meter) {
    let server = std::process::id();
    let cpu = Mutex::new(CpuTime::default());
    meter
        .f64_observable_counter("atli.reports.process.cpu.time")
        .with_unit("s")
        .with_description("CPU time of the server and of the browser's processes, by type.")
        .with_callback(move |observer| {
            let mut cpu = cpu.lock().unwrap_or_else(PoisonError::into_inner);
            let processes = processes(server);
            for (seconds, kind) in cpu.collect(&processes, container_cpu()).iter().zip(TYPES) {
                observer.observe(*seconds, &[KeyValue::new("process.type", kind)]);
            }
        })
        .build();
    meter
        .u64_observable_gauge("atli.reports.process.memory")
        .with_unit("By")
        .with_description("Memory only these processes hold, without file pages, by type.")
        .with_callback(move |observer| {
            for (bytes, kind) in memory(&processes(server)).iter().zip(TYPES) {
                observer.observe(*bytes, &[KeyValue::new("process.type", kind)]);
            }
        })
        .build();
    meter
        .u64_observable_gauge("atli.reports.container.memory.working_set")
        .with_unit("By")
        .with_description(
            "Memory the container could not give back, which the kernel holds against its limit.",
        )
        .with_callback(|observer| {
            if let (Some(current), Some(inactive)) = (
                cgroup("memory.current", None),
                cgroup("memory.stat", Some("inactive_file")),
            ) {
                observer.observe(current.saturating_sub(inactive), &[]);
            }
        })
        .build();
    // Without a limit there is no series.
    meter
        .u64_observable_gauge("atli.reports.container.memory.limit")
        .with_unit("By")
        .with_description("The container's memory limit.")
        .with_callback(|observer| {
            if let Some(limit) = cgroup("memory.max", None) {
                observer.observe(limit, &[]);
            }
        })
        .build();
    meter
        .f64_observable_counter("atli.reports.container.cpu.throttled")
        .with_unit("s")
        .with_description("Time the container's CPU limit held its threads back.")
        .with_callback(|observer| {
            if let Some(throttled) = cgroup("cpu.stat", Some("throttled_usec")) {
                #[expect(clippy::cast_precision_loss, reason = "exact for 285 years")]
                observer.observe(throttled as f64 / 1e6, &[]);
            }
        })
        .build();
    meter
        .u64_observable_counter("atli.reports.container.oom_kills")
        .with_unit("{process}")
        .with_description("Processes the kernel killed because the container was out of memory.")
        .with_callback(|observer| {
            if let Some(kills) = cgroup("memory.events", Some("oom_kill")) {
                observer.observe(kills, &[]);
            }
        })
        .build();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stat_line_with_an_awkward_name_is_read() {
        let line = "42 (a) b (c) S 7 42 42 0 -1 4194304 100 200 0 0 250 50 30 20 20 0 12 0 987654 1000 200";
        let stat = parse_stat(line).unwrap();
        assert_eq!((stat.pid, stat.parent, stat.started), (42, 7, 987_654));
        assert!((stat.cpu - 3.0).abs() < 1e-9);
    }

    /// `pod_recycling.txt` is a pod under load whose browser was replaced after every 20 conversions: each
    /// process's type and the first 22 fields of its `/proc/<pid>/stat`, then the container's total.
    #[test]
    fn cpu_time_adds_up_to_the_containers_and_never_falls_while_browsers_come_and_go() {
        const SERVER: u32 = 6;
        let mut cpu = CpuTime::default();
        let mut before = [0.0; TYPES.len()];
        let mut browsers = std::collections::HashSet::new();
        let recording = include_str!("pod_recycling.txt");
        for moment in recording.split("== ").skip(1) {
            let mut commands = HashMap::new();
            let (mut stats, mut total) = (Vec::new(), 0.0);
            for line in moment.lines().skip(1) {
                if let Some(used) = line.strip_prefix("usage ") {
                    total = used.parse::<f64>().unwrap() / 1e6;
                } else {
                    let (command, stat) = line.split_once('|').unwrap();
                    let stat = parse_stat(stat).unwrap();
                    commands.insert(stat.pid, command.as_bytes().to_vec());
                    stats.push(stat);
                }
            }
            let processes = descendants(&stats, SERVER, |pid| commands[&pid].clone());
            browsers.extend(
                processes
                    .iter()
                    .filter(|one| one.kind == 1)
                    .map(|one| one.pid),
            );
            let now = cpu.collect(&processes, Some(total));
            assert!(
                (now.iter().sum::<f64>() - total).abs() < 0.02,
                "{now:?} {total}"
            );
            for (kind, (before, now)) in TYPES.iter().zip(before.iter().zip(now)) {
                assert!(now >= *before, "{kind} fell from {before} to {now}");
            }
            before = now;
        }
        assert_eq!(browsers.len(), 3);
        // 65 conversions of an invoice. The server's own children had used 1.08 s by then, renderers included.
        let [server, browser, renderer, ..] = before;
        assert!(
            server < 0.2 && browser < 0.9 && renderer > 2.0,
            "{before:?}"
        );
    }

    #[test]
    fn a_process_id_that_comes_again_is_another_process() {
        let mut cpu = CpuTime::default();
        let process = |started, cpu| Process {
            pid: 9,
            started,
            kind: 1,
            cpu,
        };
        cpu.collect(&[process(1, 5.0)], None);
        let now = cpu.collect(&[process(2, 1.0)], None);
        assert!((now[1] - 6.0).abs() < 1e-9);
    }

    #[test]
    fn chrome_processes_are_told_apart_by_their_type_argument() {
        for (command, kind) in [
            ("/opt/chrome\0--headless\0", "browser"),
            ("/opt/chrome --type=renderer --lang=en", "renderer"),
            ("/opt/chrome\0--type=gpu-process\0", "gpu"),
            ("/opt/chrome\0--type=utility\0", "utility"),
            ("/opt/chrome\0--type=zygote\0", "zygote"),
        ] {
            assert_eq!(TYPES[kind_of(command.as_bytes())], kind);
        }
    }

    #[test]
    fn own_memory_leaves_files_out() {
        let status = "VmRSS:\t100 kB\nRssAnon:\t   10 kB\nRssFile:\t 80 kB\nRssShmem:\t 2 kB\n";
        assert_eq!(own_memory(status), 12 * 1024);
    }
}
