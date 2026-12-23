//! What the pod itself uses: CPU and memory of the server and of the browser's processes by type, and the
//! container's memory limit, throttling, and kills. Read from `/proc` and the cgroup when metrics are
//! collected, so conversions pay nothing for it.

use std::{collections::HashMap, fs};

use opentelemetry::{KeyValue, metrics::Meter};

/// `USER_HZ`: 100 on every architecture Linux runs on now.
const TICKS_PER_SECOND: f64 = 100.0;
const CGROUP: &str = "/sys/fs/cgroup";

/// The kinds of process a pod has, and so the values of `process.type`.
const TYPES: [&str; 6] = ["server", "browser", "renderer", "gpu", "utility", "zygote"];

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(crate) struct Usage {
    pub(crate) cpu_seconds: f64,
    /// Memory of the process's own: what it would give back by exiting. File pages, which are shared and
    /// can be read again, are left out.
    pub(crate) memory_bytes: u64,
}

struct Process {
    pid: u32,
    parent: u32,
    cpu: f64,
    /// CPU time of children that exited.
    reaped: f64,
}

/// Usage by process type, in the order of `TYPES`.
///
/// A renderer lives for one conversion and is gone at the next collection. Its CPU time is then in the
/// zygote that started it, whose only other children are the GPU process and more zygotes, so what a zygote
/// has reaped counts as the renderers'.
pub(crate) fn processes() -> [Usage; TYPES.len()] {
    let mut usage = [Usage::default(); TYPES.len()];
    let Ok(entries) = fs::read_dir("/proc") else {
        return usage;
    };
    let processes: Vec<Process> = entries
        .filter_map(|entry| parse_stat(&fs::read_to_string(entry.ok()?.path().join("stat")).ok()?))
        .collect();
    let parents: HashMap<u32, u32> = processes.iter().map(|one| (one.pid, one.parent)).collect();
    let server = std::process::id();
    for one in &processes {
        let mut ancestor = one.pid;
        while ancestor != server {
            match parents.get(&ancestor) {
                Some(&parent) if parent != 0 => ancestor = parent,
                _ => break,
            }
        }
        if ancestor != server {
            continue;
        }
        let kind = if one.pid == server {
            0
        } else {
            let command = fs::read(format!("/proc/{}/cmdline", one.pid)).unwrap_or_default();
            kind_of(&command)
        };
        usage[kind].cpu_seconds += one.cpu;
        // The server has reaped earlier browsers.
        usage[if kind == 5 { 2 } else { kind.max(1) }].cpu_seconds += one.reaped;
        let status = fs::read_to_string(format!("/proc/{}/status", one.pid)).unwrap_or_default();
        usage[kind].memory_bytes += own_memory(&status);
    }
    usage
}

fn parse_stat(text: &str) -> Option<Process> {
    // The command name is in parentheses and may itself hold spaces and parentheses.
    let (start, rest) = text.rsplit_once(')')?;
    let mut fields = rest.split_ascii_whitespace();
    let parent = fields.nth(1)?.parse().ok()?;
    let mut ticks = fields.skip(9).map_while(|field| field.parse::<f64>().ok());
    let mut two = || Some((ticks.next()? + ticks.next()?) / TICKS_PER_SECOND);
    Some(Process {
        pid: start.split(' ').next()?.parse().ok()?,
        parent,
        cpu: two()?,
        reaped: two()?,
    })
}

fn kind_of(command: &[u8]) -> usize {
    let text = String::from_utf8_lossy(command);
    let kind = text
        .split(['\0', ' '])
        .find_map(|argument| argument.strip_prefix("--type="));
    match kind {
        None => 1,
        Some("renderer") => 2,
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
    meter
        .f64_observable_counter("atli.reports.process.cpu.time")
        .with_unit("s")
        .with_description("CPU time of the server and of the browser's processes, by type.")
        .with_callback(|observer| {
            for (usage, kind) in processes().iter().zip(TYPES) {
                observer.observe(usage.cpu_seconds, &[KeyValue::new("process.type", kind)]);
            }
        })
        .build();
    meter
        .u64_observable_gauge("atli.reports.process.memory")
        .with_unit("By")
        .with_description("Memory only these processes hold, without file pages, by type.")
        .with_callback(|observer| {
            for (usage, kind) in processes().iter().zip(TYPES) {
                observer.observe(usage.memory_bytes, &[KeyValue::new("process.type", kind)]);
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
        let process = parse_stat(line).unwrap();
        assert_eq!((process.pid, process.parent), (42, 7));
        assert!((process.cpu - 3.0).abs() < 1e-9 && (process.reaped - 0.5).abs() < 1e-9);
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
