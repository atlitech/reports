//! CPU time and memory of the processes in this PID namespace, from `/proc`.
//!
//! The container runs with `--pid container:<server>`, so it sees the server's processes and reads
//! their counters microseconds from the requests they are matched with.

use serde::Serialize;
use std::collections::HashMap;
use std::fs;
use std::io;

/// `USER_HZ`, the unit of the times in `/proc/<pid>/stat`: 100 on every architecture Linux runs on now.
const TICKS_PER_SECOND: f64 = 100.0;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Stat {
    pub pid: u32,
    pub parent: u32,
    pub user: f64,
    pub system: f64,
    /// CPU time of children that exited and were waited for.
    pub reaped: f64,
    pub threads: u32,
    /// Clock ticks after boot; with the pid it identifies a process.
    pub started: u64,
}

impl Stat {
    fn parse(text: &str) -> Option<Self> {
        // The command name is in parentheses and may itself hold spaces and parentheses.
        let (start, rest) = text.rsplit_once(')')?;
        let fields: Vec<&str> = rest.split_whitespace().collect();
        let number = |index: usize| fields.get(index)?.parse::<f64>().ok();
        Some(Self {
            pid: start.split(' ').next()?.parse().ok()?,
            parent: fields.get(1)?.parse().ok()?,
            user: number(11)? / TICKS_PER_SECOND,
            system: number(12)? / TICKS_PER_SECOND,
            reaped: (number(13)? + number(14)?) / TICKS_PER_SECOND,
            threads: fields.get(17)?.parse().ok()?,
            started: fields.get(19)?.parse().ok()?,
        })
    }

    pub(crate) fn read(pid: &str) -> io::Result<Self> {
        Self::parse(&fs::read_to_string(format!("/proc/{pid}/stat"))?)
            .ok_or_else(|| io::Error::other("unreadable /proc stat"))
    }

    pub(crate) fn cpu(&self) -> f64 {
        self.user + self.system
    }
}

/// The server and the browser it launched.
#[derive(Clone, Debug)]
pub(crate) struct Tree {
    pub server: Stat,
    pub browser: Vec<Stat>,
}

impl Tree {
    /// Reads the tree under PID 1, which is tini in every image under test.
    pub(crate) fn read() -> io::Result<Self> {
        let stats = fs::read_dir("/proc")?
            .filter_map(|entry| Stat::read(entry.ok()?.file_name().to_str()?).ok())
            .collect();
        Self::from(stats).ok_or_else(|| io::Error::other("no server under PID 1"))
    }

    fn from(stats: Vec<Stat>) -> Option<Self> {
        // The first child of PID 1. Later ones are orphans of the browser, which PID 1 adopts.
        let server = stats
            .iter()
            .filter(|stat| stat.parent == 1)
            .min_by_key(|stat| stat.pid)?
            .clone();
        let parents: HashMap<u32, u32> = stats.iter().map(|stat| (stat.pid, stat.parent)).collect();
        let below_init = |mut pid: u32| {
            while let Some(&parent) = parents.get(&pid) {
                if parent == 1 {
                    return true;
                }
                pid = parent;
            }
            false
        };
        let browser = stats
            .into_iter()
            .filter(|stat| stat.pid != server.pid && below_init(stat.pid))
            .collect();
        Some(Self { server, browser })
    }

    /// CPU time of the browser's processes, those that have exited included.
    pub(crate) fn browser_cpu(&self) -> f64 {
        self.browser
            .iter()
            .map(|stat| stat.cpu() + stat.reaped)
            .sum()
    }

    /// The browser's main process, to notice that it was replaced.
    pub(crate) fn browser_identity(&self) -> Option<(u32, u64)> {
        self.browser
            .iter()
            .filter(|stat| stat.parent == self.server.pid)
            .map(|stat| (stat.pid, stat.started))
            .min()
    }
}

/// CPU time the whole machine has spent working, idle-priority work included: `/proc/stat` is not confined to the container.
pub(crate) fn machine_busy() -> io::Result<f64> {
    let text = fs::read_to_string("/proc/stat")?;
    busy(&text).ok_or_else(|| io::Error::other("unreadable /proc/stat"))
}

fn busy(text: &str) -> Option<f64> {
    let line = text.lines().next()?.strip_prefix("cpu ")?;
    let times: Option<Vec<f64>> = line.split_whitespace().map(|n| n.parse().ok()).collect();
    // user nice system idle iowait irq softirq steal; guest time is already part of user time.
    let times = times?;
    let idle = times.get(3)? + times.get(4)?;
    Some((times.iter().take(8).sum::<f64>() - idle) / TICKS_PER_SECOND)
}

/// The part of it that ran at a low priority, as compare.py's spinners do.
pub(crate) fn machine_nice() -> io::Result<f64> {
    let text = fs::read_to_string("/proc/stat")?;
    nice(&text).ok_or_else(|| io::Error::other("unreadable /proc/stat"))
}

fn nice(text: &str) -> Option<f64> {
    let line = text.lines().next()?.strip_prefix("cpu ")?;
    Some(line.split_whitespace().nth(1)?.parse::<f64>().ok()? / TICKS_PER_SECOND)
}

/// The machine's one-minute load average.
pub(crate) fn load_average() -> Option<f64> {
    fs::read_to_string("/proc/loadavg")
        .ok()?
        .split(' ')
        .next()?
        .parse()
        .ok()
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub(crate) struct Memory {
    pub rss: u64,
    pub pss: u64,
    pub anonymous: u64,
    /// The highest `rss` since the process started (`VmHWM`).
    pub peak_rss: u64,
}

impl Memory {
    pub(crate) fn read(pid: u32) -> io::Result<Self> {
        let rollup = fs::read_to_string(format!("/proc/{pid}/smaps_rollup"))?;
        let status = fs::read_to_string(format!("/proc/{pid}/status"))?;
        Ok(Self {
            rss: kilobytes(&rollup, "Rss:"),
            pss: kilobytes(&rollup, "Pss:"),
            anonymous: kilobytes(&rollup, "Anonymous:"),
            peak_rss: kilobytes(&status, "VmHWM:"),
        })
    }

    pub(crate) fn sum<'a>(stats: impl IntoIterator<Item = &'a Stat>) -> Self {
        stats
            .into_iter()
            // A process may exit between the listing and this read.
            .filter_map(|stat| Self::read(stat.pid).ok())
            .fold(Self::default(), |total, one| Self {
                rss: total.rss + one.rss,
                pss: total.pss + one.pss,
                anonymous: total.anonymous + one.anonymous,
                peak_rss: total.peak_rss + one.peak_rss,
            })
    }
}

/// The value of `name` in a `/proc` file of `Name: 123 kB` lines, in bytes.
fn kilobytes(text: &str, name: &str) -> u64 {
    text.lines()
        .find_map(|line| line.strip_prefix(name))
        .and_then(|value| value.split_whitespace().next()?.parse::<u64>().ok())
        .unwrap_or(0)
        * 1024
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(pid: u32, parent: u32) -> Stat {
        Stat {
            pid,
            parent,
            user: 1.0,
            system: 0.5,
            reaped: 0.25,
            threads: 1,
            started: 0,
        }
    }

    #[test]
    fn parses_a_stat_line_with_an_awkward_name() {
        let line = "42 (a) b (c) S 7 42 42 0 -1 4194304 100 200 0 0 250 50 30 20 20 0 12 0 987654 1000 200";
        let stat = Stat::parse(line).unwrap();
        assert_eq!(
            (stat.pid, stat.parent, stat.threads, stat.started),
            (42, 7, 12, 987_654)
        );
        assert!((stat.cpu() - 3.0).abs() < 1e-9 && (stat.reaped - 0.5).abs() < 1e-9);
    }

    #[test]
    fn separates_the_server_the_browser_and_strangers() {
        // 7 is the server, 20 its browser, 21 a renderer, 30 an orphan tini adopted, 40 this tool.
        let tree = Tree::from(vec![
            stat(1, 0),
            stat(30, 1),
            stat(7, 1),
            stat(21, 20),
            stat(20, 7),
            stat(40, 0),
        ])
        .unwrap();
        assert_eq!(tree.server.pid, 7);
        let mut browser: Vec<u32> = tree.browser.iter().map(|stat| stat.pid).collect();
        browser.sort_unstable();
        assert_eq!(browser, [20, 21, 30]);
        assert!((tree.browser_cpu() - 5.25).abs() < 1e-9);
        assert_eq!(tree.browser_identity(), Some((20, 0)));
    }

    #[test]
    fn busy_time_leaves_out_idling_and_guests() {
        let text = "cpu  100 20 30 4000 500 6 7 8 90 9\ncpu0 1 2 3 4\n";
        assert!((busy(text).unwrap() - 1.71).abs() < 1e-9);
        assert!((nice(text).unwrap() - 0.2).abs() < 1e-9);
    }

    #[test]
    fn reads_kilobytes() {
        let text = "Rss:   100 kB\nPss:\t 12 kB\nPss_Anon: 3 kB\n";
        assert_eq!(kilobytes(text, "Pss:"), 12 * 1024);
        assert_eq!(kilobytes(text, "VmHWM:"), 0);
    }
}
