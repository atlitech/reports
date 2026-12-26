//! Reads a conversion request from JSON as `System.Text.Json` does with the .NET server's options:
//! property names match in any letter case, a repeated known property is an error, numbers may be
//! strings (`"NaN"` and `"Infinity"` included), nesting stops at 64, and an error names the JSON
//! path it happened at. A general JSON library cannot give all of that at once, least of all the
//! path, which clients see as the key in the problem's `errors`.

use std::fmt::Write as _;

/// The body as sent. Every member is optional here; `html` is checked by the reader.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct ConvertBody {
    pub(crate) html: Option<String>,
    pub(crate) options: Option<OptionsBody>,
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct OptionsBody {
    pub(crate) orientation: Option<String>,
    pub(crate) paper_size: Option<String>,
    pub(crate) paper_width: Option<f64>,
    pub(crate) paper_height: Option<f64>,
    pub(crate) margins: Option<MarginsBody>,
    pub(crate) print_background: Option<bool>,
    pub(crate) scale: Option<f64>,
    pub(crate) header_template: Option<String>,
    pub(crate) footer_template: Option<String>,
    pub(crate) display_header_footer: Option<bool>,
    pub(crate) page_ranges: Option<String>,
    pub(crate) prefer_css_page_size: Option<bool>,
    pub(crate) generate_tagged_pdf: Option<bool>,
    pub(crate) wait_for_signal: Option<String>,
    pub(crate) wait_timeout_seconds: Option<f64>,
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct MarginsBody {
    pub(crate) top: Option<f64>,
    pub(crate) bottom: Option<f64>,
    pub(crate) left: Option<f64>,
    pub(crate) right: Option<f64>,
}

/// Why a body is not a conversion request, and where in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JsonError {
    pub(crate) path: String,
    pub(crate) message: String,
}

pub(crate) const CONVERT_PROPERTIES: &[&str] = &["html", "options"];
pub(crate) const OPTION_PROPERTIES: &[&str] = &[
    "orientation",
    "paperSize",
    "paperWidth",
    "paperHeight",
    "margins",
    "printBackground",
    "scale",
    "headerTemplate",
    "footerTemplate",
    "displayHeaderFooter",
    "pageRanges",
    "preferCSSPageSize",
    "generateTaggedPdf",
    "waitForSignal",
    "waitTimeoutSeconds",
];
pub(crate) const MARGIN_PROPERTIES: &[&str] = &["top", "bottom", "left", "right"];

const MAX_DEPTH: usize = 64;

/// The result for a body of `null`, which .NET treats as no body at all.
pub(crate) fn parse(json: &[u8]) -> Result<Option<ConvertBody>, JsonError> {
    let json = json.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(json);
    let mut reader = Reader {
        json,
        at: 0,
        path: Vec::new(),
        depth: 0,
    };
    let mut body = ConvertBody::default();
    let present = reader.object("ConvertRequest", CONVERT_PROPERTIES, |reader, property| {
        match property {
            0 => body.html = reader.string()?,
            _ => body.options = reader.options()?,
        }
        Ok(())
    })?;
    reader.skip_whitespace();
    if let Some(&byte) = json.get(reader.at) {
        return Err(reader.syntax(&format!(
            "{} is invalid after a single JSON value. Expected end of data.",
            quote(byte)
        )));
    }
    let Some(seen) = present else {
        return Ok(None);
    };
    if seen & 1 == 0 {
        return Err(JsonError {
            path: "$".into(),
            message: "JSON deserialization for type 'Atli.Reports.Server.Models.ConvertRequest' was missing required properties including: 'html'.".into(),
        });
    }
    Ok(Some(body))
}

struct Reader<'a> {
    json: &'a [u8],
    at: usize,
    /// The names of the properties being read, as written.
    path: Vec<String>,
    depth: usize,
}

/// A string token's contents: the bytes between its quotes.
struct RawString {
    start: usize,
    end: usize,
    escaped: bool,
}

impl Reader<'_> {
    fn options(&mut self) -> Result<Option<OptionsBody>, JsonError> {
        let mut options = OptionsBody::default();
        let present = self.object(
            "PdfOptionsRequest",
            OPTION_PROPERTIES,
            |reader, property| {
                match property {
                    0 => options.orientation = reader.string()?,
                    1 => options.paper_size = reader.string()?,
                    2 => options.paper_width = reader.number()?,
                    3 => options.paper_height = reader.number()?,
                    4 => options.margins = reader.margins()?,
                    5 => options.print_background = reader.boolean()?,
                    6 => options.scale = reader.number()?,
                    7 => options.header_template = reader.string()?,
                    8 => options.footer_template = reader.string()?,
                    9 => options.display_header_footer = reader.boolean()?,
                    10 => options.page_ranges = reader.string()?,
                    11 => options.prefer_css_page_size = reader.boolean()?,
                    12 => options.generate_tagged_pdf = reader.boolean()?,
                    13 => options.wait_for_signal = reader.string()?,
                    _ => options.wait_timeout_seconds = reader.number()?,
                }
                Ok(())
            },
        )?;
        Ok(present.map(|_| options))
    }

    fn margins(&mut self) -> Result<Option<MarginsBody>, JsonError> {
        let mut margins = MarginsBody::default();
        let present = self.object("MarginsRequest", MARGIN_PROPERTIES, |reader, property| {
            let value = reader.number()?;
            match property {
                0 => margins.top = value,
                1 => margins.bottom = value,
                2 => margins.left = value,
                _ => margins.right = value,
            }
            Ok(())
        })?;
        Ok(present.map(|_| margins))
    }

    /// Reads an object or `null`. `read` gets the index of each known property and reads its value;
    /// unknown properties are skipped. Returns the known properties seen, as bits.
    fn object(
        &mut self,
        type_name: &str,
        known: &[&str],
        mut read: impl FnMut(&mut Self, usize) -> Result<(), JsonError>,
    ) -> Result<Option<u32>, JsonError> {
        match self.value_start()? {
            b'{' => {}
            b'n' => return self.literal("null").map(|()| None),
            _ => {
                return Err(self.mismatch(&format!("Atli.Reports.Server.Models.{type_name}")));
            }
        }
        self.enter("object")?;
        let mut seen = 0_u32;
        let mut first = true;
        while let Some(raw) = self.next_name(first)? {
            first = false;
            let name = self.name(&raw);
            let index = known
                .iter()
                .position(|known| known.eq_ignore_ascii_case(&name));
            self.path.push(name);
            match index {
                Some(index) => {
                    if seen & (1 << index) != 0 {
                        return Err(JsonError {
                            path: self.path(),
                            message: format!(
                                "Duplicate property '{}' encountered during deserialization of type 'Atli.Reports.Server.Models.{type_name}'.",
                                known[index]
                            ),
                        });
                    }
                    seen |= 1 << index;
                    read(self, index)?;
                }
                None => self.skip()?,
            }
            self.path.pop();
        }
        Ok(Some(seen))
    }

    /// The next property's name, with its colon consumed, or `None` at the closing brace.
    fn next_name(&mut self, first: bool) -> Result<Option<RawString>, JsonError> {
        match self.peek_token() {
            Some(b'}') => {
                self.at += 1;
                self.depth -= 1;
                return Ok(None);
            }
            Some(b',') if !first => {
                self.at += 1;
                if self.peek_token() == Some(b'}') {
                    return Err(self.syntax("The JSON object contains a trailing comma at the end which is not supported in this mode. Change the reader options."));
                }
            }
            Some(byte) if !first => {
                return Err(self.syntax(&format!(
                    "{} is invalid after a value. Expected either ',', '}}', or ']'.",
                    quote(byte)
                )));
            }
            Some(_) => {}
            None => return Err(self.unfinished()),
        }
        match self.peek_token() {
            Some(b'"') => {}
            Some(byte) => {
                return Err(self.syntax(&format!(
                    "{} is an invalid start of a property name. Expected a '\"'.",
                    quote(byte)
                )));
            }
            None => return Err(self.unfinished()),
        }
        let name = self.string_token()?;
        match self.peek_token() {
            Some(b':') => self.at += 1,
            Some(byte) => {
                return Err(self.syntax(&format!(
                    "{} is invalid after a property name. Expected a ':'.",
                    quote(byte)
                )));
            }
            None => return Err(self.unfinished()),
        }
        Ok(Some(name))
    }

    fn string(&mut self) -> Result<Option<String>, JsonError> {
        match self.value_start()? {
            b'"' => {
                let raw = self.string_token()?;
                self.decode(&raw)
                    .map(Some)
                    .ok_or_else(|| self.not_convertible("System.String"))
            }
            b'n' => self.literal("null").map(|()| None),
            _ => Err(self.mismatch("System.String")),
        }
    }

    fn boolean(&mut self) -> Result<Option<bool>, JsonError> {
        match self.value_start()? {
            b't' => self.literal("true").map(|()| Some(true)),
            b'f' => self.literal("false").map(|()| Some(false)),
            b'n' => self.literal("null").map(|()| None),
            _ => Err(self.mismatch("System.Nullable`1[System.Boolean]")),
        }
    }

    fn number(&mut self) -> Result<Option<f64>, JsonError> {
        const TYPE: &str = "System.Nullable`1[System.Double]";
        match self.value_start()? {
            b'-' | b'0'..=b'9' => {
                let start = self.at;
                self.number_token()?;
                let text = str::from_utf8(&self.json[start..self.at]).unwrap_or_default();
                // A number out of range is infinite, as in .NET.
                Ok(text.parse().ok())
            }
            b'"' => {
                let raw = self.string_token()?;
                self.decode(&raw)
                    .and_then(|text| number_from_string(&text))
                    .map(Some)
                    .ok_or_else(|| self.not_convertible(TYPE))
            }
            b'n' => self.literal("null").map(|()| None),
            _ => Err(self.mismatch(TYPE)),
        }
    }

    /// Skips any value, checking its syntax.
    fn skip(&mut self) -> Result<(), JsonError> {
        match self.value_start()? {
            b'"' => self.string_token().map(drop),
            b'-' | b'0'..=b'9' => self.number_token(),
            b't' => self.literal("true"),
            b'f' => self.literal("false"),
            b'n' => self.literal("null"),
            b'{' => {
                self.enter("object")?;
                let mut first = true;
                while self.next_name(first)?.is_some() {
                    first = false;
                    self.skip()?;
                }
                Ok(())
            }
            _ => {
                self.enter("array")?;
                self.skip_items()
            }
        }
    }

    fn skip_items(&mut self) -> Result<(), JsonError> {
        let mut first = true;
        loop {
            match self.peek_token() {
                Some(b']') => {
                    self.at += 1;
                    self.depth -= 1;
                    return Ok(());
                }
                Some(b',') if !first => {
                    self.at += 1;
                    if self.peek_token() == Some(b']') {
                        return Err(self.syntax("The JSON array contains a trailing comma at the end which is not supported in this mode. Change the reader options."));
                    }
                }
                Some(byte) if !first => {
                    return Err(self.syntax(&format!(
                        "{} is invalid after a value. Expected either ',', '}}', or ']'.",
                        quote(byte)
                    )));
                }
                Some(_) => {}
                None => return Err(self.unfinished()),
            }
            first = false;
            self.skip()?;
        }
    }

    /// The first byte of the next value, which is a valid start of one.
    fn value_start(&mut self) -> Result<u8, JsonError> {
        match self.peek_token() {
            Some(byte @ (b'"' | b'{' | b'[' | b'-' | b'0'..=b'9' | b't' | b'f' | b'n')) => Ok(byte),
            Some(byte) => {
                Err(self.syntax(&format!("{} is an invalid start of a value.", quote(byte))))
            }
            None if self.depth == 0 => Err(self.syntax("The input does not contain any JSON tokens. Expected the input to start with a valid JSON token, when isFinalBlock is true.")),
            None => Err(self.unfinished()),
        }
    }

    /// Consumes an opening bracket.
    fn enter(&mut self, kind: &str) -> Result<(), JsonError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(self.syntax(&format!(
                "The maximum configured depth of {MAX_DEPTH} has been exceeded. Cannot read next JSON {kind}."
            )));
        }
        self.at += 1;
        Ok(())
    }

    fn literal(&mut self, literal: &str) -> Result<(), JsonError> {
        let rest = &self.json[self.at..];
        if rest.starts_with(literal.as_bytes()) {
            self.at += literal.len();
            return Ok(());
        }
        self.at += rest
            .iter()
            .zip(literal.bytes())
            .take_while(|(found, expected)| **found == *expected)
            .count();
        Err(self.syntax(&format!(
            "The value is an invalid JSON literal. Expected the literal '{literal}'."
        )))
    }

    fn number_token(&mut self) -> Result<(), JsonError> {
        if self.json[self.at] == b'-' {
            self.at += 1;
        }
        if self.json.get(self.at) == Some(&b'0') {
            self.at += 1;
            if let Some(byte @ b'0'..=b'9') = self.json.get(self.at) {
                return Err(self.syntax(&format!("Invalid leading zero before {}.", quote(*byte))));
            }
        } else {
            self.digits()?;
        }
        if self.json.get(self.at) == Some(&b'.') {
            self.at += 1;
            self.digits()?;
        }
        if let Some(b'e' | b'E') = self.json.get(self.at) {
            self.at += 1;
            if let Some(b'+' | b'-') = self.json.get(self.at) {
                self.at += 1;
            }
            self.digits()?;
        }
        match self.json.get(self.at) {
            None | Some(b' ' | b'\t' | b'\r' | b'\n' | b',' | b'}' | b']' | b'/') => Ok(()),
            Some(&byte) => Err(self.syntax(&format!(
                "{} is an invalid end of a number. Expected a delimiter.",
                quote(byte)
            ))),
        }
    }

    fn digits(&mut self) -> Result<(), JsonError> {
        let count = self.json[self.at..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if count == 0 {
            return Err(match self.json.get(self.at) {
                Some(&byte) => self.syntax(&format!(
                    "{} is invalid within a number. Expected a digit ('0'-'9').",
                    quote(byte)
                )),
                None => self.unfinished(),
            });
        }
        self.at += count;
        Ok(())
    }

    /// Consumes a string and checks everything but its Unicode validity, which matters only for
    /// strings that are kept.
    fn string_token(&mut self) -> Result<RawString, JsonError> {
        self.at += 1;
        let start = self.at;
        let mut escaped = false;
        loop {
            self.at += plain_length(&self.json[self.at..]);
            match self.json.get(self.at) {
                Some(b'"') => {
                    let end = self.at;
                    self.at += 1;
                    return Ok(RawString {
                        start,
                        end,
                        escaped,
                    });
                }
                Some(b'\\') => {
                    escaped = true;
                    self.at += 1;
                    self.escape()?;
                }
                Some(&byte) => {
                    return Err(self.syntax(&format!(
                        "{} is invalid within a JSON string. The string should be correctly escaped.",
                        quote(byte)
                    )));
                }
                None => {
                    return Err(
                        self.syntax("Expected end of string, but instead reached end of data.")
                    );
                }
            }
        }
    }

    fn escape(&mut self) -> Result<(), JsonError> {
        match self.json.get(self.at) {
            Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => {
                self.at += 1;
                Ok(())
            }
            Some(b'u') => {
                self.at += 1;
                for _ in 0..4 {
                    match self.json.get(self.at) {
                        Some(byte) if byte.is_ascii_hexdigit() => self.at += 1,
                        Some(&byte) => {
                            return Err(self.syntax(&format!(
                                "{} is not a hex digit following '\\u' within a JSON string. The string should be correctly escaped.",
                                quote(byte)
                            )));
                        }
                        None => return Err(self.unfinished()),
                    }
                }
                Ok(())
            }
            Some(&byte) => Err(self.syntax(&format!(
                "{} is an invalid escapable character within a JSON string. The string should be correctly escaped.",
                quote(byte)
            ))),
            None => Err(self.unfinished()),
        }
    }

    /// The string's text, or `None` when it is not valid Unicode: invalid UTF-8 or a lone surrogate.
    fn decode(&self, raw: &RawString) -> Option<String> {
        let bytes = &self.json[raw.start..raw.end];
        if !raw.escaped {
            return str::from_utf8(bytes).ok().map(str::to_owned);
        }
        let mut text = Vec::with_capacity(bytes.len());
        let mut rest = bytes;
        while let Some(index) = memchr::memchr(b'\\', rest) {
            text.extend_from_slice(&rest[..index]);
            let (escape, after) = (rest[index + 1], &rest[index + 2..]);
            rest = after;
            text.push(match escape {
                b'b' => 0x08,
                b'f' => 0x0C,
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'u' => {
                    let mut unit = hex4(rest);
                    rest = &rest[4..];
                    if (0xD800..0xDC00).contains(&unit) && rest.starts_with(b"\\u") {
                        let low = hex4(&rest[2..]);
                        if (0xDC00..0xE000).contains(&low) {
                            unit = 0x1_0000 + ((unit - 0xD800) << 10) + (low - 0xDC00);
                            rest = &rest[6..];
                        }
                    }
                    let character = char::from_u32(unit)?;
                    text.extend_from_slice(character.encode_utf8(&mut [0; 4]).as_bytes());
                    continue;
                }
                other => other,
            });
        }
        text.extend_from_slice(rest);
        String::from_utf8(text).ok()
    }

    /// A property name. One that is not valid Unicode matches nothing, so it is only displayed.
    fn name(&self, raw: &RawString) -> String {
        self.decode(raw)
            .unwrap_or_else(|| String::from_utf8_lossy(&self.json[raw.start..raw.end]).into_owned())
    }

    fn peek_token(&mut self) -> Option<u8> {
        self.skip_whitespace();
        self.json.get(self.at).copied()
    }

    fn skip_whitespace(&mut self) {
        while let Some(b' ' | b'\t' | b'\r' | b'\n') = self.json.get(self.at) {
            self.at += 1;
        }
    }

    fn path(&self) -> String {
        let mut path = String::from("$");
        for name in &self.path {
            let special = |c: char| {
                matches!(
                    c,
                    '.' | ' '
                        | '\''
                        | '/'
                        | '"'
                        | '['
                        | ']'
                        | '('
                        | ')'
                        | '\t'
                        | '\n'
                        | '\r'
                        | '\u{c}'
                        | '\u{8}'
                        | '\\'
                        | '\u{85}'
                        | '\u{2028}'
                        | '\u{2029}'
                )
            };
            // Writing to a String cannot fail.
            let _ = if name.contains(special) {
                write!(path, "['{name}']")
            } else {
                write!(path, ".{name}")
            };
        }
        path
    }

    /// An error at the current position.
    fn syntax(&self, message: &str) -> JsonError {
        let path = self.path();
        let before = &self.json[..self.at.min(self.json.len())];
        let line = memchr::memchr_iter(b'\n', before).count();
        let column = before.len() - memchr::memrchr(b'\n', before).map_or(0, |index| index + 1);
        JsonError {
            message: format!(
                "{message} Path: {path} | LineNumber: {line} | BytePositionInLine: {column}."
            ),
            path,
        }
    }

    fn unfinished(&self) -> JsonError {
        self.syntax("Expected depth to be zero at the end of the JSON payload. There is an open JSON object or array that should be closed.")
    }

    /// The value at the current position has another type. Its own syntax error comes first.
    fn mismatch(&mut self, type_name: &str) -> JsonError {
        // .NET reports the end of the token it could not convert, for a bracket the bracket's.
        let scalar = !matches!(self.json[self.at], b'{' | b'[');
        if scalar {
            if let Err(error) = self.skip() {
                return error;
            }
        } else {
            self.at += 1;
        }
        self.not_convertible(type_name)
    }

    fn not_convertible(&self, type_name: &str) -> JsonError {
        self.syntax(&format!(
            "The JSON value could not be converted to {type_name}."
        ))
    }
}

/// Numbers in strings: the invariant culture's floating-point syntax without surrounding space.
/// Unlike a bare number, one out of range is an error.
fn number_from_string(text: &str) -> Option<f64> {
    match text {
        "NaN" => return Some(f64::NAN),
        "Infinity" => return Some(f64::INFINITY),
        "-Infinity" => return Some(f64::NEG_INFINITY),
        _ => {}
    }
    // Rust also parses "inf" and "nan" in any letter case.
    let plain =
        |byte: u8| byte.is_ascii_digit() || matches!(byte, b'+' | b'-' | b'.' | b'e' | b'E');
    if !text.bytes().all(plain) {
        return None;
    }
    text.parse().ok().filter(|number: &f64| number.is_finite())
}

/// How many bytes at the start of `bytes` are neither a quote, a backslash, nor a control character.
///
/// HTML is most of every request, and its quotes and line ends are escaped, so plain runs are short: too
/// short for vectors to pay, and long enough that eight bytes at a time beat one.
fn plain_length(bytes: &[u8]) -> usize {
    const ONES: u64 = u64::MAX / 0xFF;
    const HIGH: u64 = ONES << 7;
    /// The high bit of each byte that is below `limit`, which is at most 0x80. What a borrow adds is above
    /// the first of them, and only the first counts.
    fn below(word: u64, limit: u8) -> u64 {
        word.wrapping_sub(ONES * u64::from(limit)) & !word & HIGH
    }
    let (words, rest) = bytes.as_chunks::<8>();
    for (index, word) in words.iter().enumerate() {
        let word = u64::from_le_bytes(*word);
        let is = |byte: u8| below(word ^ (ONES * u64::from(byte)), 1);
        let special = below(word, 0x20) | is(b'"') | is(b'\\');
        if special != 0 {
            return index * 8 + special.trailing_zeros() as usize / 8;
        }
    }
    let special = |byte: &u8| matches!(byte, b'"' | b'\\' | 0..0x20);
    words.len() * 8 + rest.iter().position(special).unwrap_or(rest.len())
}

/// Four hexadecimal digits, which [`Reader::escape`] has checked.
fn hex4(bytes: &[u8]) -> u32 {
    bytes.iter().take(4).fold(0, |value, &byte| {
        value << 4 | char::from(byte).to_digit(16).unwrap_or(0)
    })
}

fn quote(byte: u8) -> String {
    if byte.is_ascii_graphic() || byte == b' ' {
        format!("'{}'", char::from(byte))
    } else {
        format!("'0x{byte:02X}'")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn html(json: &str) -> String {
        parse(json.as_bytes()).unwrap().unwrap().html.unwrap()
    }

    fn error(json: &str) -> JsonError {
        parse(json.as_bytes()).unwrap_err()
    }

    #[test]
    fn plain_bytes_end_at_the_first_that_is_not() {
        let special = |byte: u8| matches!(byte, b'"' | b'\\' | 0..0x20);
        for byte in 0..=u8::MAX {
            for at in 0..20 {
                // Neighbours that a borrow or a carry could take for special ones.
                for (before, after) in [(b' ', b'!'), (0x7F, 0x80), (0xFF, b'"'), (b'#', b'\n')] {
                    let mut text = vec![before; at];
                    text.push(byte);
                    text.extend([after; 11]);
                    let expected = text.iter().position(|&byte| special(byte));
                    assert_eq!(
                        plain_length(&text),
                        expected.unwrap_or(text.len()),
                        "{text:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn reads_every_option() {
        let body = parse(
            br#"{"options":{"orientation":"landscape","paperSize":"a4","paperWidth":5.5,"paperHeight":"7.25",
            "margins":{"top":1,"bottom":2e0,"left":-3,"right":null},"printBackground":false,"scale":1.5,
            "headerTemplate":"h","footerTemplate":"f","displayHeaderFooter":true,"pageRanges":"1-2",
            "preferCSSPageSize":true,"generateTaggedPdf":null,"waitForSignal":"ready","waitTimeoutSeconds":5},
            "html":"<p>x</p>","extra":[1,{"a":[]}]}"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(body.html.as_deref(), Some("<p>x</p>"));
        assert_eq!(
            body.options.unwrap(),
            OptionsBody {
                orientation: Some("landscape".into()),
                paper_size: Some("a4".into()),
                paper_width: Some(5.5),
                paper_height: Some(7.25),
                margins: Some(MarginsBody {
                    top: Some(1.0),
                    bottom: Some(2.0),
                    left: Some(-3.0),
                    right: None,
                }),
                print_background: Some(false),
                scale: Some(1.5),
                header_template: Some("h".into()),
                footer_template: Some("f".into()),
                display_header_footer: Some(true),
                page_ranges: Some("1-2".into()),
                prefer_css_page_size: Some(true),
                generate_tagged_pdf: None,
                wait_for_signal: Some("ready".into()),
                wait_timeout_seconds: Some(5.0),
            }
        );
    }

    #[test]
    fn decodes_strings_whatever_their_length_and_escapes() {
        assert_eq!(
            html(r#"{"HTML":"\"\\\/\b\f\n\r\t\u00e9\ud83d\ude00 é😀"}"#),
            "\"\\/\u{8}\u{c}\n\r\té😀 é😀"
        );
        for length in 0..100 {
            let text = "x".repeat(length);
            assert_eq!(
                html(&format!(r#"{{"html":"{text}\n{text}"}}"#)),
                format!("{text}\n{text}")
            );
            assert_eq!(html(&format!(r#"{{"html":"{text}"}}"#)), text);
        }
        assert_eq!(html("\u{feff}{\"h\\u0074ml\":\"a\"}"), "a");
    }

    #[expect(clippy::too_many_lines, reason = "a table")]
    /// Captured from the .NET server, which answers 400 with these keys and messages.
    #[test]
    fn errors_name_the_same_path_and_position_as_dotnet() {
        const NOT_A_NUMBER: &str =
            "The JSON value could not be converted to System.Nullable`1[System.Double].";
        for (json, path, message) in [
            (
                " ",
                "$",
                "The input does not contain any JSON tokens. Expected the input to start with a valid JSON token, when isFinalBlock is true. Path: $ | LineNumber: 0 | BytePositionInLine: 1.",
            ),
            (
                "[]",
                "$",
                "The JSON value could not be converted to Atli.Reports.Server.Models.ConvertRequest. Path: $ | LineNumber: 0 | BytePositionInLine: 1.",
            ),
            (
                "5",
                "$",
                "The JSON value could not be converted to Atli.Reports.Server.Models.ConvertRequest. Path: $ | LineNumber: 0 | BytePositionInLine: 1.",
            ),
            (
                r#"{"html":"a""#,
                "$",
                "Expected depth to be zero at the end of the JSON payload. There is an open JSON object or array that should be closed. Path: $ | LineNumber: 0 | BytePositionInLine: 11.",
            ),
            (
                r#"{"html":"a"} x"#,
                "$",
                "'x' is invalid after a single JSON value. Expected end of data. Path: $ | LineNumber: 0 | BytePositionInLine: 13.",
            ),
            (
                "{}",
                "$",
                "JSON deserialization for type 'Atli.Reports.Server.Models.ConvertRequest' was missing required properties including: 'html'.",
            ),
            (
                r#"{"html":5}"#,
                "$.html",
                "The JSON value could not be converted to System.String. Path: $.html | LineNumber: 0 | BytePositionInLine: 9.",
            ),
            (
                r#"{"html":{}}"#,
                "$.html",
                "The JSON value could not be converted to System.String. Path: $.html | LineNumber: 0 | BytePositionInLine: 9.",
            ),
            (
                r#"{"html":"a","HTML":"b"}"#,
                "$.HTML",
                "Duplicate property 'html' encountered during deserialization of type 'Atli.Reports.Server.Models.ConvertRequest'.",
            ),
            (
                r#"{"html":"","options":"x"}"#,
                "$.options",
                "The JSON value could not be converted to Atli.Reports.Server.Models.PdfOptionsRequest. Path: $.options | LineNumber: 0 | BytePositionInLine: 24.",
            ),
            (
                r#"{"html":"" ,}"#,
                "$",
                "The JSON object contains a trailing comma at the end which is not supported in this mode. Change the reader options. Path: $ | LineNumber: 0 | BytePositionInLine: 12.",
            ),
            (
                r#"{"html":"\ud800"}"#,
                "$.html",
                "The JSON value could not be converted to System.String. Path: $.html | LineNumber: 0 | BytePositionInLine: 16.",
            ),
            (
                "{\"html\":\"a\nb\"}",
                "$.html",
                "'0x0A' is invalid within a JSON string. The string should be correctly escaped. Path: $.html | LineNumber: 0 | BytePositionInLine: 10.",
            ),
            (
                r#"{"html":"","a":01}"#,
                "$.a",
                "Invalid leading zero before '1'. Path: $.a | LineNumber: 0 | BytePositionInLine: 16.",
            ),
            (
                r#"{"html":"","a":NaN}"#,
                "$.a",
                "'N' is an invalid start of a value. Path: $.a | LineNumber: 0 | BytePositionInLine: 15.",
            ),
            (
                r#"{"html":"","options":{"scale":1,"\u0053cale":2}}"#,
                "$.options.Scale",
                "Duplicate property 'scale' encountered during deserialization of type 'Atli.Reports.Server.Models.PdfOptionsRequest'.",
            ),
            (
                r#"{"html":"","options":{"margins":{"top":"x"}}}"#,
                "$.options.margins.top",
                &format!(
                    "{NOT_A_NUMBER} Path: $.options.margins.top | LineNumber: 0 | BytePositionInLine: 42."
                ),
            ),
            (
                r#"{"html":"","options":{"printBackground":1}}"#,
                "$.options.printBackground",
                "The JSON value could not be converted to System.Nullable`1[System.Boolean]. Path: $.options.printBackground | LineNumber: 0 | BytePositionInLine: 41.",
            ),
        ] {
            let error = error(json);
            assert_eq!(
                (error.path.as_str(), error.message.as_str()),
                (path, message),
                "{json}"
            );
        }
    }

    #[test]
    fn numbers_follow_dotnet() {
        let scale = |value: &str| {
            parse(format!(r#"{{"html":"","options":{{"scale":{value}}}}}"#).as_bytes())
                .map(|body| body.unwrap().options.unwrap().scale)
        };
        for (value, expected) in [
            ("1", 1.0),
            ("1e400", f64::INFINITY),
            ("-1e400", f64::NEG_INFINITY),
            ("1e-400", 0.0),
            (r#""1.5e0""#, 1.5),
            (r#""+1""#, 1.0),
            (r#"".5""#, 0.5),
            (r#""1.""#, 1.0),
            (r#""01""#, 1.0),
            (r#""\u0031""#, 1.0),
            (r#""Infinity""#, f64::INFINITY),
            (r#""-Infinity""#, f64::NEG_INFINITY),
        ] {
            assert_eq!(scale(value), Ok(Some(expected)), "{value}");
        }
        assert!(scale(r#""\u004eaN""#).unwrap().unwrap().is_nan());
        assert_eq!(scale("null"), Ok(None));
        for value in [
            r#"" 1""#,
            r#""1 ""#,
            r#""0x1""#,
            r#""""#,
            r#""nan""#,
            r#""infinity""#,
            r#""inf""#,
            r#""1e400""#,
            r#""1,5""#,
            r#""1e""#,
            "true",
            "[1]",
            "{}",
            "- 1",
            "1.",
            ".5",
            "+1",
            "1x",
        ] {
            assert!(scale(value).is_err(), "{value}");
        }
    }

    #[test]
    fn unknown_properties_are_skipped_without_judging_their_text() {
        let nested = |depth: usize| {
            format!(
                r#"{{"html":"","a":{}{}}}"#,
                "[".repeat(depth),
                "]".repeat(depth)
            )
        };
        for json in [
            br#"{"html":"","unknown":1,"unknown":2,"x":{"a":1,"a":2}}"#.as_slice(),
            b"{\"html\":\"\",\"\xff\":1}",
            b"{\"html\":\"\",\"a\":\"\xff\\ud800\"}",
            nested(63).as_bytes(),
        ] {
            assert!(parse(json).is_ok(), "{}", String::from_utf8_lossy(json));
        }
        assert_eq!(error(&nested(64)).path, "$.a");
        assert!(parse(b"{\"html\":\"\xff\"}").is_err());
        assert_eq!(parse(b" null "), Ok(None));
    }

    /// Every prefix of a document is an error, never a panic or a success.
    #[test]
    fn truncated_documents_are_errors() {
        let json = br#"{"html":"\u00e9\n","options":{"scale":-1.5e+3,"margins":{"top":null},"x":[true,"\\"]}}"#;
        assert!(parse(json).is_ok());
        for length in 0..json.len() {
            assert!(parse(&json[..length]).is_err(), "{length}");
        }
    }
}
