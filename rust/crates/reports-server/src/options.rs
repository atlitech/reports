//! Maps the request's options onto the engine's, or says why they are invalid.

use std::ops::RangeInclusive;

use reports_core::{Margins, PageOrientation, PaperSize, PdfOptions, TimeSpan};

use crate::request::OptionsBody;

/// The longest signal wait the .NET engine can time, about 49.7 days. Part of the contract.
const MAX_WAIT_TIMEOUT_SECONDS: f64 = 4_294_967.0;

/// Each side of the paper, in inches. Chromium prints nothing past 65,535 points, and a side that it
/// rounds to no points at all brings the whole browser down, with everybody's conversions.
const PAPER: RangeInclusive<f64> = 0.01..=910.0;

/// The scales Chromium prints with.
const SCALES: RangeInclusive<f64> = 0.1..=2.0;

/// The length of the longest signal name, in characters.
const MAX_SIGNAL_LENGTH: usize = 256;

pub(crate) fn map(request: Option<OptionsBody>) -> Result<PdfOptions, String> {
    let mut options = PdfOptions::default();
    let Some(request) = request else {
        return Ok(options);
    };
    if let Some(name) = &request.orientation {
        options.orientation = named(&PageOrientation::NAMED, name)
            .ok_or_else(|| format!("Unknown orientation '{name}'. Use portrait or landscape."))?;
    }
    if let Some(name) = &request.paper_size {
        options.paper_size = named(&PaperSize::NAMED, name).ok_or_else(|| {
            format!("Unknown paper size '{name}'. Use letter, legal, a4, or a3, or set paperWidth and paperHeight.")
        })?;
    }
    match (request.paper_width, request.paper_height) {
        (None, None) => {}
        (Some(width), Some(height)) if width > 0.0 && height > 0.0 => {
            if !(PAPER.contains(&width) && PAPER.contains(&height)) {
                return Err(format!(
                    "paperWidth and paperHeight must be between {} and {} inches.",
                    PAPER.start(),
                    PAPER.end()
                ));
            }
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
    check_margins(&options)?;
    if let Some(seconds) = request.wait_timeout_seconds {
        // Negative values within range pass: -0.001 waits for ever, and the engine rejects any
        // other when the request waits for a signal.
        options.wait_timeout = Some(seconds)
            .filter(|seconds| seconds.abs() <= MAX_WAIT_TIMEOUT_SECONDS)
            .and_then(TimeSpan::from_secs_f64)
            .ok_or("waitTimeoutSeconds must be between 0 and 4294967 seconds (about 49 days), or -0.001 to wait until the request is canceled.")?;
    }
    options.print_background = request.print_background.unwrap_or(options.print_background);
    if let Some(scale) = request.scale {
        if !SCALES.contains(&scale) {
            return Err("scale must be between 0.1 and 2.".into());
        }
        options.scale = scale;
    }
    options.header_template = request.header_template;
    options.footer_template = request.footer_template;
    options.display_header_footer = request
        .display_header_footer
        .unwrap_or(options.display_header_footer);
    if let Some(ranges) = &request.page_ranges
        && !valid_page_ranges(ranges)
    {
        return Err("pageRanges must be page numbers and ranges, counted from 1 and separated by commas, such as '1-5, 8, 11-'.".into());
    }
    options.page_ranges = request.page_ranges;
    options.prefer_css_page_size = request
        .prefer_css_page_size
        .unwrap_or(options.prefer_css_page_size);
    options.generate_tagged_pdf = request.generate_tagged_pdf.unwrap_or(true);
    if let Some(name) = &request.wait_for_signal
        && name.chars().count() > MAX_SIGNAL_LENGTH
    {
        return Err(format!(
            "waitForSignal must be at most {MAX_SIGNAL_LENGTH} characters long."
        ));
    }
    options.wait_for_signal = request.wait_for_signal;
    Ok(options)
}

/// Margins apply to the page as it is printed, so a landscape page is as wide as its paper is high.
fn check_margins(options: &PdfOptions) -> Result<(), String> {
    let Margins {
        top,
        bottom,
        left,
        right,
    } = options.margins;
    if [top, bottom, left, right]
        .iter()
        .any(|margin| !margin.is_finite() || *margin < 0.0)
    {
        return Err("Margins must be finite, in inches, and not negative.".into());
    }
    let PaperSize { width, height } = options.paper_size;
    let (width, height) = match options.orientation {
        PageOrientation::Portrait => (width, height),
        PageOrientation::Landscape => (height, width),
    };
    if left + right >= width || top + bottom >= height {
        return Err(format!(
            "The margins leave no room for content. On this page, left and right together must be less than {width} inches, and top and bottom together less than {height}."
        ));
    }
    Ok(())
}

/// Whether Chromium can read `ranges`: pages (`3`) and ranges (`2-4`, `-4`, `2-`, or `-` for all),
/// separated by commas. The rules are those of its `TextPageRangesToPageRanges`, down to the empty
/// items and the spaces it passes over. Whether the document has the pages only printing can tell.
fn valid_page_ranges(ranges: &str) -> bool {
    let page = |text: &str| text.parse::<u32>().ok();
    let bounds = |range: &str| {
        if range == "-" {
            return Some((1, u32::MAX));
        }
        if let Some(last) = range.strip_prefix('-') {
            return Some((1, page(last)?));
        }
        if let Some(first) = range.strip_suffix('-') {
            return Some((page(first)?, u32::MAX));
        }
        let mut pages = split(range, '-').map(page);
        let first = pages.next()??;
        let last = pages.next().unwrap_or(Some(first))?;
        pages.next().is_none().then_some((first, last))
    };
    split(ranges, ',')
        .all(|range| bounds(range).is_some_and(|(first, last)| 1 <= first && first <= last))
}

/// The parts of `text` that hold more than ASCII white space, without that around them.
fn split(text: &str, separator: char) -> impl Iterator<Item = &str> {
    const SPACE: [char; 6] = [' ', '\t', '\n', '\u{b}', '\u{c}', '\r'];
    text.split(separator)
        .map(|part| part.trim_matches(SPACE))
        .filter(|part| !part.is_empty())
}

fn named<T: Copy>(values: &[(&str, T)], name: &str) -> Option<T> {
    values
        .iter()
        .find(|(known, _)| known.eq_ignore_ascii_case(name))
        .map(|&(_, value)| value)
}

#[cfg(test)]
mod tests {
    use http_body_util::BodyExt as _;
    use reports_core::ConvertRequest;
    use reports_hosting::wire;

    use super::*;
    use crate::request;

    fn read(json: &str) -> Result<PdfOptions, String> {
        let json = format!(r#"{{"html":"x","options":{{{json}}}}}"#);
        map(request::parse(json.as_bytes()).unwrap().unwrap().options)
    }

    /// The gateway writes for this reader, so nothing may be lost or renamed between the two.
    #[tokio::test]
    async fn what_the_gateway_writes_reads_back_the_same() {
        let everything = PdfOptions {
            orientation: PageOrientation::Landscape,
            margins: Margins {
                top: 1.0,
                bottom: 0.5,
                left: 0.25,
                right: 0.0,
            },
            paper_size: PaperSize::A3,
            print_background: false,
            scale: 1.5,
            header_template: Some("<b>\"é\u{1f600}\"</b>".into()),
            footer_template: Some("f".into()),
            display_header_footer: true,
            page_ranges: Some("1-2, 4".into()),
            prefer_css_page_size: true,
            generate_tagged_pdf: false,
            wait_for_signal: Some("ready".into()),
            wait_timeout: TimeSpan::from_millis(2500),
        };
        let mut cases = vec![PdfOptions::default(), everything];
        let sizes = PaperSize::NAMED.map(|(_, size)| size);
        let custom = PaperSize {
            width: 5.5,
            height: 0.1 + 7.2,
        };
        cases.extend(
            sizes
                .into_iter()
                .chain([custom])
                .map(|paper_size| PdfOptions {
                    paper_size,
                    wait_timeout: TimeSpan::INFINITE,
                    ..PdfOptions::default()
                }),
        );
        for options in cases {
            let body = wire::ConvertBody::new(ConvertRequest {
                html: "<p>x</p>".into(),
                options: options.clone(),
                caller: "caller".into(),
            });
            let json = body.stream().collect().await.unwrap().to_bytes();
            let read = request::parse(&json).unwrap().unwrap();
            assert_eq!(read.html.as_deref(), Some("<p>x</p>"));
            assert_eq!(map(read.options), Ok(options));
        }
    }

    /// Checked against `TextPageRangesToPageRanges` in Chromium's
    /// `components/printing/browser/print_to_pdf/pdf_print_utils.cc`.
    #[test]
    fn page_ranges_are_judged_as_chromium_judges_them() {
        for valid in [
            "",
            " ",
            ",",
            "1",
            "+1",
            "007",
            "1-5, 8, 11-13",
            "3,1",
            "1,,2,",
            "-",
            "-4",
            "2-",
            " 2 - 4 ",
            "\t1\n",
            "2--4",
            "2- -4",
            "4294967295",
            "1-4294967295",
        ] {
            assert!(valid_page_ranges(valid), "{valid:?}");
        }
        for invalid in [
            "0",
            "0-1",
            "-0",
            "3-2",
            "a",
            "1;2",
            "1.5",
            "1-2-3",
            "--",
            "--4",
            "4--",
            "- 4",
            "4 -",
            "1 2",
            "4294967296",
            "\u{a0}1",
            "1\u{2013}2",
        ] {
            assert!(!valid_page_ranges(invalid), "{invalid:?}");
        }
    }

    #[test]
    fn margins_must_leave_room_on_the_page_as_it_is_printed() {
        // Letter is 8.5 by 11.
        for (options, valid) in [
            (r#""margins":{"left":4,"right":4.4}"#, true),
            (r#""margins":{"left":4,"right":4.5}"#, false),
            (r#""margins":{"top":5,"bottom":5.9}"#, true),
            (r#""margins":{"top":5,"bottom":6}"#, false),
            (r#""margins":{"left":9},"orientation":"landscape""#, true),
            (r#""margins":{"top":9},"orientation":"landscape""#, false),
            (r#""margins":{"left":9},"paperSize":"a3""#, true),
            // The default margins are 0.4 each.
            (r#""paperWidth":0.8,"paperHeight":5"#, false),
            (
                r#""paperWidth":0.8,"paperHeight":5,"margins":{"left":0}"#,
                true,
            ),
            (r#""margins":{"top":0,"bottom":0,"left":0,"right":0}"#, true),
            (r#""paperWidth":910,"paperHeight":910"#, true),
        ] {
            assert_eq!(read(options).is_ok(), valid, "{options}");
        }
    }
}
