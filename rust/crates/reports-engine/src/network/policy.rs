use std::{
    collections::HashSet,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

use url::{Host, Url};

use crate::{NetworkMode, NetworkOptions};

/// Decides which assets a document may load.
#[derive(Debug)]
pub(crate) struct AssetPolicy {
    enabled: bool,
    origins: HashSet<String>,
}

impl AssetPolicy {
    pub(crate) fn new(options: &NetworkOptions) -> Self {
        Self {
            enabled: options.mode == NetworkMode::AllowList,
            origins: options
                .allowed_origins
                .iter()
                .filter_map(|origin| Some(web_origin(&Url::parse(origin).ok()?)))
                .collect(),
        }
    }

    pub(crate) fn allows(&self, url: &Url) -> bool {
        self.enabled
            && is_web(url)
            && !has_credentials(url)
            && self.origins.contains(&web_origin(url))
    }
}

/// Whether `value` is exactly an HTTP(S) origin: no credentials, path, query, or wildcard.
pub(crate) fn is_valid_origin(value: &str) -> bool {
    let Ok(url) = Url::parse(value) else {
        return false;
    };
    let valid_host = match url.host() {
        Some(Host::Domain(domain)) => domain
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_')),
        Some(Host::Ipv4(_) | Host::Ipv6(_)) => true,
        None => false,
    };
    is_web(&url)
        && valid_host
        && !has_credentials(&url)
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none()
}

fn is_web(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

fn has_credentials(url: &Url) -> bool {
    !url.username().is_empty() || url.password().is_some()
}

/// Scheme, host, and port; the parser has lower-cased and punycoded the host.
pub(super) fn web_origin(url: &Url) -> String {
    url.origin().ascii_serialization()
}

/// A conservative filter for global unicast addresses. Infrastructure egress rules are still needed:
/// this knows nothing about a deployment's routes or public virtual addresses.
pub(super) fn is_public_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_public_v4(address),
        IpAddr::V6(address) => address
            .to_ipv4_mapped()
            .map_or_else(|| is_public_v6(address), is_public_v4),
    }
}

fn is_public_v4(address: Ipv4Addr) -> bool {
    !matches!(
        address.octets(),
        [0 | 10 | 127 | 224.., ..]
            | [100, 64..=127, ..]
            | [169, 254, ..]
            | [172, 16..=31, ..]
            | [192, 168, ..]
            | [192, 0, 0 | 2, _]
            | [192, 88, 99, _]
            | [198, 18 | 19, ..]
            | [198, 51, 100, _]
            | [203, 0, 113, _]
            // Azure's platform address looks public but exposes host services.
            | [168, 63, 129, 16]
    )
}

fn is_public_v6(address: Ipv6Addr) -> bool {
    let segments = address.segments();
    segments[0] & 0xe000 == 0x2000
        && !(segments[0] == 0x2001 && segments[1] < 0x0200)
        && !(segments[0] == 0x2001 && segments[1] == 0x0db8)
        && segments[0] != 0x2002
        && !(segments[0] == 0x3fff && segments[1] & 0xf000 == 0)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(crate) fn options() -> NetworkOptions {
        NetworkOptions {
            mode: NetworkMode::AllowList,
            allowed_origins: vec!["https://assets.example.test".to_owned()],
            ..NetworkOptions::default()
        }
    }

    #[test]
    fn nonpublic_and_platform_addresses_are_denied() {
        for address in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "168.63.129.16",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "192.0.2.1",
            "198.18.0.1",
            "203.0.113.9",
            "::1",
            "::",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "fd00::1",
            "fe80::1",
            "2002:7f00:0001::",
            "2001:db8::1",
            "2001::1",
            "3fff::1",
            "64:ff9b::7f00:1",
        ] {
            assert!(!is_public_address(address.parse().unwrap()), "{address}");
        }
    }

    #[test]
    fn global_unicast_addresses_are_eligible() {
        for address in [
            "8.8.8.8",
            "1.1.1.1",
            "172.32.0.1",
            "100.128.0.1",
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
        ] {
            assert!(is_public_address(address.parse().unwrap()), "{address}");
        }
    }

    #[test]
    fn only_exact_origins_are_valid_configuration() {
        for origin in [
            "https://assets.example.test/path",
            "https://assets.example.test?query",
            "https://user:secret@assets.example.test",
            "https://*.example.test",
            "file:///etc/passwd",
            "assets.example.test",
            "",
        ] {
            assert!(!is_valid_origin(origin), "{origin}");
        }
        for origin in [
            "https://assets.example.test",
            "https://assets.example.test/",
            "http://1.1.1.1:8080",
            "https://[2606:4700:4700::1111]",
            "https://bücher.example",
        ] {
            assert!(is_valid_origin(origin), "{origin}");
        }
    }

    #[test]
    fn allowlists_match_the_exact_scheme_host_and_port() {
        let policy = AssetPolicy::new(&options());
        let allows = |url: &str| policy.allows(&Url::parse(url).unwrap());
        assert!(allows("https://assets.example.test/image.png?x=1"));
        assert!(allows("https://ASSETS.example.test:443/image.png"));
        for url in [
            "http://assets.example.test/image.png",
            "https://assets.example.test:444/image.png",
            "https://assets.example.test.attacker.test/image.png",
            "https://attacker.test@assets.example.test/image.png",
            "https://sub.assets.example.test/image.png",
            "wss://assets.example.test/socket",
        ] {
            assert!(!allows(url), "{url}");
        }

        let disabled = NetworkOptions {
            mode: NetworkMode::Disabled,
            ..options()
        };
        let url = Url::parse("https://assets.example.test/image.png").unwrap();
        assert!(!AssetPolicy::new(&disabled).allows(&url));
    }
}
