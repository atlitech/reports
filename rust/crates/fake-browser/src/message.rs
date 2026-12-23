//! Reads the routing fields of a `DevTools` command without parsing the rest of it.

/// The fields of `{"id":…,"method":…,"sessionId":…,"params":…}` that routing needs.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Command<'a> {
    pub id: u64,
    pub method: &'a str,
    pub session: Option<&'a str>,
    /// The `params` object as sent; cut short when the message was.
    pub params: &'a [u8],
}

/// Finds the routing fields, in any order. `head` is the start of the message and `tail` its end, when
/// `head` is not all of it. `None` when the message has no id or no method.
pub fn route<'a>(head: &'a [u8], tail: &'a [u8]) -> Option<Command<'a>> {
    let mut command = Command::default();
    let mut id = None;
    let mut position = skip(head, 0, b'{')?;
    while let Some((key, after)) = string(head, position) {
        let Some(start) = skip(head, after, b':') else {
            break;
        };
        let end = value_end(head, start);
        let value = &head[start..end.unwrap_or(head.len())];
        match key {
            b"id" => id = std::str::from_utf8(value).ok()?.trim().parse().ok(),
            b"method" => command.method = text(value)?,
            b"sessionId" => command.session = text(value),
            b"params" => command.params = value,
            _ => {}
        }
        let Some(next) = end.and_then(|end| skip(head, end, b',')) else {
            break;
        };
        position = next;
    }
    // A long document cut the head: a sender that writes the session last has it in the tail.
    if command.session.is_none() && !tail.is_empty() {
        command.session = find(tail, b"\"sessionId\"")
            .and_then(|at| skip(tail, at + 11, b':'))
            .and_then(|start| text(&tail[start..value_end(tail, start)?]));
    }
    command.id = id?;
    (!command.method.is_empty()).then_some(command)
}

/// The string or number `name` holds at the top level of `object`, without its quotes.
pub fn field<'a>(object: &'a [u8], name: &str) -> Option<&'a str> {
    let mut position = skip(object, 0, b'{')?;
    while let Some((key, after)) = string(object, position) {
        let start = skip(object, after, b':')?;
        let end = value_end(object, start)?;
        if key == name.as_bytes() {
            let value = std::str::from_utf8(&object[start..end]).ok()?.trim();
            return Some(value.trim_matches('"'));
        }
        position = skip(object, end, b',')?;
    }
    None
}

pub fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn text(value: &[u8]) -> Option<&str> {
    let value = value.strip_prefix(b"\"")?.strip_suffix(b"\"")?;
    std::str::from_utf8(value).ok()
}

/// The position after `expected`, skipping white space around it.
fn skip(json: &[u8], position: usize, expected: u8) -> Option<usize> {
    let position = white(json, position);
    (json.get(position) == Some(&expected)).then(|| white(json, position + 1))
}

fn white(json: &[u8], position: usize) -> usize {
    json[position..]
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .map_or(json.len(), |offset| position + offset)
}

/// The contents of the string at `position`, still escaped, and the position after it.
fn string(json: &[u8], position: usize) -> Option<(&[u8], usize)> {
    if json.get(position) != Some(&b'"') {
        return None;
    }
    let start = position + 1;
    let mut index = start;
    while let Some(&byte) = json.get(index) {
        match byte {
            b'"' => return Some((&json[start..index], index + 1)),
            b'\\' => index += 2,
            _ => index += 1,
        }
    }
    None
}

/// The position after the value at `position`, or `None` when it is cut.
fn value_end(json: &[u8], position: usize) -> Option<usize> {
    let mut depth = 0_u32;
    let mut index = position;
    while let Some(&byte) = json.get(index) {
        match byte {
            b'"' => {
                index = string(json, index)?.1;
                if depth == 0 {
                    return Some(index);
                }
                continue;
            }
            b'{' | b'[' => depth += 1,
            b'}' | b']' | b',' if depth == 0 => return Some(index),
            b'}' | b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index + 1);
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_command_as_the_net_engine_writes_it() {
        let json = br#"{"id":7,"method":"IO.read","sessionId":"AB","params":{"handle":"3","size":1048576}}"#;
        let command = route(json, b"").unwrap();
        assert_eq!(
            (command.id, command.method, command.session),
            (7, "IO.read", Some("AB"))
        );
        assert_eq!(field(command.params, "handle"), Some("3"));
        assert_eq!(field(command.params, "size"), Some("1048576"));
        assert_eq!(field(command.params, "missing"), None);
    }

    #[test]
    fn reads_fields_in_any_order_and_ignores_nested_ones() {
        let json = br#"{ "method" : "M.m", "params" : {"id":1,"sessionId":"no","s":"\"}{"}, "sessionId":"S", "id" : 12 }"#;
        let command = route(json, b"").unwrap();
        assert_eq!(
            (command.id, command.method, command.session),
            (12, "M.m", Some("S"))
        );
    }

    #[test]
    fn finds_the_session_after_a_cut_document() {
        let head =
            br#"{"id":3,"method":"Page.setDocumentContent","params":{"frameId":"F","html":"<!do"#;
        let command = route(head, br#"</html>"},"sessionId":"S9"}"#).unwrap();
        assert_eq!((command.id, command.session), (3, Some("S9")));
        assert_eq!(field(command.params, "frameId"), Some("F"));
        assert_eq!(field(command.params, "html"), None);
    }

    #[test]
    fn rejects_what_is_not_a_command() {
        assert_eq!(route(b"[]", b""), None);
        assert_eq!(route(br#"{"id":1}"#, b""), None);
        assert_eq!(route(br#"{"method":"x"}"#, b""), None);
    }
}
