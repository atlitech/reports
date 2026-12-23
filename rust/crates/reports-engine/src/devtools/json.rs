//! Finds the members of a JSON object without parsing their values.
//!
//! A `DevTools` message is a small envelope around one value that can be megabytes long: a chunk of
//! PDF in base64, or an event quoting a data URI. The envelope only needs to know where that value
//! ends, and finding the closing quote with `memchr` is about ten times faster than validating the
//! string with `serde_json` (35 against 3.5 GB/s on an M-series core), which would cost more than
//! reading the message from the socket.

use std::ops::Range;

/// The input is not a JSON object, as far as the scanner looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("malformed JSON")]
pub(crate) struct Malformed;

/// A member of an object: its name as written, and where its value is.
pub(crate) type Member<'a> = (&'a [u8], Range<usize>);

/// Iterates over the members of the object `json` holds. Values are skipped, not validated; whoever
/// reads one parses it.
pub(crate) fn members(json: &[u8]) -> Members<'_> {
    Members {
        json,
        position: 0,
        state: State::Start,
    }
}

/// The contents of a JSON string, still escaped, or `None` for any other value.
pub(crate) fn string_contents(value: &[u8]) -> Option<&[u8]> {
    value.strip_prefix(b"\"")?.strip_suffix(b"\"")
}

pub(crate) struct Members<'a> {
    json: &'a [u8],
    position: usize,
    state: State,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Start,
    AfterMember,
    Done,
}

impl<'a> Iterator for Members<'a> {
    type Item = Result<Member<'a>, Malformed>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.state == State::Done {
            return None;
        }
        let member = self.member();
        if !matches!(member, Ok(Some(_))) {
            self.state = State::Done;
        }
        member.transpose()
    }
}

impl<'a> Members<'a> {
    fn member(&mut self) -> Result<Option<Member<'a>>, Malformed> {
        let first = self.state == State::Start;
        if first {
            self.expect(b'{')?;
            self.state = State::AfterMember;
        }
        match self.peek()? {
            b'}' => return Ok(None),
            b',' if !first => self.position += 1,
            _ if first => {}
            _ => return Err(Malformed),
        }

        let name = self.value()?;
        let name = string_contents(&self.json[name]).ok_or(Malformed)?;
        self.expect(b':')?;
        Ok(Some((name, self.value()?)))
    }

    /// The next byte that is not whitespace.
    fn peek(&mut self) -> Result<u8, Malformed> {
        while let Some(&byte) = self.json.get(self.position) {
            if !byte.is_ascii_whitespace() {
                return Ok(byte);
            }
            self.position += 1;
        }
        Err(Malformed)
    }

    fn expect(&mut self, expected: u8) -> Result<(), Malformed> {
        if self.peek()? != expected {
            return Err(Malformed);
        }
        self.position += 1;
        Ok(())
    }

    fn value(&mut self) -> Result<Range<usize>, Malformed> {
        let first = self.peek()?;
        let start = self.position;
        self.position = match first {
            b'"' => skip_string(self.json, start),
            b'{' | b'[' => skip_nested(self.json, start),
            _ => skip_literal(self.json, start),
        }
        .ok_or(Malformed)?;
        Ok(start..self.position)
    }
}

/// The position after the string that starts at `start`.
fn skip_string(json: &[u8], start: usize) -> Option<usize> {
    let mut position = start + 1;
    loop {
        position += memchr::memchr2(b'"', b'\\', json.get(position..)?)?;
        if json[position] == b'"' {
            return Some(position + 1);
        }
        position += 2;
    }
}

/// The position after the object or array that starts at `start`.
fn skip_nested(json: &[u8], start: usize) -> Option<usize> {
    let mut depth = 0_usize;
    let mut position = start;
    loop {
        match json.get(position)? {
            b'"' => {
                position = skip_string(json, position)?;
                continue;
            }
            b'{' | b'[' => depth += 1,
            b'}' | b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(position + 1);
                }
            }
            _ => {}
        }
        position += 1;
    }
}

/// The position after the number, Boolean, or null that starts at `start`.
fn skip_literal(json: &[u8], start: usize) -> Option<usize> {
    let length = json[start..]
        .iter()
        .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'+' | b'.'))
        .count();
    (length > 0).then_some(start + length)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(json: &str) -> Result<Vec<(&str, &str)>, Malformed> {
        members(json.as_bytes())
            .map(|member| {
                let (name, value) = member?;
                Ok((std::str::from_utf8(name).unwrap(), &json[value]))
            })
            .collect()
    }

    #[test]
    fn members_are_found_whatever_their_values_hold() {
        assert_eq!(
            parsed(
                r#" { "id" : 5 ,"result":{"a":"}\"]","b":[1,{"c":null}]}, "s":"x\\","n":-1.5e+3,"t":true } "#
            )
            .unwrap(),
            [
                ("id", "5"),
                ("result", r#"{"a":"}\"]","b":[1,{"c":null}]}"#),
                ("s", r#""x\\""#),
                ("n", "-1.5e+3"),
                ("t", "true"),
            ]
        );
        assert_eq!(parsed("{}").unwrap(), []);
    }

    #[test]
    fn broken_objects_are_malformed() {
        for json in [
            "",
            "[]",
            "5",
            "{",
            r#"{"id": "not a number" "#,
            r#"{"id" 5}"#,
            r#"{"id":}"#,
            r#"{"id":5 "x":6}"#,
            r#"{,"id":5}"#,
            r#"{"a":"unterminated\"}"#,
            r#"{"a":{"b":1}"#,
            "{a:1}",
        ] {
            assert_eq!(parsed(json), Err(Malformed), "{json}");
        }
    }
}
