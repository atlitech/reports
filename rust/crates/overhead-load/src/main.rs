//! The measuring side of `rust/bench`: a load generator that also reads the counters of the processes
//! it loads, and the small helpers those scripts need inside the Linux VM. Every command prints JSON.

#[cfg(test)]
mod delay;
mod duel;
mod http;
mod load;
mod pod;
mod processes;
mod speed;

use serde_json::json;
use std::collections::HashMap;
use std::error::Error;
use std::hint::black_box;
use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::str::FromStr;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const USAGE: &str = "usage: overhead-load COMMAND [--name value]...

  pod     One pod's life: ready, its first PDF, then load (needs --pid host, and the server started with
          --network container:<this one> after the first line of output).
          --body FILE --concurrency N --warmup S --duration S
  duel    Two servers that take turns under load (needs --pid host; server 0 on port 8080 and then server 1 on
          port 8081, both started with --network container:<this one>, each after its line of output).
          --body FILE --concurrency N --warmup S --turn S --blocks N (of turns A B B A)
  burn    Use one CPU for a wall-clock time. --seconds S
  speed   Print whether a mostly idle CPU is slower than a busy one. --seconds S";

type Failure = Box<dyn Error + Send + Sync>;

fn main() -> Result<(), Failure> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let Some((command, rest)) = arguments.split_first() else {
        return Err(USAGE.into());
    };
    let options = Options::parse(rest)?;
    match command.as_str() {
        "pod" => pod(&options)?,
        "duel" => duel(&options)?,
        "burn" => burn(Duration::from_secs_f64(options.get("seconds")?)),
        "speed" => println!("{}", speed::check(options.seconds("seconds")?)?),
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
        blocks: options.get("blocks")?,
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
