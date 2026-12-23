use std::{collections::BTreeMap, fs, path::PathBuf, thread};

use reports_core::{
    TimeSpan,
    config::{Config, ConfigError},
};

use crate::network::policy::is_valid_origin;

const SECTION: &str = "ReportsEngine";

pub(crate) const MEBIBYTE: u64 = 1024 * 1024;
/// What the container needs besides the pages: this server, and Chrome's own processes.
const RESERVED_MEMORY: u64 = 200 * MEBIBYTE;
/// An empty page maps about 140 MiB, most of which it never touches.
const MIN_PROCESS_MEMORY: u64 = 256 * MEBIBYTE;
/// The browser's main process maps 230 MiB before the first document, and up to 300 with eight pages.
const MIN_BROWSER_MEMORY: u64 = 384 * MEBIBYTE;

/// Configures the engine. The fields and defaults are those of the .NET `ReportsEngineOptions`; the
/// numbers are signed because validation has to see the negative values configuration can hold.
#[derive(Debug, Clone)]
pub struct EngineOptions {
    pub browser: BrowserOptions,
    pub concurrency: ConcurrencyOptions,
    pub network: NetworkOptions,
    /// The longest a whole conversion may take, its wait in the queue included.
    pub conversion_timeout: TimeSpan,
    /// The longest a document may wait for its signal, whatever its options say.
    pub max_signal_wait: TimeSpan,
}

/// The most memory that processes of the browser may map, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct MemoryLimits {
    /// Each page's process.
    pub(crate) page: Option<u64>,
    /// The main process, which all pages share.
    pub(crate) browser: Option<u64>,
}

/// The browser the engine looks for when no path is configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BrowserKind {
    /// Google Chrome, or Chromium where Chrome is not installed.
    #[default]
    Chrome,
    Edge,
}

impl BrowserKind {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Chrome => "Chrome",
            Self::Edge => "Edge",
        }
    }
}

/// How the engine talks to the browser. The .NET engine knows only the WebSocket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BrowserTransport {
    /// A WebSocket to a port the browser opens on the loopback interface. A message that is too long to
    /// store ends the connection, and with it every conversion in the browser; one document with a script
    /// can cause that.
    WebSocket,
    /// A socket pair only the two processes have. No port is open, a message that is too long fails only
    /// the document it is about, and the browser exits when the engine's end closes, even if the engine's
    /// process was killed.
    #[default]
    Pipe,
}

#[derive(Debug, Clone)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is a setting of its own"
)]
pub struct BrowserOptions {
    pub kind: BrowserKind,
    pub transport: BrowserTransport,
    /// `None` searches the standard install locations of `kind`.
    pub executable_path: Option<PathBuf>,
    pub headless: bool,
    /// Only for trusted HTML where user namespaces cannot be allowed.
    pub no_sandbox: bool,
    pub disable_dev_shm_usage: bool,
    /// Appended to the engine's own arguments, but before those that restrict networking.
    pub extra_arguments: Vec<String>,
    /// Passed to the browser besides the small set it inherits. Never add secrets.
    pub environment_variables: BTreeMap<String, String>,
    /// How long the browser may take to report its `DevTools` endpoint.
    pub startup_timeout: TimeSpan,
    /// How long the browser may take to answer one command. Also bounds the load wait and printing.
    pub command_timeout: TimeSpan,
    /// Whether [`Engine::start`](crate::Engine::start) launches the browser.
    pub warm_up_on_startup: bool,
    /// Conversions one browser serves before it is replaced; 0 for no limit.
    pub max_conversions_per_process: i32,
    pub max_process_lifetime: TimeSpan,
    /// The most memory one page's process may map, in bytes: at least 256 MiB, or 0 for no limit, also of
    /// the browser's main process. `None` derives it from the container's limit. Linux only.
    pub max_process_memory: Option<i64>,
    /// How long the browser may sit idle before it is closed.
    pub idle_timeout: TimeSpan,
    /// How long shutting down waits for running conversions.
    pub shutdown_timeout: TimeSpan,
}

#[derive(Debug, Clone)]
pub struct ConcurrencyOptions {
    pub max_concurrent_conversions: i32,
    /// 0 rejects a conversion as soon as every slot is taken.
    pub max_queue_length: i32,
    pub queue_timeout: TimeSpan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NetworkMode {
    /// The browser's networking follows the host's. Only for trusted documents.
    Unrestricted,
    /// Reject external resources. Inline and data URI assets still work.
    #[default]
    Disabled,
    /// Fetch approved public HTTP(S) assets through a bounded broker.
    AllowList,
}

#[derive(Debug, Clone)]
pub struct NetworkOptions {
    pub mode: NetworkMode,
    /// Exact HTTP(S) origins, for example `https://assets.example.com`.
    pub allowed_origins: Vec<String>,
    /// Requests per conversion, redirect hops included.
    pub max_requests: i32,
    /// Decoded bytes per asset.
    pub max_response_bytes: i32,
    /// Decoded bytes per conversion.
    pub max_total_response_bytes: i64,
    /// Time per asset, redirects and body included.
    pub request_timeout: TimeSpan,
}

/// Settings that are not configuration in .NET either; tests change them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Tuning {
    /// The wait before the first background retry of a failed launch; each failure doubles it.
    pub(crate) launch_retry_delay: TimeSpan,
    pub(crate) max_launch_retry_delay: TimeSpan,
    /// PDF bytes requested per `IO.read`.
    pub(crate) pdf_read_chunk_size: i32,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            launch_retry_delay: TimeSpan::from_secs(1),
            max_launch_retry_delay: TimeSpan::from_secs(10),
            pdf_read_chunk_size: 1024 * 1024,
        }
    }
}

impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            browser: BrowserOptions::default(),
            concurrency: ConcurrencyOptions::default(),
            network: NetworkOptions::default(),
            conversion_timeout: TimeSpan::INFINITE,
            max_signal_wait: TimeSpan::INFINITE,
        }
    }
}

impl Default for BrowserOptions {
    fn default() -> Self {
        Self {
            kind: BrowserKind::Chrome,
            transport: BrowserTransport::Pipe,
            executable_path: None,
            headless: true,
            no_sandbox: false,
            disable_dev_shm_usage: false,
            extra_arguments: Vec::new(),
            environment_variables: BTreeMap::new(),
            startup_timeout: TimeSpan::from_secs(30),
            command_timeout: TimeSpan::from_secs(30),
            warm_up_on_startup: false,
            max_conversions_per_process: 1000,
            max_process_lifetime: TimeSpan::from_secs(3600),
            max_process_memory: None,
            idle_timeout: TimeSpan::INFINITE,
            shutdown_timeout: TimeSpan::from_secs(10),
        }
    }
}

impl Default for ConcurrencyOptions {
    fn default() -> Self {
        let processors = thread::available_parallelism().map_or(1, usize::from);
        Self {
            // The browser's main thread takes part in every conversion, so more than 8 do not help. On
            // less than two whole processors (Rust rounds a container's share down) a second one adds
            // nothing either: both take twice as long and need their memory at the same time. The .NET
            // engine runs at least 2.
            max_concurrent_conversions: i32::try_from(processors.clamp(1, 8)).unwrap_or(8),
            max_queue_length: 100,
            queue_timeout: TimeSpan::from_secs(30),
        }
    }
}

impl Default for NetworkOptions {
    fn default() -> Self {
        Self {
            mode: NetworkMode::Disabled,
            allowed_origins: Vec::new(),
            max_requests: 100,
            max_response_bytes: 10 * 1024 * 1024,
            max_total_response_bytes: 50 * 1024 * 1024,
            request_timeout: TimeSpan::from_secs(15),
        }
    }
}

impl EngineOptions {
    /// Reads and validates the `ReportsEngine` section.
    pub fn from_config(config: &Config) -> Result<Self, ConfigError> {
        let section = Section(config);
        let options = Self {
            browser: BrowserOptions::from_section(&section)?,
            concurrency: ConcurrencyOptions::from_section(&section)?,
            network: NetworkOptions::from_section(&section)?,
            conversion_timeout: section.parse("ConversionTimeout", TimeSpan::INFINITE)?,
            max_signal_wait: section.parse("MaxSignalWait", TimeSpan::INFINITE)?,
        };
        options.validate()?;
        Ok(options)
    }

    /// What the browser's processes may map: on Linux, the only system where the engine can limit it.
    pub(crate) fn memory_limits(&self) -> MemoryLimits {
        if !cfg!(target_os = "linux") {
            return MemoryLimits::default();
        }
        let container = || fs::read_to_string("/sys/fs/cgroup/memory.max").ok();
        memory_limits(
            self.browser.max_process_memory,
            container,
            self.concurrency.max_concurrent_conversions,
        )
    }

    pub(crate) fn validate(&self) -> Result<(), ConfigError> {
        let mut failures = Vec::new();
        let mut require = |valid: bool, failure: &str| {
            if !valid {
                failures.push(format!("{SECTION}:{failure}"));
            }
        };
        let positive = |span: TimeSpan| span > TimeSpan::ZERO;
        let positive_or_infinite = |span: TimeSpan| positive(span) || span.is_infinite();
        let (browser, network) = (&self.browser, &self.network);

        for (name, value) in [
            ("Browser:StartupTimeout", browser.startup_timeout),
            ("Browser:CommandTimeout", browser.command_timeout),
        ] {
            require(
                positive(value),
                &format!("{name} must be greater than zero."),
            );
        }
        for (name, value) in [
            ("Browser:MaxProcessLifetime", browser.max_process_lifetime),
            ("ConversionTimeout", self.conversion_timeout),
            ("MaxSignalWait", self.max_signal_wait),
            ("Browser:IdleTimeout", browser.idle_timeout),
        ] {
            require(
                positive_or_infinite(value),
                &format!("{name} must be greater than zero, or infinite (-00:00:00.001)."),
            );
        }
        require(
            positive(network.request_timeout),
            "Network:RequestTimeout must be greater than zero.",
        );
        require(
            network.max_requests >= 1
                && network.max_response_bytes >= 1
                && network.max_total_response_bytes >= 1,
            "Network request and response byte limits must be positive.",
        );
        require(
            network.allowed_origins.iter().all(|o| is_valid_origin(o)),
            "Network:AllowedOrigins must contain exact HTTP(S) origins without paths, credentials, queries, or wildcards.",
        );
        require(
            network.mode != NetworkMode::AllowList || !network.allowed_origins.is_empty(),
            "Network:AllowedOrigins must not be empty in AllowList mode.",
        );
        require(
            browser.environment_variables.iter().all(|(name, value)| {
                !name.is_empty() && !name.contains(['=', '\0']) && !value.contains('\0')
            }),
            "Browser:EnvironmentVariables must have valid names and values without null characters.",
        );
        require(
            browser.max_conversions_per_process >= 0,
            "Browser:MaxConversionsPerProcess must be 0 (unlimited) or more.",
        );
        require(
            browser.max_process_memory.is_none_or(|bytes| {
                bytes == 0 || u64::try_from(bytes).is_ok_and(|bytes| bytes >= MIN_PROCESS_MEMORY)
            }),
            "Browser:MaxProcessMemory is in bytes and must be 0 (unlimited) or at least 268435456 (256 MiB).",
        );
        require(
            browser.shutdown_timeout >= TimeSpan::ZERO,
            "Browser:ShutdownTimeout must not be negative.",
        );
        require(
            self.concurrency.max_concurrent_conversions >= 1,
            "Concurrency:MaxConcurrentConversions must be at least 1.",
        );
        require(
            self.concurrency.max_queue_length >= 0,
            "Concurrency:MaxQueueLength must not be negative.",
        );
        require(
            !self.concurrency.queue_timeout.is_negative(),
            "Concurrency:QueueTimeout must not be negative (use -00:00:00.001 for infinite).",
        );

        if failures.is_empty() {
            Ok(())
        } else {
            Err(ConfigError::Invalid(failures))
        }
    }
}

impl BrowserOptions {
    fn from_section(section: &Section<'_>) -> Result<Self, ConfigError> {
        let defaults = Self::default();
        let environment = "Browser:EnvironmentVariables";
        Ok(Self {
            kind: section.choice(
                "Browser:Kind",
                &[("Chrome", BrowserKind::Chrome), ("Edge", BrowserKind::Edge)],
                defaults.kind,
            )?,
            transport: section.choice(
                "Browser:Transport",
                &[
                    ("WebSocket", BrowserTransport::WebSocket),
                    ("Pipe", BrowserTransport::Pipe),
                ],
                defaults.transport,
            )?,
            executable_path: section
                .get("Browser:ExecutablePath")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from),
            headless: section.flag("Browser:Headless", defaults.headless)?,
            no_sandbox: section.flag("Browser:NoSandbox", defaults.no_sandbox)?,
            disable_dev_shm_usage: section
                .flag("Browser:DisableDevShmUsage", defaults.disable_dev_shm_usage)?,
            extra_arguments: section.0.list(&Section::key("Browser:ExtraArguments")),
            environment_variables: section
                .0
                .children(&Section::key(environment))
                .into_iter()
                .filter_map(|name| {
                    let value = section.get(&format!("{environment}:{name}"))?.to_owned();
                    Some((name, value))
                })
                .collect(),
            startup_timeout: section.parse("Browser:StartupTimeout", defaults.startup_timeout)?,
            command_timeout: section.parse("Browser:CommandTimeout", defaults.command_timeout)?,
            warm_up_on_startup: section
                .flag("Browser:WarmUpOnStartup", defaults.warm_up_on_startup)?,
            max_conversions_per_process: section.parse(
                "Browser:MaxConversionsPerProcess",
                defaults.max_conversions_per_process,
            )?,
            max_process_lifetime: section
                .parse("Browser:MaxProcessLifetime", defaults.max_process_lifetime)?,
            max_process_memory: section
                .get("Browser:MaxProcessMemory")
                .filter(|bytes| !bytes.is_empty())
                .map(|_| section.parse("Browser:MaxProcessMemory", 0))
                .transpose()?,
            idle_timeout: section.parse("Browser:IdleTimeout", defaults.idle_timeout)?,
            shutdown_timeout: section
                .parse("Browser:ShutdownTimeout", defaults.shutdown_timeout)?,
        })
    }
}

impl ConcurrencyOptions {
    fn from_section(section: &Section<'_>) -> Result<Self, ConfigError> {
        let defaults = Self::default();
        Ok(Self {
            max_concurrent_conversions: section.parse(
                "Concurrency:MaxConcurrentConversions",
                defaults.max_concurrent_conversions,
            )?,
            max_queue_length: section
                .parse("Concurrency:MaxQueueLength", defaults.max_queue_length)?,
            queue_timeout: section.parse("Concurrency:QueueTimeout", defaults.queue_timeout)?,
        })
    }
}

impl NetworkOptions {
    fn from_section(section: &Section<'_>) -> Result<Self, ConfigError> {
        let defaults = Self::default();
        Ok(Self {
            mode: section.choice(
                "Network:Mode",
                &[
                    ("Unrestricted", NetworkMode::Unrestricted),
                    ("Disabled", NetworkMode::Disabled),
                    ("AllowList", NetworkMode::AllowList),
                ],
                defaults.mode,
            )?,
            allowed_origins: section.0.list(&Section::key("Network:AllowedOrigins")),
            max_requests: section.parse("Network:MaxRequests", defaults.max_requests)?,
            max_response_bytes: section
                .parse("Network:MaxResponseBytes", defaults.max_response_bytes)?,
            max_total_response_bytes: section.parse(
                "Network:MaxTotalResponseBytes",
                defaults.max_total_response_bytes,
            )?,
            request_timeout: section.parse("Network:RequestTimeout", defaults.request_timeout)?,
        })
    }
}

/// `container` reads cgroup v2's `memory.max`: a number of bytes, or `max`. Without it, only a page has a
/// limit, and only a configured one.
///
/// - The pages share what the container has besides the reserve. In whole mebibytes: V8 takes an eighth of
///   the limit as the size of its code range, and every page crashes when that is not a multiple of the
///   memory page's size.
/// - The main process holds each PDF twice while it stores it, besides one in shared memory, and whatever
///   documents leave with it: blobs, and the state of `history.pushState`. It maps up to 290 MiB without any.
///   In 1 GiB, 512 MiB were too few for a PDF of 150 MB, and with 768 the kernel still had to kill.
fn memory_limits(
    configured: Option<i64>,
    container: impl FnOnce() -> Option<String>,
    conversions: i32,
) -> MemoryLimits {
    if configured == Some(0) {
        return MemoryLimits::default();
    }
    let container: Option<u64> = container().and_then(|bytes| bytes.trim().parse().ok());
    let share = |container: u64| {
        let conversions = u64::try_from(conversions).unwrap_or(1).max(1);
        container.saturating_sub(RESERVED_MEMORY) / conversions
    };
    let whole = |bytes: u64, least: u64| bytes.max(least) / MEBIBYTE * MEBIBYTE;
    MemoryLimits {
        page: configured
            .and_then(|bytes| u64::try_from(bytes).ok())
            .or_else(|| container.map(share))
            .map(|bytes| whole(bytes, MIN_PROCESS_MEMORY)),
        browser: container
            .map(|container| whole(container / 2 + 128 * MEBIBYTE, MIN_BROWSER_MEMORY)),
    }
}

/// The engine's section of the configuration.
struct Section<'a>(&'a Config);

impl Section<'_> {
    fn key(name: &str) -> String {
        format!("{SECTION}:{name}")
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.0.get(&Self::key(name))
    }

    fn flag(&self, name: &str, default: bool) -> Result<bool, ConfigError> {
        self.0.flag(&Self::key(name), default)
    }

    fn parse<T: std::str::FromStr>(&self, name: &str, default: T) -> Result<T, ConfigError> {
        self.0.parse_or(&Self::key(name), default)
    }

    /// An enum by name in any letter case, or by number, as .NET's binder reads it.
    fn choice<T: Copy>(
        &self,
        name: &str,
        choices: &[(&str, T)],
        default: T,
    ) -> Result<T, ConfigError> {
        let Some(value) = self.get(name).filter(|value| !value.is_empty()) else {
            return Ok(default);
        };
        let text = value.trim();
        choices
            .iter()
            .enumerate()
            .find(|(index, (choice, _))| {
                choice.eq_ignore_ascii_case(text) || text.parse::<usize>().ok() == Some(*index)
            })
            .map(|(_, (_, choice))| *choice)
            .ok_or_else(|| ConfigError::Value {
                key: Self::key(name),
                value: value.to_owned(),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(entries: &[(&str, &str)]) -> Config {
        let mut config = Config::default();
        for (key, value) in entries {
            config.set(&format!("ReportsEngine:{key}"), value);
        }
        config
    }

    fn failures(options: &EngineOptions) -> Vec<String> {
        match options.validate() {
            Err(ConfigError::Invalid(failures)) => failures,
            other => panic!("expected validation failures, got {other:?}"),
        }
    }

    #[test]
    fn options_bind_from_the_engine_section() {
        let options = EngineOptions::from_config(&config(&[
            ("Browser:Kind", "edge"),
            ("Browser:ExecutablePath", "/usr/bin/chromium"),
            ("Browser:Headless", "false"),
            ("Browser:NoSandbox", "true"),
            ("Browser:DisableDevShmUsage", "True"),
            ("Browser:ExtraArguments:0", "--lang=es"),
            ("Browser:StartupTimeout", "00:01:00"),
            ("Browser:CommandTimeout", "00:00:05"),
            ("Browser:WarmUpOnStartup", "true"),
            ("Browser:MaxConversionsPerProcess", "250"),
            ("Browser:MaxProcessLifetime", "00:20:00"),
            ("Browser:MaxProcessMemory", "500000000"),
            ("Browser:IdleTimeout", "00:05:00"),
            ("Browser:ShutdownTimeout", "00:00:03"),
            (
                "Browser:EnvironmentVariables:FONTCONFIG_PATH",
                "/fonts/config",
            ),
            ("Concurrency:MaxConcurrentConversions", "6"),
            ("Concurrency:MaxQueueLength", "12"),
            ("Concurrency:QueueTimeout", "00:00:09"),
            ("ConversionTimeout", "00:02:00"),
            ("MaxSignalWait", "00:00:20"),
            ("Network:Mode", "AllowList"),
            ("Network:AllowedOrigins:0", "https://assets.example.test"),
            ("Network:MaxRequests", "25"),
        ]))
        .unwrap();

        let browser = &options.browser;
        assert_eq!(browser.kind, BrowserKind::Edge);
        assert_eq!(
            browser.executable_path.as_deref(),
            Some("/usr/bin/chromium".as_ref())
        );
        assert!(!browser.headless && browser.no_sandbox && browser.disable_dev_shm_usage);
        assert_eq!(browser.extra_arguments, ["--lang=es"]);
        assert_eq!(browser.startup_timeout, TimeSpan::from_secs(60));
        assert_eq!(browser.command_timeout, TimeSpan::from_secs(5));
        assert!(browser.warm_up_on_startup);
        assert_eq!(browser.max_conversions_per_process, 250);
        assert_eq!(browser.max_process_lifetime, TimeSpan::from_secs(1200));
        assert_eq!(browser.max_process_memory, Some(500_000_000));
        let limited = cfg!(target_os = "linux").then_some(476 * MEBIBYTE);
        assert_eq!(options.memory_limits().page, limited);
        assert_eq!(browser.idle_timeout, TimeSpan::from_secs(300));
        assert_eq!(browser.shutdown_timeout, TimeSpan::from_secs(3));
        assert_eq!(
            browser.environment_variables["FONTCONFIG_PATH"],
            "/fonts/config"
        );
        assert_eq!(options.concurrency.max_concurrent_conversions, 6);
        assert_eq!(options.concurrency.max_queue_length, 12);
        assert_eq!(options.concurrency.queue_timeout, TimeSpan::from_secs(9));
        assert_eq!(options.conversion_timeout, TimeSpan::from_secs(120));
        assert_eq!(options.max_signal_wait, TimeSpan::from_secs(20));
        assert_eq!(options.network.mode, NetworkMode::AllowList);
        assert_eq!(
            options.network.allowed_origins,
            ["https://assets.example.test"]
        );
        assert_eq!(options.network.max_requests, 25);
    }

    #[test]
    fn defaults_are_valid_and_bounded() {
        let options = EngineOptions::from_config(&Config::default()).unwrap();
        let processors = thread::available_parallelism().map_or(1, usize::from);
        assert_eq!(
            options.concurrency.max_concurrent_conversions,
            i32::try_from(processors.min(8)).unwrap()
        );
        assert_eq!(options.concurrency.max_queue_length, 100);
        assert_eq!(options.concurrency.queue_timeout, TimeSpan::from_secs(30));
        assert!(options.conversion_timeout.is_infinite());
        assert!(options.max_signal_wait.is_infinite());
        assert_eq!(options.browser.max_conversions_per_process, 1000);
        assert_eq!(
            options.browser.max_process_lifetime,
            TimeSpan::from_secs(3600)
        );
        assert!(options.browser.idle_timeout.is_infinite());
        assert!(!options.browser.warm_up_on_startup);
        assert_eq!(options.browser.transport, BrowserTransport::Pipe);
        assert_eq!(options.network.mode, NetworkMode::Disabled);
    }

    #[test]
    fn the_containers_memory_is_shared_by_the_conversions_and_the_browser() {
        let gibibyte = "1073741824\n";
        for (configured, container, conversions, page, browser) in [
            (None, None, 1, None, None),
            (None, Some("max\n"), 1, None, None),
            (None, Some(gibibyte), 1, Some(824), Some(640)),
            (None, Some(gibibyte), 2, Some(412), Some(640)),
            // In whole mebibytes.
            (None, Some("4294967296"), 3, Some(1298), Some(2176)),
            (None, Some("1073741825"), 1, Some(824), Some(640)),
            (Some(400_000_001), None, 1, Some(381), None),
            (None, Some(gibibyte), 8, Some(256), Some(640)),
            (None, Some("134217728\n"), 1, Some(256), Some(384)),
            (Some(0), Some(gibibyte), 1, None, None),
            (
                Some(300 * 1024 * 1024),
                Some(gibibyte),
                4,
                Some(300),
                Some(640),
            ),
        ] {
            let container = || container.map(str::to_owned);
            let bytes = |mebibytes: Option<u64>| mebibytes.map(|count| count * MEBIBYTE);
            assert_eq!(
                memory_limits(configured, container, conversions),
                MemoryLimits {
                    page: bytes(page),
                    browser: bytes(browser)
                }
            );
        }
    }

    #[test]
    fn a_limit_that_no_page_can_live_with_is_refused() {
        for (bytes, valid) in [
            (0, true),
            (268_435_456, true),
            (268_435_455, false),
            (512, false),
            (-1, false),
        ] {
            let mut options = EngineOptions::default();
            options.browser.max_process_memory = Some(bytes);
            assert_eq!(options.validate().is_ok(), valid, "{bytes}");
        }
    }

    #[test]
    fn every_invalid_option_is_reported() {
        let mut options = EngineOptions::default();
        options.concurrency.max_concurrent_conversions = 0;
        options.concurrency.max_queue_length = -1;
        options.browser.command_timeout = TimeSpan::ZERO;
        options.browser.max_process_memory = Some(-1);
        options.conversion_timeout = TimeSpan::from_secs(-5);
        options.max_signal_wait = TimeSpan::ZERO;
        assert_eq!(
            failures(&options),
            [
                "ReportsEngine:Browser:CommandTimeout must be greater than zero.",
                "ReportsEngine:ConversionTimeout must be greater than zero, or infinite (-00:00:00.001).",
                "ReportsEngine:MaxSignalWait must be greater than zero, or infinite (-00:00:00.001).",
                "ReportsEngine:Browser:MaxProcessMemory is in bytes and must be 0 (unlimited) or at least 268435456 (256 MiB).",
                "ReportsEngine:Concurrency:MaxConcurrentConversions must be at least 1.",
                "ReportsEngine:Concurrency:MaxQueueLength must not be negative.",
            ]
        );
    }

    #[test]
    fn invalid_network_policies_are_rejected() {
        let mut options = EngineOptions::default();
        options.network.mode = NetworkMode::AllowList;
        options.network.max_requests = 0;
        options.network.request_timeout = TimeSpan::ZERO;
        assert_eq!(failures(&options).len(), 3);

        let error = EngineOptions::from_config(&config(&[("Network:Mode", "Open")])).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Failed to convert configuration value 'Open' at 'ReportsEngine:Network:Mode'."
        );
    }
}
