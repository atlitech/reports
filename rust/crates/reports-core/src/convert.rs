use std::fmt;
use std::sync::Arc;

use bytes::Bytes;
use futures_util::future::BoxFuture;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::TimeSpan;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PageOrientation {
    #[default]
    Portrait,
    Landscape,
}

impl PageOrientation {
    /// Every orientation with its name on the wire.
    pub const NAMED: [(&'static str, Self); 2] =
        [("portrait", Self::Portrait), ("landscape", Self::Landscape)];
}

/// A paper size in inches.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaperSize {
    pub width: f64,
    pub height: f64,
}

impl PaperSize {
    pub const LETTER: Self = Self {
        width: 8.5,
        height: 11.0,
    };
    pub const LEGAL: Self = Self {
        width: 8.5,
        height: 14.0,
    };
    pub const A4: Self = Self {
        width: 8.27,
        height: 11.69,
    };
    pub const A3: Self = Self {
        width: 11.69,
        height: 16.54,
    };
    /// The sizes that have a name on the wire.
    pub const NAMED: [(&'static str, Self); 4] = [
        ("letter", Self::LETTER),
        ("legal", Self::LEGAL),
        ("a4", Self::A4),
        ("a3", Self::A3),
    ];
}

/// Page margins in inches.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Margins {
    pub top: f64,
    pub bottom: f64,
    pub left: f64,
    pub right: f64,
}

impl Default for Margins {
    fn default() -> Self {
        Self {
            top: 0.4,
            bottom: 0.4,
            left: 0.4,
            right: 0.4,
        }
    }
}

/// How to print a document. The defaults are those of the .NET `PdfOptions`.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is an option of its own in the wire format"
)]
#[derive(Debug, Clone, PartialEq)]
pub struct PdfOptions {
    pub orientation: PageOrientation,
    pub margins: Margins,
    pub paper_size: PaperSize,
    pub print_background: bool,
    pub scale: f64,
    pub header_template: Option<String>,
    pub footer_template: Option<String>,
    pub display_header_footer: bool,
    pub page_ranges: Option<String>,
    pub prefer_css_page_size: bool,
    pub generate_tagged_pdf: bool,
    pub wait_for_signal: Option<String>,
    pub wait_timeout: TimeSpan,
}

impl Default for PdfOptions {
    fn default() -> Self {
        Self {
            orientation: PageOrientation::Portrait,
            margins: Margins::default(),
            paper_size: PaperSize::LETTER,
            print_background: true,
            scale: 1.0,
            header_template: None,
            footer_template: None,
            display_header_footer: false,
            page_ranges: None,
            prefer_css_page_size: false,
            generate_tagged_pdf: true,
            wait_for_signal: None,
            wait_timeout: TimeSpan::from_secs(30),
        }
    }
}

/// Why a conversion failed. The variant names are part of the wire format (`kind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConversionErrorKind {
    RenderFailed,
    InvalidRequest,
    BrowserUnavailable,
    Busy,
    Timeout,
    SignalTimeout,
    Canceled,
    Unauthorized,
    Forbidden,
    PolicyDenied,
}

impl ConversionErrorKind {
    pub const ALL: [Self; 10] = [
        Self::RenderFailed,
        Self::InvalidRequest,
        Self::BrowserUnavailable,
        Self::Busy,
        Self::Timeout,
        Self::SignalTimeout,
        Self::Canceled,
        Self::Unauthorized,
        Self::Forbidden,
        Self::PolicyDenied,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RenderFailed => "RenderFailed",
            Self::InvalidRequest => "InvalidRequest",
            Self::BrowserUnavailable => "BrowserUnavailable",
            Self::Busy => "Busy",
            Self::Timeout => "Timeout",
            Self::SignalTimeout => "SignalTimeout",
            Self::Canceled => "Canceled",
            Self::Unauthorized => "Unauthorized",
            Self::Forbidden => "Forbidden",
            Self::PolicyDenied => "PolicyDenied",
        }
    }

    /// The kind with exactly this name.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == name)
    }
}

impl fmt::Display for ConversionErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A failed conversion. `message` reaches the client, so it must never quote the document.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{kind}: {message}")]
pub struct ConversionError {
    pub kind: ConversionErrorKind,
    pub message: String,
    /// Overrides the kind's own `Retry-After`, in seconds.
    pub retry_after: Option<u32>,
}

impl ConversionError {
    pub fn new(kind: ConversionErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            retry_after: None,
        }
    }
}

/// One document to convert.
#[derive(Debug, Clone)]
pub struct ConvertRequest {
    pub html: String,
    pub options: PdfOptions,
    /// Whose document it is, for taking turns when conversions wait. It is no document data, so it
    /// must not end up in logs, spans, or metrics as if it were.
    pub caller: Arc<str>,
}

/// Where a converter writes the PDF. The channel is bounded, so a slow client slows the browser's
/// stream down instead of filling memory. A closed receiver means the client is gone.
pub type PdfSink = mpsc::Sender<Bytes>;

/// Converts HTML to PDF: the engine in integrated mode, the gateway in gateway mode.
pub trait Converter: Send + Sync + 'static {
    /// Writes the PDF to `sink` and returns its size in bytes.
    ///
    /// Nothing is sent before the document printed successfully, so an error that arrives before
    /// the first chunk can still become an error response. The future owns everything it needs:
    /// the server runs it as a task. Cancelling `cancel` ends it with
    /// [`ConversionErrorKind::Canceled`]; dropping the future must not leak a page or a slot.
    fn convert(
        &self,
        request: ConvertRequest,
        sink: PdfSink,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<u64, ConversionError>>;
}
