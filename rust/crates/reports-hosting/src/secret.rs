use std::fmt;

/// A credential. `Debug` hides it and there is no `Display`, so it reaches a log or a message only
/// through [`Secret::expose`].
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Whether the credential can travel in a header: at most 1024 characters (the server's own
    /// limit) of printable ASCII without spaces, and not empty.
    pub fn is_header_safe(&self) -> bool {
        (1..=1024).contains(&self.0.len()) && self.0.bytes().all(|b| b.is_ascii_graphic())
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_hides_the_value() {
        assert_eq!(format!("{:?}", Secret::new("hunter2")), "[redacted]");
    }

    #[test]
    fn only_printable_ascii_without_spaces_fits_a_header() {
        assert!(Secret::new("gateway.0123").is_header_safe());
        assert!(Secret::new("k".repeat(1024)).is_header_safe());
        for bad in [
            "",
            "two words",
            "line\nbreak",
            "caf\u{e9}",
            "del\u{7f}",
            &"k".repeat(1025),
        ] {
            assert!(!Secret::new(bad).is_header_safe(), "{bad:?}");
        }
    }
}
