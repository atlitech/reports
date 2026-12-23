//! The measuring side of `rust/bench`: a load generator that also reads the counters of the processes
//! it loads, and the small helpers `run.py` needs inside the Linux VM. Every command prints JSON.

mod delay;
mod duel;
mod http;
mod load;
mod pod;
mod processes;
mod speed;

use processes::{Memory, Stat, Tree};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::error::Error;
use std::hint::black_box;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const USAGE: &str = "usage: overhead-load COMMAND [--name value]...

  run     Load a server, and measure it when --processes 1 (needs --pid container:<server>).
          --url --body FILE --concurrency N --warmup S --duration S
          [--ready PATH] [--expect-bytes N] [--settle S] [--processes 1]
  pod     One pod's life: ready, its first PDF, then load (needs --pid host, and the server started with
          --network container:<this one> after the first line of output).
          --body FILE --concurrency N --warmup S --duration S
  duel    Two servers that take turns under load (needs --pid host; server 0 on port 8080 and then server 1 on
          port 8081, both started with --network container:<this one>, each after its line of output).
          --body FILE --concurrency N --warmup S --turn S --duration S
  sample  Print CPU time and memory of the server and its browser (needs --pid container:<server>).
  probe   Print when each path first answers 200 (needs --network container:<namespace>).
          --port N --paths /a,/b --timeout S
  burn    Use one CPU for a wall-clock time. --seconds S
  speed   Print whether a mostly idle CPU is slower than a busy one. --seconds S
  delay   Serve a fixed body after a fixed delay. --port N --delay-ms N --bytes N";

type Failure = Box<dyn Error + Send + Sync>;

fn main() -> Result<(), Failure> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let Some((command, rest)) = arguments.split_first() else {
        return Err(USAGE.into());
    };
    let options = Options::parse(rest)?;
    match command.as_str() {
        "run" => println!("{}", run(&options)?),
        "pod" => pod(&options)?,
        "duel" => duel(&options)?,
        "sample" => println!("{}", describe(&Tree::read()?)),
        "probe" => probe(&options)?,
        "burn" => burn(Duration::from_secs_f64(options.get("seconds")?)),
        "speed" => println!("{}", speed::check(options.seconds("seconds")?)?),
        "delay" => {
            let listener = TcpListener::bind(("0.0.0.0", options.get("port")?))?;
            let wait = Duration::from_millis(options.get("delay-ms")?);
            delay::serve(&listener, wait, options.get("bytes")?);
        }
        _ => return Err(USAGE.into()),
    }
    Ok(())
}

struct Options(HashMap<String, String>);

impl Options {
    fn parse(arguments: &[String]) -> Result<Self, Failure> {
        let mut options = HashMap::new();
        for pair in arguments.chunks(2) {
            let [name, value] = pair else {
                return Err(format!("{} has no value\n{USAGE}", pair[0]).into());
            };
            let name = name.strip_prefix("--").ok_or(USAGE)?;
            options.insert(name.to_owned(), value.clone());
        }
        Ok(Self(options))
    }

    fn get<T: FromStr>(&self, name: &str) -> Result<T, Failure> {
        self.find(name)?
            .ok_or_else(|| format!("--{name} is required\n{USAGE}").into())
    }

    fn find<T: FromStr>(&self, name: &str) -> Result<Option<T>, Failure> {
        match self.0.get(name) {
            None => Ok(None),
            Some(value) => match value.parse() {
                Ok(value) => Ok(Some(value)),
                Err(_) => Err(format!("--{name} {value} is not valid").into()),
            },
        }
    }

    fn seconds(&self, name: &str) -> Result<Duration, Failure> {
        Ok(Duration::from_secs_f64(self.find(name)?.unwrap_or(0.0)))
    }
}

fn run(options: &Options) -> Result<Value, Failure> {
    let target = http::Target::parse(&options.get::<String>("url")?)
        .ok_or("--url must be http://host:port/path")?;
    let body = std::fs::read(options.get::<String>("body")?)?;
    let plan = Arc::new(load::Plan {
        request: http::request(&target, &body),
        target,
        expected_bytes: options.find("expect-bytes")?,
        concurrency: options.get("concurrency")?,
    });
    if let Some(path) = options.find::<String>("ready")? {
        wait_for(&plan.target.address, &path, Duration::from_secs(60))?;
    }
    let watched = options.find::<u8>("processes")? == Some(1);

    let warmup = load::run(&plan, options.seconds("warmup")?);
    if !watched {
        let measured = load::run(&plan, options.seconds("duration")?);
        return Ok(json!({ "warmup": warmup, "measured": measured }));
    }

    let before = Tree::read()?;
    let own_before = Stat::read("self")?;
    let machine_before = processes::machine_busy()?;
    let sampler = PssSampler::start(before.server.pid);
    let measured = load::run(&plan, options.seconds("duration")?);
    let machine_after = processes::machine_busy()?;
    let own_after = Stat::read("self")?;
    let after = Tree::read()?;
    let peak_pss = sampler.stop();
    let loaded = describe(&after);
    thread::sleep(options.seconds("settle")?);
    let settled = Tree::read()?;

    Ok(json!({
        "warmup": warmup,
        "measured": measured,
        "server": {
            "cpu_s": after.server.cpu() - before.server.cpu(),
            "user_s": after.server.user - before.server.user,
            "system_s": after.server.system - before.server.system,
            // Background work the requests left behind, such as garbage collection.
            "cpu_settling_s": settled.server.cpu() - after.server.cpu(),
            "peak_pss_sampled": peak_pss,
        },
        "browser": {
            "cpu_s": after.browser_cpu() - before.browser_cpu(),
            "replaced": before.browser_identity() != after.browser_identity(),
        },
        "generator": { "cpu_s": own_after.cpu() - own_before.cpu() },
        // All CPU time the Linux machine spent, to see what else ran during the phase.
        "machine": { "cpu_s": machine_after - machine_before, "load": processes::load_average() },
        "loaded": loaded,
        "settled": describe(&settled),
    }))
}

fn duel(options: &Options) -> Result<(), Failure> {
    let body = std::fs::read(options.get::<String>("body")?)?;
    let concurrency = options.get("concurrency")?;
    let plan = |port: u16| {
        let target = http::Target::parse(&format!("http://127.0.0.1:{port}/convert"))?;
        Some(load::Plan {
            request: http::request(&target, &body),
            target,
            expected_bytes: None,
            concurrency,
        })
    };
    let plans = [plan(8080).ok_or(USAGE)?, plan(8081).ok_or(USAGE)?];
    let turns = duel::Turns {
        warmup: options.seconds("warmup")?,
        turn: options.seconds("turn")?,
        total: options.seconds("duration")?,
    };
    let result = duel::fight(plans, &turns, |side| {
        println!("{}", json!({ "event": "start", "side": side }));
    })?;
    println!("{result}");
    Ok(())
}

fn pod(options: &Options) -> Result<(), Failure> {
    let target = http::Target::parse("http://127.0.0.1:8080/convert").ok_or(USAGE)?;
    let body = std::fs::read(options.get::<String>("body")?)?;
    let plan = load::Plan {
        request: http::request(&target, &body),
        target,
        expected_bytes: None,
        concurrency: options.get("concurrency")?,
    };
    println!("{}", json!({ "event": "waiting" }));
    let life = pod::live(
        plan,
        options.seconds("warmup")?,
        options.seconds("duration")?,
    )?;
    println!("{life}");
    Ok(())
}

fn describe(tree: &Tree) -> Value {
    json!({
        "server": {
            "pid": tree.server.pid,
            "cpu_s": tree.server.cpu(),
            "threads": tree.server.threads,
            "memory": Memory::sum([&tree.server]),
        },
        "browser": {
            "processes": tree.browser.len(),
            "cpu_s": tree.browser_cpu(),
            "memory": Memory::sum(&tree.browser),
        },
    })
}

/// Follows the server's PSS during a phase. The kernel records the peak of RSS itself, but not of PSS;
/// once a second is seldom enough not to disturb the server, whose page tables each reading walks.
struct PssSampler {
    stop: Arc<AtomicBool>,
    thread: thread::JoinHandle<u64>,
}

impl PssSampler {
    fn start(pid: u32) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = thread::spawn(move || {
            let mut peak = 0;
            loop {
                peak = peak.max(Memory::read(pid).map_or(0, |memory| memory.pss));
                if stopped.load(Ordering::Relaxed) {
                    return peak;
                }
                thread::park_timeout(Duration::from_secs(1));
            }
        });
        Self { stop, thread }
    }

    fn stop(self) -> u64 {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.thread().unpark();
        self.thread.join().unwrap_or(0)
    }
}

/// Polls each path every millisecond, in order, and prints the wall-clock time of its first 200.
fn probe(options: &Options) -> Result<(), Failure> {
    let address = format!("127.0.0.1:{}", options.get::<u16>("port")?);
    let timeout = options.seconds("timeout")?;
    println!(
        "{}",
        json!({ "event": "probing", "unix_s": unix_seconds() })
    );
    for path in options.get::<String>("paths")?.split(',') {
        wait_for(&address, path, timeout)?;
        println!("{}", json!({ "event": path, "unix_s": unix_seconds() }));
    }
    Ok(())
}

/// Polls `path` every millisecond until it answers 200.
fn wait_for(address: &str, path: &str, timeout: Duration) -> Result<(), Failure> {
    let deadline = Instant::now() + timeout;
    while !answers(address, path).unwrap_or(false) {
        if Instant::now() > deadline {
            return Err(format!("{address}{path} did not answer 200 in time").into());
        }
        thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

fn unix_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn answers(address: &str, path: &str) -> std::io::Result<bool> {
    let mut stream = TcpStream::connect(address)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes())?;
    let mut head = [0; 12];
    stream.read_exact(&mut head)?;
    Ok(&head[9..] == b"200")
}

fn burn(duration: Duration) {
    let started = Instant::now();
    let mut state = 1_u64;
    while started.elapsed() < duration {
        for _ in 0..10_000 {
            state = black_box(state.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1));
        }
    }
}
