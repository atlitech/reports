use std::{
    collections::VecDeque,
    env,
    fs::File,
    io,
    os::unix::{fs::PermissionsExt, net::UnixStream, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

#[cfg(target_os = "linux")]
use crate::options::MEBIBYTE;
use command_fds::{CommandFdExt, FdMapping};
#[cfg(target_os = "linux")]
use rustix::process::{Resource, Rlimit, getrlimit, prlimit, setrlimit};
use rustix::{
    net::sockopt,
    process::{Pid, Signal, kill_process_group},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    process::{Child, Command},
    sync::watch,
    time::timeout,
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use super::{arguments, environment, finder};
use crate::{
    BrowserOptions, BrowserTransport, devtools::Connection, error::EngineError, format::seconds,
    options::MemoryLimits, telemetry::category::BROWSER_PROCESS,
};

/// The prefix of every profile directory the engine creates in the temporary directory. Nothing else may
/// use it: what has it and is not locked gets deleted.
const PROFILE_DIRECTORY_PREFIX: &str = "reports-engine-profile-";

const ENDPOINT_MARKER: &str = "DevTools listening on ";
/// Where Chromium expects its debugging pipe: it reads commands from the first and writes to the second.
const PIPE_FDS: [i32; 2] = [3, 4];
/// What to ask for as the pipe's buffer in each direction. Linux gives as much of it as
/// `net.core.wmem_max` allows; macOS starts from 8 KiB, which would cut every message to pieces.
const PIPE_BUFFER_SIZE: usize = 1024 * 1024;
const OUTPUT_TAIL_LINES: usize = 10;
const EXIT_TIMEOUT: Duration = Duration::from_secs(10);
const OUTPUT_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// A browser process the engine launched, with its temporary profile directory.
///
/// The process reports its `DevTools` endpoint on standard error, unless it has a pipe. Standard output and error are
/// drained for its whole life, so a chatty browser never blocks on a full pipe.
///
/// The browser leads a process group of its own. Killing the group reaches every process of the
/// tree at once, including children whose parent is already gone, which walking the tree by parent
/// ID, as .NET does, misses.
#[derive(Debug)]
pub(crate) struct BrowserProcess {
    id: u32,
    profile_directory: PathBuf,
    /// The directory, locked for as long as this value lives, so that nobody takes it for a leftover.
    _profile_lock: Option<File>,
    endpoint: String,
    /// The connection to a browser that was given a pipe.
    pipe: Option<Connection>,
    exit: watch::Receiver<Option<i32>>,
    output: Arc<Output>,
    /// Whether the process is dead and its profile deleted, as far as that is possible.
    disposed: AtomicBool,
}

impl BrowserProcess {
    /// Finds and launches the browser, and waits until it reports its endpoint. A launch that fails
    /// or is cancelled cleans up before it returns.
    pub(crate) async fn launch(
        options: &BrowserOptions,
        memory: MemoryLimits,
        restrict_network: bool,
        cancel: &CancellationToken,
    ) -> Result<Self, EngineError> {
        let executable = find_executable(options)?;
        // Unique and created atomically; only the current user can open it.
        let profile_directory = tempfile::Builder::new()
            .prefix(PROFILE_DIRECTORY_PREFIX)
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .map_err(|error| EngineError::Unexpected(error.to_string()))?;
        // On a file system without locks nobody can lock it later either, and so nobody deletes it.
        let profile_lock = File::open(profile_directory.path())
            .ok()
            .filter(|directory| directory.try_lock().is_ok());

        let failed = |error: io::Error| {
            EngineError::unavailable(describe_start_failure(&executable, &error))
        };
        #[cfg(target_os = "linux")]
        bound_stacks();
        let mut command = Command::new(&executable);
        let pipe = match options.transport {
            BrowserTransport::WebSocket => None,
            BrowserTransport::Pipe => {
                let (stream, mappings) = open_pipe().map_err(failed)?;
                command
                    .fd_mappings(mappings)
                    .map_err(|error| failed(io::Error::other(error)))?;
                Some(Connection::over_pipe(stream, options.command_timeout))
            }
        };
        let child = command
            .args(arguments::build(
                options,
                profile_directory.path(),
                restrict_network,
            ))
            .env_clear()
            .envs(environment::variables(options))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn();
        // The command holds the browser's end of the pipe. While it is open here too, the pipe would not
        // end with the browser.
        drop(command);
        let mut child = child.map_err(|error| {
            if let Some(connection) = &pipe {
                connection.close();
            }
            failed(error)
        })?;

        let output = Arc::new(Output::default());
        let id = child.id().unwrap_or_default();
        #[cfg(target_os = "linux")]
        forbid_core_dumps(id);
        let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
        let (exited, exit) = watch::channel(None);
        tokio::spawn(watch_exit(child, id, exited));
        // From here on, this value owns the cleanup.
        let mut process = Self {
            id,
            profile_directory: profile_directory.keep(),
            _profile_lock: profile_lock,
            endpoint: String::new(),
            pipe,
            exit,
            output,
            disposed: AtomicBool::new(false),
        };
        tracing::debug!(
            target: BROWSER_PROCESS,
            event_id = 200,
            "Started browser process {id} with profile {}",
            process.profile_directory.display()
        );
        if let Some(stderr) = stderr {
            process.output.drain(id, stderr, true);
        }
        if let Some(stdout) = stdout {
            process.output.drain(id, stdout, false);
        }
        process.output.pumps.close();

        let endpoint = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(EngineError::Canceled),
            endpoint = process.wait_for_endpoint(options) => endpoint,
        };
        match endpoint {
            Ok(endpoint) => {
                process.endpoint = endpoint;
                limit_memory(id, memory);
                Ok(process)
            }
            Err(error) => {
                process.dispose().await;
                Err(error)
            }
        }
    }

    pub(crate) const fn id(&self) -> u32 {
        self.id
    }

    pub(crate) fn profile_directory(&self) -> &Path {
        &self.profile_directory
    }

    /// The connection to the browser, when that is a pipe.
    pub(crate) const fn pipe(&self) -> Option<&Connection> {
        self.pipe.as_ref()
    }

    /// The browser's `DevTools` WebSocket address. Empty when it has a pipe.
    pub(crate) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub(crate) fn has_exited(&self) -> bool {
        self.exit.borrow().is_some()
    }

    /// Completes with the exit code when the process exits.
    pub(crate) fn exited(&self) -> impl Future<Output = i32> + Send + use<> {
        let mut exit = self.exit.clone();
        async move {
            match exit.wait_for(Option::is_some).await {
                Ok(code) => code.unwrap_or(-1),
                // The watcher is gone, and the runtime with it.
                Err(_) => -1,
            }
        }
    }

    /// Completes once the browser takes commands. Never, if it does not get there.
    async fn reachable(&self) {
        let Some(connection) = &self.pipe else {
            return self.output.endpoint_reported.cancelled().await;
        };
        // A browser with a pipe reports nothing, so ask it something.
        let version = connection.message("Browser.getVersion");
        if connection.send(version).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    async fn wait_for_endpoint(&self, options: &BrowserOptions) -> Result<String, EngineError> {
        let limit = options.startup_timeout.limit().unwrap_or(Duration::MAX);
        let reported = timeout(limit, async {
            tokio::select! {
                biased;
                () = self.reachable() => None,
                code = self.exited() => Some(code),
            }
        });
        let Ok(exit_code) = reported.await else {
            return Err(EngineError::unavailable(format!(
                "The browser did not report its DevTools endpoint within {}s.{}",
                seconds(options.startup_timeout),
                self.output.describe()
            )));
        };
        if exit_code.is_none() && self.pipe.is_some() {
            return Ok(String::new());
        }
        if exit_code.is_some() {
            // Give the pumps a moment to read the browser's last words, which explain the exit.
            let _ = timeout(Duration::from_millis(500), self.output.pumps.wait()).await;
        }
        if let Some(endpoint) = self.output.endpoint.get() {
            return Ok(endpoint.clone());
        }
        let detail = format!(
            "The browser exited with code {} before it reported its DevTools endpoint.{}",
            exit_code.unwrap_or(-1),
            self.output.describe()
        );
        Err(
            if self
                .output
                .tail()
                .iter()
                .any(|line| is_sandbox_failure(line))
            {
                EngineError::SandboxUnavailable { detail }
            } else {
                EngineError::unavailable(detail)
            },
        )
    }

    /// Kills the process tree, waits for the browser to exit, and only then deletes the profile
    /// directory, which its processes would otherwise keep writing to. Repeating it does no harm.
    pub(crate) async fn dispose(&self) {
        if let Some(connection) = &self.pipe {
            connection.close();
        }
        let killed = self.kill();
        if timeout(EXIT_TIMEOUT, self.exited()).await.is_err() {
            let error = killed.map_or_else(
                |error| error.to_string(),
                |()| "The operation has timed out.".to_owned(),
            );
            tracing::warn!(
                target: BROWSER_PROCESS,
                event_id = 202,
                exception = %error,
                "Could not kill browser process {}",
                self.id
            );
        }
        // A process that escaped the group could still hold the pipes.
        let _ = timeout(OUTPUT_DRAIN_TIMEOUT, self.output.pumps.wait()).await;
        tracing::debug!(
            target: BROWSER_PROCESS,
            event_id = 203,
            "Browser process {} exited; deleting profile {}",
            self.id,
            self.profile_directory.display()
        );
        self.delete_profile_directory().await;
        // Only now: a disposal that is interrupted is finished by `Drop`.
        self.disposed.store(true, Ordering::Release);
    }

    fn kill(&self) -> io::Result<()> {
        // Once the browser has been reaped its watcher has killed the rest of the group, and the ID
        // may belong to somebody else.
        if self.has_exited() {
            Ok(())
        } else {
            kill_group(self.id)
        }
    }

    async fn delete_profile_directory(&self) {
        const MAX_ATTEMPTS: u32 = 10;
        for attempt in 1..=MAX_ATTEMPTS {
            let directory = self.profile_directory.clone();
            let deleted = tokio::task::spawn_blocking(move || remove_directory(&directory))
                .await
                .unwrap_or_else(|error| Err(io::Error::other(error)));
            let Err(error) = deleted else { return };
            if attempt == MAX_ATTEMPTS {
                tracing::warn!(
                    target: BROWSER_PROCESS,
                    event_id = 204,
                    exception = %error,
                    "Could not delete the browser profile directory {}",
                    self.profile_directory.display()
                );
                return;
            }
            // A process that is still dying can write files behind the deletion's back.
            tokio::time::sleep(Duration::from_millis(50) * attempt).await;
        }
    }
}

/// The last resort when the runtime goes away before the engine has shut down: never leave a browser
/// running.
impl Drop for BrowserProcess {
    fn drop(&mut self) {
        if *self.disposed.get_mut() {
            return;
        }
        if let Some(connection) = &self.pipe {
            connection.close();
        }
        let _ = self.kill();
        for _ in 0..5 {
            if remove_directory(&self.profile_directory).is_ok() {
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

/// A socket pair for the browser's debugging pipe: the engine's end, and the browser's as its two
/// descriptors. Chromium only reads, writes, and shuts them down, so they need not be pipes, whose
/// buffers are smaller.
fn open_pipe() -> io::Result<(tokio::net::UnixStream, Vec<FdMapping>)> {
    let (ours, theirs) = UnixStream::pair()?;
    for end in [&ours, &theirs] {
        // A smaller buffer is slower, not wrong.
        let _ = sockopt::set_socket_send_buffer_size(end, PIPE_BUFFER_SIZE);
        let _ = sockopt::set_socket_recv_buffer_size(end, PIPE_BUFFER_SIZE);
    }
    ours.set_nonblocking(true)?;
    let [reads, writes] = PIPE_FDS;
    let mappings = vec![
        FdMapping {
            parent_fd: theirs.try_clone()?.into(),
            child_fd: reads,
        },
        FdMapping {
            parent_fd: theirs.into(),
            child_fd: writes,
        },
    ];
    Ok((tokio::net::UnixStream::from_std(ours)?, mappings))
}

fn find_executable(options: &BrowserOptions) -> Result<PathBuf, EngineError> {
    let Some(executable) = options
        .executable_path
        .clone()
        .or_else(|| finder::find(options.kind))
    else {
        return Err(EngineError::unavailable(format!(
            "No {} executable was found. Install it or set ReportsEngine:Browser:ExecutablePath.",
            options.kind.as_str()
        )));
    };
    if !executable.is_file() {
        return Err(EngineError::unavailable(format!(
            "The browser executable '{}' does not exist.",
            executable.display()
        )));
    }
    Ok(executable)
}

/// Words a failed start as .NET does, since the message reaches clients.
fn describe_start_failure(executable: &Path, error: &io::Error) -> String {
    let reason = error.to_string();
    let reason = reason
        .split_once(" (os error")
        .map_or(reason.as_str(), |(reason, _)| reason);
    format!(
        "The browser process could not be started: An error occurred trying to start process \
         '{}' with working directory '{}'. {reason}",
        executable.display(),
        env::current_dir().unwrap_or_default().display(),
    )
}

/// Reaps the browser, whoever killed it, then kills what is left of its process tree.
async fn watch_exit(mut child: Child, id: u32, exited: watch::Sender<Option<i32>>) {
    let code = child.wait().await.map_or(-1, exit_code);
    // At once, before the system can reuse the ID.
    let _ = kill_group(id);
    exited.send_replace(Some(code));
}

/// The exit code as shells and .NET report it: 128 plus the signal for a killed process.
fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(-1)
}

fn kill_group(id: u32) -> io::Result<()> {
    match process_id(id).map(|group| kill_process_group(group, Signal::KILL)) {
        // Every member is gone already.
        None | Some(Ok(()) | Err(rustix::io::Errno::SRCH)) => Ok(()),
        Some(Err(error)) => Err(error.into()),
    }
}

/// Limits what the browser's processes may map, so that one document ends its own page or at worst the
/// browser, and not, through the kernel's out-of-memory killer, the whole container.
///
/// It is their data limit, which counts private writable memory whether it is used or not: about 100 MiB
/// more than a page really takes, and 250 more than the main process does, most of it stacks. Chromium
/// lowers this limit itself, to gigabytes, and never raises it. It does not count shared memory.
///
/// Applied once the browser takes commands, before any document: by then the process that Chromium forks
/// every page from, the sandboxed zygote, is there, and what it forks inherits the limit. The GPU and
/// network processes have none: the browser gives up on purpose when its GPU process keeps dying.
#[cfg(target_os = "linux")]
fn limit_memory(browser: u32, limits: MemoryLimits) {
    let limit = |process, bytes| set_limit(process, Resource::Data, bytes, "memory");
    let Some(main) = process_id(browser) else {
        return;
    };
    if let Some(bytes) = limits.browser {
        limit(main, bytes);
    }
    let Some(bytes) = limits.page else { return };
    let mut found = false;
    // The zygotes first: a page forked in between is then found by the second search.
    for kind in ["--type=zygote", "--type=renderer"] {
        for (process, command) in processes() {
            if command.contains(kind)
                && !command.contains("--no-zygote-sandbox")
                && rustix::process::getpgid(Some(process)) == Ok(main)
            {
                limit(process, bytes);
                found = true;
            }
        }
    }
    if !found {
        tracing::warn!(
            target: BROWSER_PROCESS,
            event_id = 206,
            "Found no process of browser {browser} to limit the memory of"
        );
    }
}

/// Keeps the stacks of the browser's threads at the usual 8 MiB, where the machine allows more. They count
/// in full against the memory limits, and the main process has about thirty: with 16 MiB, as on GitHub's
/// machines, it used up most of its limit before the first document, and with 64 MiB no page ever opened.
///
/// A program looks at this limit once, when it starts, so it has to inherit it from this process. That
/// does not mind: its own threads have a size of their own.
#[cfg(target_os = "linux")]
fn bound_stacks() {
    const STACK_SIZE: u64 = 8 * MEBIBYTE;
    let limit = getrlimit(Resource::Stack);
    // None is no limit.
    if limit.current.is_none_or(|size| size > STACK_SIZE) {
        let limit = Rlimit {
            current: Some(STACK_SIZE),
            ..limit
        };
        if let Err(error) = setrlimit(Resource::Stack, limit) {
            tracing::warn!(
                target: BROWSER_PROCESS,
                event_id = 205,
                exception = %error,
                "Could not limit the stacks of the browser"
            );
        }
    }
}

/// Keeps the kernel from dumping the browser's processes when they crash. Where dumps go to a program, as
/// with systemd or Ubuntu's apport, a page's process ends only when all its memory has been written: the
/// conversion holds its slot for half a minute more, and the node's disk gets a caller's document.
///
/// Such a dump is made whatever the limit, 0 included, except for 1: with that the kernel recognizes
/// a crash of the program itself. Right after the start, so that all other processes inherit it.
#[cfg(target_os = "linux")]
fn forbid_core_dumps(browser: u32) {
    if let Some(main) = process_id(browser) {
        set_limit(main, Resource::Core, 1, "core dumps");
    }
}

#[cfg(target_os = "linux")]
fn set_limit(process: Pid, resource: Resource, limit: u64, what: &str) {
    let limit = Rlimit {
        current: Some(limit),
        maximum: Some(limit),
    };
    if let Err(error) = prlimit(Some(process), resource, limit) {
        tracing::warn!(
            target: BROWSER_PROCESS,
            event_id = 205,
            exception = %error,
            "Could not limit the {what} of browser process {}",
            process.as_raw_pid()
        );
    }
}

fn process_id(id: u32) -> Option<Pid> {
    i32::try_from(id).ok().and_then(Pid::from_raw)
}

#[cfg(not(target_os = "linux"))]
fn limit_memory(_: u32, _: MemoryLimits) {}

/// The running processes with their command lines, as far as they are visible.
#[cfg(target_os = "linux")]
fn processes() -> impl Iterator<Item = (Pid, String)> {
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let id = entry.file_name().to_str()?.parse().ok()?;
            let command = std::fs::read(entry.path().join("cmdline")).ok()?;
            Some((
                Pid::from_raw(id)?,
                String::from_utf8_lossy(&command).into_owned(),
            ))
        })
}

/// How old a profile must be to count as left behind: it is created a moment before it is locked.
const LEFTOVER_AGE: Duration = Duration::from_secs(10);

/// Deletes the profiles in `directory` that engines left behind which did not end in order, for example
/// because their container was killed. The locks of the others are seen from every container that
/// shares the directory.
pub(crate) fn delete_leftover_profiles(directory: &Path) {
    for entry in std::fs::read_dir(directory).into_iter().flatten().flatten() {
        let is_old_profile = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(PROFILE_DIRECTORY_PREFIX))
            && entry.metadata().is_ok_and(|metadata| {
                let age = metadata.modified().ok().and_then(|at| at.elapsed().ok());
                metadata.is_dir() && age.is_some_and(|age| age >= LEFTOVER_AGE)
            });
        if !is_old_profile {
            continue;
        }
        let path = entry.path();
        // Held while it is deleted.
        let Some(_lock) = File::open(&path)
            .ok()
            .filter(|profile| profile.try_lock().is_ok())
        else {
            continue;
        };
        match remove_directory(&path) {
            Ok(()) => tracing::info!(
                target: BROWSER_PROCESS,
                event_id = 207,
                "Deleted the browser profile {} of an earlier run",
                path.display()
            ),
            Err(error) => tracing::warn!(
                target: BROWSER_PROCESS,
                event_id = 204,
                exception = %error,
                "Could not delete the browser profile directory {}",
                path.display()
            ),
        }
    }
}

fn remove_directory(directory: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(directory) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// What the browser wrote to standard output and error.
#[derive(Debug, Default)]
struct Output {
    endpoint: OnceLock<String>,
    endpoint_reported: CancellationToken,
    tail: Mutex<VecDeque<String>>,
    pumps: TaskTracker,
}

impl Output {
    fn drain(
        self: &Arc<Self>,
        id: u32,
        pipe: impl AsyncRead + Send + Unpin + 'static,
        may_report_endpoint: bool,
    ) {
        let output = Arc::clone(self);
        self.pumps.spawn(async move {
            let mut reader = BufReader::new(pipe);
            let mut line = Vec::new();
            loop {
                line.clear();
                // An error means the pipe is gone, like the end of the stream.
                if !matches!(reader.read_until(b'\n', &mut line).await, Ok(1..)) {
                    return;
                }
                let text = String::from_utf8_lossy(&line);
                output.add_line(id, text.trim_end_matches(['\r', '\n']), may_report_endpoint);
            }
        });
    }

    fn add_line(&self, id: u32, line: &str, may_report_endpoint: bool) {
        if may_report_endpoint
            && self.endpoint.get().is_none()
            && let Some(endpoint) = parse_endpoint(line)
        {
            let _ = self.endpoint.set(endpoint);
            self.endpoint_reported.cancel();
            return;
        }
        {
            let mut tail = self.lock_tail();
            if tail.len() == OUTPUT_TAIL_LINES {
                tail.pop_front();
            }
            tail.push_back(line.to_owned());
        }
        tracing::debug!(
            target: BROWSER_PROCESS,
            event_id = 201,
            "Browser process {id}: {line}"
        );
    }

    fn tail(&self) -> Vec<String> {
        self.lock_tail().iter().cloned().collect()
    }

    fn describe(&self) -> String {
        let tail = self.tail();
        if tail.is_empty() {
            String::new()
        } else {
            format!(" Browser output: {}", tail.join(" | "))
        }
    }

    fn lock_tail(&self) -> std::sync::MutexGuard<'_, VecDeque<String>> {
        self.tail.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn parse_endpoint(line: &str) -> Option<String> {
    let (_, address) = line.split_once(ENDPOINT_MARKER)?;
    let endpoint = url::Url::parse(address.trim()).ok()?;
    matches!(endpoint.scheme(), "ws" | "wss").then(|| endpoint.into())
}

/// Whether a line is Chromium reporting that it could not create its sandbox: neither the namespace
/// nor the setuid sandbox is usable, or the namespace sandbox could not confine its processes to an
/// empty directory.
fn is_sandbox_failure(line: &str) -> bool {
    line.contains("No usable sandbox!") || line.contains("sys_chroot(\"/proc/self/fdinfo/\")")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::support::NO_USABLE_SANDBOX;

    #[test]
    fn the_endpoint_is_read_from_the_output() {
        assert_eq!(
            parse_endpoint("DevTools listening on ws://127.0.0.1:41234/devtools/browser/0b1c2d3e")
                .as_deref(),
            Some("ws://127.0.0.1:41234/devtools/browser/0b1c2d3e")
        );
        for line in [
            "",
            "[1001/120000.000:ERROR:gpu_init.cc(1)] Passthrough is not supported",
            "DevTools listening on http://127.0.0.1:1/",
        ] {
            assert_eq!(parse_endpoint(line), None, "{line}");
        }
    }

    #[test]
    fn only_a_missing_sandbox_is_a_sandbox_failure() {
        for line in [
            NO_USABLE_SANDBOX,
            "Check failed: sys_chroot(\"/proc/self/fdinfo/\") == 0",
        ] {
            assert!(is_sandbox_failure(line), "{line}");
        }
        for line in [
            "",
            "[1002/231115.259212:FATAL:content/browser/zygote_host/zygote_host_impl_linux.cc:237] Zygote process exited prematurely with exit code -1",
            "/opt/chrome-headless-shell/chrome-headless-shell: error while loading shared libraries: libnss3.so: cannot open shared object file: No such file or directory",
            "[1002/120000.000:FATAL:content/browser/zygote_host/zygote_host_impl_linux.cc:120] Running as root without --no-sandbox is not supported. See https://crbug.com/638180.",
        ] {
            assert!(!is_sandbox_failure(line), "{line}");
        }
    }
}
