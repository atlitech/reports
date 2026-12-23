//! Where the server's configuration comes from, and the host settings: addresses, HTTP limits,
//! allowed host names, and the shutdown budget.

use std::{
    fmt,
    net::{IpAddr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};

use reports_core::{TimeSpan, config::Config, config::ConfigError};

/// The `appsettings.json` the server ships with, for when none is on disk.
const EMBEDDED_SETTINGS: &str = include_str!("../appsettings.json");

/// A server that cannot start. The message is the .NET server's.
#[derive(Debug, thiserror::Error)]
pub enum StartupError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Io(String, #[source] std::io::Error),
}

impl StartupError {
    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }
}

/// Layers the configuration as ASP.NET Core does: `DOTNET_` and `ASPNETCORE_` variables without
/// their prefix, the settings files, every environment variable, then the arguments.
pub fn load(
    variables: impl IntoIterator<Item = (String, String)>,
    arguments: Vec<String>,
) -> Result<Config, StartupError> {
    let variables: Vec<_> = variables.into_iter().collect();
    let mut config = Config::default();
    for prefix in ["DOTNET_", "ASPNETCORE_"] {
        config.add_environment(variables.iter().filter_map(|(name, value)| {
            let start = name.get(..prefix.len())?;
            start
                .eq_ignore_ascii_case(prefix)
                .then(|| (name[prefix.len()..].to_owned(), value.clone()))
        }));
    }

    // The arguments may name the environment and the content root, which pick the files.
    let mut host = config.clone();
    host.add_arguments(arguments.iter().cloned());
    let root = content_root(&host);
    match read_settings(&root.join("appsettings.json"))? {
        Some(text) => config.add_json(&text)?,
        None => config.add_json(EMBEDDED_SETTINGS)?,
    }
    let environment = environment(&host);
    if let Some(text) = read_settings(&root.join(format!("appsettings.{environment}.json")))? {
        config.add_json(&text)?;
    }

    config.add_environment(variables);
    config.add_arguments(arguments);
    Ok(config)
}

/// The directory of the settings files: `contentRoot`, else the current directory when it holds an
/// `appsettings.json`, else the binary's own.
pub(crate) fn content_root(config: &Config) -> PathBuf {
    if let Some(root) = config.get("contentRoot").filter(|root| !root.is_empty()) {
        return PathBuf::from(root);
    }
    let current = std::env::current_dir().unwrap_or_default();
    if current.join("appsettings.json").is_file() {
        return current;
    }
    std::env::current_exe()
        .ok()
        .and_then(|binary| binary.parent().map(Path::to_owned))
        .unwrap_or(current)
}

pub(crate) fn environment(config: &Config) -> String {
    config
        .get("environment")
        .filter(|name| !name.is_empty())
        .unwrap_or("Production")
        .to_owned()
}

fn read_settings(path: &Path) -> Result<Option<String>, StartupError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text.trim_start_matches('\u{feff}').to_owned())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(StartupError::Io(
            format!(
                "Failed to load configuration from file '{}': {error}",
                path.display()
            ),
            error,
        )),
    }
}

/// Where to listen. Only `http`: TLS ends in front of the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Endpoint {
    /// Every interface, IPv6 and IPv4.
    Any(u16),
    /// Both loopback addresses.
    Localhost(u16),
    Address(SocketAddr),
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Any(port) => write!(f, "http://[::]:{port}"),
            Self::Localhost(port) => write!(f, "http://localhost:{port}"),
            Self::Address(address) => write!(f, "http://{address}"),
        }
    }
}

/// The endpoints in Kestrel's order of precedence: `Kestrel:Endpoints`, `urls`, `HTTP_PORTS`.
pub(crate) fn endpoints(config: &Config) -> Result<Vec<Endpoint>, StartupError> {
    let mut endpoints = Vec::new();
    for name in config.children("Kestrel:Endpoints") {
        let key = format!("Kestrel:Endpoints:{name}:Url");
        let url = config
            .get(&key)
            .filter(|url| !url.is_empty())
            .ok_or_else(|| {
                StartupError::invalid(format!(
                    "The endpoint {name} is missing the required 'Url' parameter."
                ))
            })?;
        endpoints.push(parse_url(url)?);
    }
    let list = |key: &str| {
        let value = config.get(key).unwrap_or_default();
        value
            .split(';')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    if endpoints.is_empty() {
        for url in list("urls") {
            endpoints.push(parse_url(&url)?);
        }
    }
    if endpoints.is_empty() {
        for port in list("http_ports") {
            let port = port
                .parse()
                .map_err(|_| StartupError::invalid(format!("Invalid url: 'http://*:{port}'")))?;
            endpoints.push(Endpoint::Any(port));
        }
    }
    if endpoints.is_empty() {
        endpoints.push(Endpoint::Localhost(5000));
    }
    Ok(endpoints)
}

fn parse_url(url: &str) -> Result<Endpoint, StartupError> {
    let invalid = || StartupError::invalid(format!("Invalid url: '{url}'"));
    let (scheme, rest) = url.split_once("://").ok_or_else(invalid)?;
    if scheme.eq_ignore_ascii_case("https") {
        return Err(StartupError::invalid(format!(
            "The server does not serve HTTPS itself: '{url}'. Use http, and end TLS in front of it."
        )));
    }
    if !scheme.eq_ignore_ascii_case("http") {
        return Err(invalid());
    }
    let authority = rest.split('/').next().unwrap_or_default();
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !port.contains(']') => (host, port.parse().map_err(|_| invalid())?),
        _ => (authority, 80),
    };
    if host.is_empty() {
        return Err(invalid());
    }
    if host.eq_ignore_ascii_case("localhost") {
        return Ok(Endpoint::Localhost(port));
    }
    let address = host.trim_start_matches('[').trim_end_matches(']');
    Ok(match address.parse::<IpAddr>() {
        Ok(address) if address != Ipv6Addr::UNSPECIFIED => {
            Endpoint::Address(SocketAddr::new(address, port))
        }
        // `*`, `+`, and any other name mean every interface too.
        _ => Endpoint::Any(port),
    })
}

/// The `Kestrel:Limits` that apply to HTTP/1.1.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct HttpLimits {
    /// `None` for no limit.
    pub(crate) max_request_body_size: Option<u64>,
    pub(crate) max_request_line_size: usize,
    pub(crate) max_request_headers_total_size: usize,
    pub(crate) max_request_header_count: usize,
    /// `None` for no limit.
    pub(crate) max_concurrent_connections: Option<usize>,
    /// Older connections close after their response, so that clients spread over new servers.
    pub(crate) max_connection_age: Duration,
    pub(crate) keep_alive_timeout: Duration,
    pub(crate) request_headers_timeout: Duration,
    pub(crate) min_request_body_data_rate: Option<DataRate>,
    pub(crate) min_response_data_rate: Option<DataRate>,
}

/// The slowest a client may send a request body or take a response, after a grace period.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct DataRate {
    pub(crate) bytes_per_second: f64,
    pub(crate) grace_period: Duration,
}

impl HttpLimits {
    pub(crate) fn from_config(config: &Config) -> Result<Self, StartupError> {
        let key = |name: &str| format!("Kestrel:Limits:{name}");
        let size = |name: &str, default: usize| {
            let value = config.parse_or(&key(name), default)?;
            if value == 0 {
                Err(not_positive())
            } else {
                Ok(value)
            }
        };
        let timeout = |name: &str, default: i64| {
            let value = config.parse_or(&key(name), TimeSpan::from_secs(default))?;
            if value <= TimeSpan::ZERO && !value.is_infinite() {
                return Err(StartupError::invalid(
                    "Value must be a positive TimeSpan. (Parameter 'value')",
                ));
            }
            Ok::<_, StartupError>(value.limit().unwrap_or(FOREVER))
        };
        // An empty value is a .NET null: no limit.
        let max_request_body_size = match config.get(&key("MaxRequestBodySize")) {
            None => Some(30_000_000),
            Some(_) => config.parse(&key("MaxRequestBodySize"))?,
        };
        let max_concurrent_connections = match config.get(&key("MaxConcurrentConnections")) {
            None => Some(1000),
            Some(_) => config.parse(&key("MaxConcurrentConnections"))?,
        };
        if max_concurrent_connections == Some(0) {
            return Err(not_positive());
        }
        let data_rate = |name: &str| {
            let rate = key(name);
            if config.get(&rate) == Some("") {
                return Ok(None);
            }
            let bytes_per_second = config.parse_or(&format!("{rate}:BytesPerSecond"), 240.0)?;
            let grace: TimeSpan =
                config.parse_or(&format!("{rate}:GracePeriod"), TimeSpan::from_secs(5))?;
            if bytes_per_second <= 0.0 || grace <= TimeSpan::from_secs(1) {
                return Err(not_positive());
            }
            Ok(Some(DataRate {
                bytes_per_second,
                grace_period: grace.limit().unwrap_or(FOREVER),
            }))
        };
        Ok(Self {
            max_request_body_size,
            max_request_line_size: size("MaxRequestLineSize", 8 * 1024)?,
            max_request_headers_total_size: size("MaxRequestHeadersTotalSize", 32 * 1024)?,
            max_request_header_count: size("MaxRequestHeaderCount", 100)?,
            max_concurrent_connections,
            max_connection_age: timeout("MaxConnectionAge", 30)?,
            keep_alive_timeout: timeout("KeepAliveTimeout", 130)?,
            request_headers_timeout: timeout("RequestHeadersTimeout", 30)?,
            min_request_body_data_rate: data_rate("MinRequestBodyDataRate")?,
            min_response_data_rate: data_rate("MinResponseDataRate")?,
        })
    }
}

/// Longer than any process runs, and still safe to add to an `Instant`.
pub(crate) const FOREVER: Duration = Duration::from_hours(24 * 365 * 10);

fn not_positive() -> StartupError {
    StartupError::invalid("Value must be a positive number. (Parameter 'value')")
}

/// How long shutdown may take, draining included.
pub(crate) fn shutdown_timeout(config: &Config) -> Result<Duration, StartupError> {
    let timeout: TimeSpan =
        config.parse_or("HostOptions:ShutdownTimeout", TimeSpan::from_secs(80))?;
    if timeout <= TimeSpan::ZERO || timeout > TimeSpan::from_secs(86_400) {
        return Err(StartupError::invalid(
            "HostOptions:ShutdownTimeout must be positive and at most one day.",
        ));
    }
    Ok(timeout.limit().unwrap_or(FOREVER))
}

/// How long the server keeps accepting once it was told to stop, before that budget starts.
pub(crate) fn drain_delay(config: &Config) -> Result<Duration, StartupError> {
    let delay: TimeSpan = config.parse_or("HostOptions:DrainDelay", TimeSpan::ZERO)?;
    if delay < TimeSpan::ZERO || delay > TimeSpan::from_secs(86_400) {
        return Err(StartupError::invalid(
            "HostOptions:DrainDelay must be between zero and one day.",
        ));
    }
    Ok(delay.limit().unwrap_or_default())
}

/// `AllowedHosts`: the host names the server answers to. `None` for any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AllowedHosts(Vec<String>);

impl AllowedHosts {
    pub(crate) fn from_config(config: &Config) -> Option<Self> {
        let hosts: Vec<String> = config
            .get("AllowedHosts")
            .unwrap_or_default()
            .split(';')
            .map(|host| host.trim().to_ascii_lowercase())
            .filter(|host| !host.is_empty())
            .collect();
        let any = hosts.is_empty()
            || hosts
                .iter()
                .any(|host| matches!(host.as_str(), "*" | "[::]" | "0.0.0.0"));
        (!any).then_some(Self(hosts))
    }

    /// Whether a `Host` header names an allowed host, ignoring its port.
    pub(crate) fn contains(&self, header: &str) -> bool {
        let host = match header.rsplit_once(':') {
            Some((host, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => host,
            _ => header,
        };
        let host = host.to_ascii_lowercase();
        self.0
            .iter()
            .any(|allowed| match allowed.strip_prefix("*.") {
                Some(suffix) => host
                    .strip_suffix(suffix)
                    .is_some_and(|sub| sub.len() > 1 && sub.ends_with('.')),
                None => *allowed == host,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(arguments: &[&str]) -> Config {
        let mut config = Config::default();
        config.add_arguments(arguments.iter().map(|&argument| argument.to_owned()));
        config
    }

    #[test]
    fn sources_apply_in_order() {
        let variables = [
            ("ASPNETCORE_URLS", "http://a:1"),
            ("ASPNETCORE_HTTP_PORTS", "8080"),
            ("ReportsEngine__ConversionTimeout", "00:00:45"),
            ("ReportsEngine__Concurrency__MaxQueueLength", "5"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()));
        let config = load(
            variables,
            vec!["--ReportsEngine:Concurrency:MaxQueueLength=7".into()],
        )
        .unwrap();
        assert_eq!(config.get("urls"), Some("http://a:1"));
        assert_eq!(
            config.get("ReportsEngine:ConversionTimeout"),
            Some("00:00:45")
        );
        assert_eq!(
            config.get("ReportsEngine:Concurrency:MaxQueueLength"),
            Some("7")
        );
        assert_eq!(config.get("ReportsEngine:Network:Mode"), Some("Disabled"));
        assert_eq!(
            config.get("ReportsEngine:Browser:WarmUpOnStartup"),
            Some("true")
        );
        assert_eq!(environment(&config), "Production");
    }

    #[test]
    fn a_settings_file_on_disk_replaces_the_embedded_one() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(
            directory.path().join("appsettings.json"),
            r#"{"A":"1","B":"1"}"#,
        )
        .unwrap();
        std::fs::write(
            directory.path().join("appsettings.Test.json"),
            r#"{"B":"2"}"#,
        )
        .unwrap();
        let root = format!("--contentRoot={}", directory.path().display());
        let config = load([], vec![root, "--environment=Test".into()]).unwrap();
        assert_eq!((config.get("A"), config.get("B")), (Some("1"), Some("2")));
        assert_eq!(config.get("ReportsEngine:Network:Mode"), None);
    }

    #[test]
    fn endpoints_follow_kestrel() {
        let of = |arguments: &[&str]| {
            endpoints(&config(arguments)).map(|endpoints| {
                endpoints
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
        };
        assert_eq!(of(&[]).unwrap(), "http://localhost:5000");
        assert_eq!(
            of(&["--http_ports=8080;81"]).unwrap(),
            "http://[::]:8080 http://[::]:81"
        );
        assert_eq!(
            of(&[
                "--http_ports=1",
                "--urls=http://127.0.0.1:0;http://+:90/;http://[::1]:5;http://localhost"
            ])
            .unwrap(),
            "http://127.0.0.1:0 http://[::]:90 http://[::1]:5 http://localhost:80"
        );
        assert_eq!(
            of(&[
                "--urls=http://a:1",
                "--Kestrel:Endpoints:A:Url=http://0.0.0.0:2"
            ])
            .unwrap(),
            "http://0.0.0.0:2"
        );
        assert_eq!(
            of(&["--urls=foo"]).unwrap_err().to_string(),
            "Invalid url: 'foo'"
        );
        assert!(of(&["--urls=https://a"]).is_err());
    }

    #[test]
    fn limits_bind_and_reject_what_dotnet_rejects() {
        let limits = |arguments: &[&str]| HttpLimits::from_config(&config(arguments));
        let defaults = limits(&[]).unwrap();
        assert_eq!(defaults.max_request_body_size, Some(30_000_000));
        assert_eq!(defaults.keep_alive_timeout, Duration::from_secs(130));
        assert_eq!(defaults.max_concurrent_connections, Some(1000));
        assert_eq!(defaults.max_connection_age, Duration::from_secs(30));
        let changed = limits(&[
            "--Kestrel:Limits:MaxRequestBodySize=",
            "--Kestrel:Limits:MinRequestBodyDataRate=",
            "--Kestrel:Limits:KeepAliveTimeout=00:00:10",
            "--Kestrel:Limits:MaxConcurrentConnections=",
            "--Kestrel:Limits:MaxConnectionAge=-00:00:00.001",
        ])
        .unwrap();
        assert_eq!(changed.max_request_body_size, None);
        assert_eq!(changed.min_request_body_data_rate, None);
        assert_eq!(changed.keep_alive_timeout, Duration::from_secs(10));
        assert_eq!(changed.max_concurrent_connections, None);
        assert_eq!(changed.max_connection_age, FOREVER);
        for bad in [
            "--Kestrel:Limits:MaxRequestBodySize=x",
            "--Kestrel:Limits:MaxRequestHeadersTotalSize=0",
            "--Kestrel:Limits:KeepAliveTimeout=00:00:00",
            "--Kestrel:Limits:MaxConcurrentConnections=0",
            "--Kestrel:Limits:MaxConnectionAge=-00:00:01",
        ] {
            assert!(limits(&[bad]).is_err(), "{bad}");
        }
    }

    #[test]
    fn shutdown_needs_a_positive_budget_of_at_most_a_day() {
        let of = |value: &str| {
            shutdown_timeout(&config(&[&format!(
                "--HostOptions:ShutdownTimeout={value}"
            )]))
        };
        assert_eq!(
            shutdown_timeout(&config(&[])).unwrap(),
            Duration::from_secs(80)
        );
        assert_eq!(of("00:00:05").unwrap(), Duration::from_secs(5));
        for bad in ["00:00:00", "-00:00:01", "1.00:00:01", "x"] {
            assert!(of(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_drain_delay_may_be_zero_but_not_negative() {
        let of =
            |value: &str| drain_delay(&config(&[&format!("--HostOptions:DrainDelay={value}")]));
        assert_eq!(drain_delay(&config(&[])).unwrap(), Duration::ZERO);
        assert_eq!(of("00:00:05").unwrap(), Duration::from_secs(5));
        for bad in ["-00:00:00.001", "1.00:00:01", "5s"] {
            assert!(of(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn hosts_match_exactly_or_below_a_wildcard() {
        assert_eq!(
            AllowedHosts::from_config(&config(&["--AllowedHosts=*"])),
            None
        );
        assert_eq!(AllowedHosts::from_config(&config(&[])), None);
        let hosts =
            AllowedHosts::from_config(&config(&["--AllowedHosts=example.com;*.foo.com"])).unwrap();
        for good in ["example.com", "EXAMPLE.com:99", "x.foo.com"] {
            assert!(hosts.contains(good), "{good}");
        }
        for bad in ["a", "foo.com", ".foo.com", "notexample.com", ""] {
            assert!(!hosts.contains(bad), "{bad}");
        }
    }
}
