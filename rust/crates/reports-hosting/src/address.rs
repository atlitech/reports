//! Addresses the gateway sends credentials to.

use url::Url;

/// Parses an absolute `http` or `https` address as strictly as .NET's `Uri` does.
///
/// The WHATWG parser behind [`Url`] repairs what .NET refuses: `https:host`, `https:///host`,
/// backslashes for the slashes, and line breaks inside the address. An address that needs repair to
/// name a host is refused here, so no credential goes to a host the operator did not write.
pub fn parse_http(text: &str) -> Option<Url> {
    let text = text.trim();
    let (scheme, rest) = text.split_once("://")?;
    if !(scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
        || rest.starts_with(['/', '\\'])
        || text.contains(char::is_control)
    {
        return None;
    }
    Url::parse(text).ok()
}

/// Whether `url` is a base address to append a path to and send a credential to: `https` (or `http`
/// when allowed), with no user information, query, or fragment.
pub fn is_service_base(url: &Url, allow_http: bool) -> bool {
    (url.scheme() == "https" || (allow_http && url.scheme() == "http"))
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}

/// `path`, which starts with a slash, under the base address.
pub fn join(base: &Url, path: &str) -> String {
    format!("{}{path}", base.as_str().trim_end_matches('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_written_out_absolute_http_addresses_parse() {
        for (text, expected) in [
            ("https://h", "https://h/"),
            (" HTTPS://H.Example/x/ ", "https://h.example/x/"),
            ("http://[::1]:8080", "http://[::1]:8080/"),
        ] {
            assert_eq!(parse_http(text).unwrap().as_str(), expected);
        }
        for text in [
            "",
            "contoso",
            "renderers/acme",
            "/etc/passwd",
            "https:h/x",
            "https:///h/x",
            "https:\\\\h\\x",
            "https://\\h",
            "https://h\n.evil",
            "https://h:99999/",
            "ftp://h/",
            "file:///etc/passwd",
        ] {
            assert!(parse_http(text).is_none(), "{text:?}");
        }
    }

    #[test]
    fn a_service_base_has_nothing_but_scheme_host_and_path() {
        let check = |text: &str, http| is_service_base(&parse_http(text).unwrap(), http);
        assert!(check("https://h/api", false));
        assert!(!check("http://h/", false) && check("http://h/", true));
        for text in [
            "https://user:secret@h/",
            "https://user@h/",
            "https://h/?key=1",
            "https://h/?",
            "https://h/#x",
        ] {
            assert!(!check(text, true), "{text}");
        }
    }

    #[test]
    fn a_path_goes_under_the_bases_own() {
        let base = |text| parse_http(text).unwrap();
        assert_eq!(join(&base("https://h"), "/convert"), "https://h/convert");
        assert_eq!(
            join(&base("https://h/a/"), "/convert"),
            "https://h/a/convert"
        );
    }
}
