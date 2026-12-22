//! Product tenant identifiers: 1 to 63 lowercase letters, digits, and hyphens, starting with a
//! letter or digit. They name Key Vault secrets and files, so nothing else is allowed.

pub const RULE: &str = "A tenant ID is 1 to 63 lowercase letters, digits, and hyphens, starting with a letter or digit.";

pub fn is_valid(value: &str) -> bool {
    (1..=63).contains(&value.len())
        && !value.starts_with('-')
        && value
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_tenant_ids() {
        for value in [
            "a",
            "0",
            "acme",
            "acme-eu-1",
            "9lives",
            "a-",
            &"a".repeat(63),
        ] {
            assert!(is_valid(value), "{value}");
        }
    }

    #[test]
    fn invalid_tenant_ids() {
        for value in [
            "",
            "-acme",
            "Acme",
            "acme_eu",
            "acme.eu",
            "acme/eu",
            "../acme",
            " acme",
            "acme\n",
            "\u{e4}cme",
            &"a".repeat(64),
        ] {
            assert!(!is_valid(value), "{value:?}");
        }
    }
}
