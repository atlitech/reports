use reports_core::TimeSpan;

use crate::{error::EngineError, format::double};

/// A `DevTools` command, written as JSON while it is built:
/// `{"id":…,"method":…,"sessionId":…,"params":{…}}`.
///
/// The document is escaped once, straight into the buffer that is masked in place and written to the
/// socket.
#[derive(Debug)]
pub(crate) struct Message {
    pub(super) id: i32,
    pub(super) method: &'static str,
    pub(super) timeout: TimeSpan,
    buffer: Vec<u8>,
    has_parameters: bool,
    invalid: Option<&'static str>,
}

impl Message {
    pub(super) fn new(
        id: i32,
        method: &'static str,
        session_id: Option<&str>,
        timeout: TimeSpan,
    ) -> Self {
        let mut message = Self {
            id,
            method,
            timeout,
            buffer: Vec::with_capacity(256),
            has_parameters: false,
            invalid: None,
        };
        message.raw(&format!("{{\"id\":{id},\"method\":\"{method}\""));
        if let Some(session_id) = session_id {
            message.raw(",\"sessionId\":");
            message.escaped(session_id);
        }
        message.raw(",\"params\":{");
        message
    }

    pub(crate) fn string(mut self, name: &'static str, value: &str) -> Self {
        self.name(name);
        // Markup escapes a quote or line break every few dozen bytes; leave room for them so that a
        // large document does not outgrow the buffer and get copied.
        self.buffer.reserve(value.len() + value.len() / 8 + 16);
        self.escaped(value);
        self
    }

    pub(crate) fn bool(mut self, name: &'static str, value: bool) -> Self {
        self.name(name);
        self.raw(if value { "true" } else { "false" });
        self
    }

    /// A parameter that is an object, as JSON.
    pub(crate) fn object(mut self, name: &'static str, json: &'static str) -> Self {
        self.name(name);
        self.raw(json);
        self
    }

    pub(crate) fn int(mut self, name: &'static str, value: i32) -> Self {
        self.name(name);
        self.raw(&value.to_string());
        self
    }

    pub(crate) fn number(mut self, name: &'static str, value: f64) -> Self {
        self.name(name);
        if value.is_finite() {
            self.raw(&double(value));
        } else {
            self.invalid = Some(name);
        }
        self
    }

    pub(crate) fn base64(mut self, name: &'static str, value: &[u8]) -> Self {
        self.name(name);
        self.buffer.push(b'"');
        base64_simd::STANDARD.encode_append(value, &mut self.buffer);
        self.buffer.push(b'"');
        self
    }

    /// The finished JSON.
    pub(super) fn finish(mut self) -> Result<Vec<u8>, EngineError> {
        if let Some(name) = self.invalid {
            // Only a conversion's options are such numbers.
            return Err(EngineError::InvalidOptions(format!(
                "'{name}' is not a finite number."
            )));
        }
        self.raw("}}");
        Ok(self.buffer)
    }

    fn name(&mut self, name: &str) {
        if self.has_parameters {
            self.buffer.push(b',');
        }
        self.has_parameters = true;
        self.raw("\"");
        self.raw(name);
        self.raw("\":");
    }

    fn raw(&mut self, text: &str) {
        self.buffer.extend_from_slice(text.as_bytes());
    }

    fn escaped(&mut self, text: &str) {
        serde_json::to_writer(&mut self.buffer, text)
            .expect("writing a string to memory cannot fail");
    }
}

#[cfg(test)]
impl Message {
    pub(crate) fn detached(method: &'static str) -> Self {
        Self::new(1, method, None, TimeSpan::from_secs(1))
    }

    pub(crate) fn timeout(mut self, timeout: TimeSpan) -> Self {
        self.timeout = timeout;
        self
    }

    pub(crate) fn json(self) -> serde_json::Value {
        serde_json::from_slice(&self.finish().unwrap()).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(session: Option<&str>) -> Message {
        Message::new(7, "Test.method", session, TimeSpan::from_secs(1))
    }

    #[test]
    fn a_command_is_written_as_devtools_expects_it() {
        let written = message(Some("s-1"))
            .string("html", "<p class=\"a\">é\\ \u{2028}\u{1}\n</p>")
            .bool("flag", true)
            .int("size", -3)
            .number("scale", 1.0)
            .number("width", 8.27)
            .base64("body", &[0xFB, 0xFF, 0xFF])
            .object("bounds", r#"{"a":1}"#)
            .finish()
            .unwrap();
        assert_eq!(
            String::from_utf8(written).unwrap(),
            "{\"id\":7,\"method\":\"Test.method\",\"sessionId\":\"s-1\",\"params\":{\
             \"html\":\"<p class=\\\"a\\\">é\\\\ \u{2028}\\u0001\\n</p>\",\
             \"flag\":true,\"size\":-3,\"scale\":1,\"width\":8.27,\"body\":\"+///\",\"bounds\":{\"a\":1}}}"
        );
        assert_eq!(
            String::from_utf8(message(None).finish().unwrap()).unwrap(),
            r#"{"id":7,"method":"Test.method","params":{}}"#
        );
    }

    #[test]
    fn a_number_json_cannot_hold_is_an_error() {
        let error = message(None).number("scale", f64::NAN).finish();
        assert_eq!(
            error.unwrap_err().to_string(),
            "'scale' is not a finite number."
        );
    }
}
