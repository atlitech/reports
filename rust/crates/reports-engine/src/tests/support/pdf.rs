//! Reads the few facts the tests need from a PDF.

use regex_lite::Regex;

pub(crate) fn is_pdf(pdf: &[u8]) -> bool {
    pdf.starts_with(b"%PDF-") && pdf.trim_ascii_end().ends_with(b"%%EOF")
}

/// One character per byte.
fn text(pdf: &[u8]) -> String {
    pdf.iter().copied().map(char::from).collect()
}

pub(crate) fn count_pages(pdf: &[u8]) -> usize {
    Regex::new(r"/Type\s*/Page[^A-Za-z]")
        .unwrap()
        .find_iter(&text(pdf))
        .count()
}

/// The document title, which Chromium writes as a literal or as UTF-16BE in hexadecimal.
pub(crate) fn title(pdf: &[u8]) -> Option<String> {
    let text = text(pdf);
    let entry = Regex::new(r"/Title\s*(?:\(([^)]*)\)|<([0-9A-Fa-f]*)>)")
        .unwrap()
        .captures(&text)?;
    if let Some(literal) = entry.get(1) {
        return Some(literal.as_str().to_owned());
    }
    let units: Vec<u16> = entry[2]
        .as_bytes()
        .chunks(4)
        .map(|unit| u16::from_str_radix(std::str::from_utf8(unit).unwrap(), 16).unwrap())
        .collect();
    Some(String::from_utf16_lossy(
        units.strip_prefix(&[0xFEFF]).unwrap_or(&units),
    ))
}
