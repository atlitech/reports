mod collector;
mod devtools;
mod engine;
mod http;
mod pdf;
mod script;

use std::time::{Duration, Instant};

pub(crate) use collector::Collector;
pub(crate) use devtools::{Answer, FakeDevTools, PDF};
pub(crate) use engine::TestEngine;
pub(crate) use http::HttpServer;
pub(crate) use pdf::{count_pages, is_pdf, title};
pub(crate) use script::FakeBrowser;

use crate::devtools::Message;

/// Generous, because the machine may be busy with other things.
pub(crate) const LONG: Duration = Duration::from_secs(30);

/// chrome-headless-shell 154's last words when a container denies it user namespaces.
pub(crate) const NO_USABLE_SANDBOX: &str = "[1002/231009.649502:FATAL:content/browser/zygote_host/zygote_host_impl_linux.cc:129] No usable sandbox! If you are running on Ubuntu 23.10+ or another Linux distro that has disabled unprivileged user namespaces with AppArmor, see https://chromium.googlesource.com/chromium/src/+/main/docs/security/apparmor-userns-restrictions.md. Otherwise see https://chromium.googlesource.com/chromium/src/+/main/docs/linux/suid_sandbox_development.md for more information on developing with the (older) SUID sandbox. If you want to live dangerously and need an immediate workaround, you can try using --no-sandbox.";

pub(crate) fn message(method: &'static str) -> Message {
    Message::detached(method)
}

/// Waits until `condition` holds, and fails the test if it does not in time.
#[track_caller]
pub(crate) fn eventually(
    what: &str,
    mut condition: impl FnMut() -> bool,
) -> impl Future<Output = ()> {
    let caller = std::panic::Location::caller();
    async move {
        let started = Instant::now();
        while !condition() {
            assert!(started.elapsed() < LONG, "{caller}: never happened: {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// The command lines of running processes that mention `text`, a profile directory for example.
pub(crate) fn processes_mentioning(text: &str) -> Vec<String> {
    let output = std::process::Command::new("ps")
        .args(["-axo", "pid=,command="])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.contains(text))
        .map(str::to_owned)
        .collect()
}
