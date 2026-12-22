//! A PDF of an exact size, and its chunks already in base64.

use base64::Engine as _;
use std::fmt::Write as _;

/// The smallest PDF [`build`] can produce.
pub const MIN_SIZE: usize = 1024;

/// Builds a one-page PDF of exactly `size` bytes: a blank page and an unused stream of noise, so it is
/// as incompressible as a real one.
pub fn build(size: usize) -> Vec<u8> {
    let size = size.max(MIN_SIZE);
    // The length of the padding changes the width of the numbers that describe it, so settle on it.
    let mut padding = size - 700;
    loop {
        let pdf = assemble(padding);
        if pdf.len() == size {
            return pdf;
        }
        padding = padding + size - pdf.len();
    }
}

fn assemble(padding: usize) -> Vec<u8> {
    let mut pdf = Vec::with_capacity(padding + 1024);
    pdf.extend(b"%PDF-1.4\n%\xd3\xeb\xe9\xe1\n");
    let mut offsets = [0; 4];
    let objects = [
        "<</Type /Catalog\n/Pages 2 0 R>>".to_owned(),
        "<</Type /Pages\n/Count 1\n/Kids [3 0 R]>>".to_owned(),
        "<</Type /Page\n/Parent 2 0 R\n/MediaBox [0 0 594.95996 841.91998]>>".to_owned(),
        format!("<</Length {padding}>> stream\n"),
    ];
    for (index, object) in objects.iter().enumerate() {
        offsets[index] = pdf.len();
        pdf.extend(format!("{} 0 obj\n{object}", index + 1).bytes());
        if index == 3 {
            noise(&mut pdf, padding);
            pdf.extend(b"\nendstream");
        }
        pdf.extend(b"\nendobj\n");
    }
    let xref = pdf.len();
    let mut trailer = String::from("xref\n0 5\n0000000000 65535 f \n");
    for offset in offsets {
        let _ = writeln!(trailer, "{offset:010} 00000 n ");
    }
    let _ = write!(
        trailer,
        "trailer\n<</Size 5\n/Root 1 0 R>>\nstartxref\n{xref:010}\n%%EOF\n"
    );
    pdf.extend(trailer.bytes());
    pdf
}

/// Appends `len` bytes of xorshift output.
fn noise(target: &mut Vec<u8>, len: usize) {
    let end = target.len() + len;
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    while target.len() < end {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        target.extend(state.to_le_bytes());
    }
    target.truncate(end);
}

/// The base64 of each `chunk`-byte piece of `pdf`, as `IO.read` returns them.
pub fn encode(pdf: &[u8], chunk: usize) -> Vec<Vec<u8>> {
    pdf.chunks(chunk.max(1))
        .map(|piece| {
            base64::engine::general_purpose::STANDARD
                .encode(piece)
                .into_bytes()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn has_the_exact_size_and_a_correct_xref() {
        for size in [
            MIN_SIZE,
            1700,
            16 * 1024,
            100_700,
            1024 * 1024,
            8 * 1024 * 1024,
        ] {
            let pdf = build(size);
            assert_eq!(pdf.len(), size);
            assert!(pdf.starts_with(b"%PDF-"));
            assert!(pdf.ends_with(b"%%EOF\n"));
            // The load driver takes the largest /Count for the number of pages.
            let counts = pdf.windows(6).filter(|window| window == b"/Count");
            assert_eq!(counts.count(), 1);
            let trailer = String::from_utf8_lossy(&pdf[size - 200..]).into_owned();
            let xref: usize = trailer
                .split("startxref\n")
                .nth(1)
                .and_then(|rest| rest.lines().next())
                .and_then(|line| line.parse().ok())
                .unwrap();
            assert!(pdf[xref..].starts_with(b"xref\n"));
        }
    }

    #[test]
    fn chunks_decode_to_the_pdf() {
        let pdf = build(10_000);
        let chunks = encode(&pdf, 4096);
        assert_eq!(chunks.len(), 3);
        let decoded: Vec<u8> = chunks
            .iter()
            .flat_map(|chunk| {
                base64::engine::general_purpose::STANDARD
                    .decode(chunk)
                    .unwrap()
            })
            .collect();
        assert_eq!(decoded, pdf);
    }
}
