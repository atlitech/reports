//! Maps the request's options onto the engine's, or says why they are invalid.

use reports_core::{Margins, PageOrientation, PaperSize, PdfOptions, TimeSpan};

use crate::request::OptionsBody;

/// The longest signal wait the .NET engine can time, about 49.7 days. Part of the contract.
const MAX_WAIT_TIMEOUT_SECONDS: f64 = 4_294_967.0;

pub(crate) const ORIENTATIONS: [(&str, PageOrientation); 2] = [
    ("portrait", PageOrientation::Portrait),
    ("landscape", PageOrientation::Landscape),
];
pub(crate) const PAPER_SIZES: [(&str, PaperSize); 4] = [
    ("letter", PaperSize::LETTER),
    ("legal", PaperSize::LEGAL),
    ("a4", PaperSize::A4),
    ("a3", PaperSize::A3),
];

pub(crate) fn map(request: Option<OptionsBody>) -> Result<PdfOptions, String> {
    let mut options = PdfOptions::default();
    let Some(request) = request else {
        return Ok(options);
    };
    if let Some(name) = &request.orientation {
        options.orientation = named(&ORIENTATIONS, name)
            .ok_or_else(|| format!("Unknown orientation '{name}'. Use portrait or landscape."))?;
    }
    if let Some(name) = &request.paper_size {
        options.paper_size = named(&PAPER_SIZES, name).ok_or_else(|| {
            format!("Unknown paper size '{name}'. Use letter, legal, a4, or a3, or set paperWidth and paperHeight.")
        })?;
    }
    match (request.paper_width, request.paper_height) {
        (None, None) => {}
        (Some(width), Some(height)) if width > 0.0 && height > 0.0 => {
            options.paper_size = PaperSize { width, height };
        }
        _ => {
            return Err(
                "paperWidth and paperHeight must be set together, in inches, and be greater than zero."
                    .into(),
            );
        }
    }
    if let Some(margins) = request.margins {
        let defaults = Margins::default();
        options.margins = Margins {
            top: margins.top.unwrap_or(defaults.top),
            bottom: margins.bottom.unwrap_or(defaults.bottom),
            left: margins.left.unwrap_or(defaults.left),
            right: margins.right.unwrap_or(defaults.right),
        };
    }
    if let Some(seconds) = request.wait_timeout_seconds {
        // Negative values within range pass: -0.001 waits for ever, and the engine rejects any
        // other when the request waits for a signal.
        options.wait_timeout = Some(seconds)
            .filter(|seconds| seconds.abs() <= MAX_WAIT_TIMEOUT_SECONDS)
            .and_then(TimeSpan::from_secs_f64)
            .ok_or("waitTimeoutSeconds must be between 0 and 4294967 seconds (about 49 days), or -0.001 to wait until the request is canceled.")?;
    }
    options.print_background = request.print_background.unwrap_or(options.print_background);
    options.scale = request.scale.unwrap_or(options.scale);
    options.header_template = request.header_template;
    options.footer_template = request.footer_template;
    options.display_header_footer = request
        .display_header_footer
        .unwrap_or(options.display_header_footer);
    options.page_ranges = request.page_ranges;
    options.prefer_css_page_size = request
        .prefer_css_page_size
        .unwrap_or(options.prefer_css_page_size);
    options.generate_tagged_pdf = request.generate_tagged_pdf.unwrap_or(true);
    options.wait_for_signal = request.wait_for_signal;
    Ok(options)
}

fn named<T: Copy>(values: &[(&str, T)], name: &str) -> Option<T> {
    values
        .iter()
        .find(|(known, _)| known.eq_ignore_ascii_case(name))
        .map(|&(_, value)| value)
}
