use std::borrow::Cow;

use reports_core::{ConversionError, ConversionErrorKind, TimeSpan};

use crate::format::{double, seconds};

/// What an operator can do when Chromium cannot create its sandbox. The engine's own text, not the
/// browser's, so the health check shows it whole.
pub(crate) const SANDBOX_REMEDY: &str = "Chromium could not create its sandbox, which needs \
    unprivileged user namespaces. Run the container with the seccomp profile \
    deploy/seccomp/chromium.json, and on Ubuntu 23.10+ make sure AppArmor allows user namespaces; \
    or, for trusted HTML only, set ReportsEngine:Browser:NoSandbox=true. \
    See docs/security.md#chromiums-sandbox.";

/// Why something inside the engine failed. Messages reach clients, so they match .NET's and never
/// quote the document. Cloning is how one lost connection fails every command waiting on it.
#[derive(Debug, Clone, thiserror::Error)]
pub(crate) enum EngineError {
    /// The browser could not be found or started, or the engine is shutting down.
    #[error("{0}")]
    BrowserUnavailable(Cow<'static, str>),
    /// The browser exited at start-up because it could not create its sandbox.
    #[error("{SANDBOX_REMEDY} {detail}")]
    SandboxUnavailable { detail: String },
    #[error("{0}")]
    ConnectionClosed(&'static str),
    #[error("The page crashed or was closed while it was rendering.")]
    TargetCrashed,
    /// The browser answered with an error, or without something the protocol promises.
    #[error("{message}")]
    Protocol {
        /// The JSON-RPC error code, or 0 if there is none.
        code: i64,
        message: String,
    },
    /// The browser cannot print with these options, whatever the document.
    #[error("{0}")]
    InvalidOptions(String),
    #[error("The browser did not answer {method} within {}s.", seconds(*.timeout))]
    CommandTimeout {
        method: &'static str,
        timeout: TimeSpan,
    },
    /// The browser's temporary directory, with this many MiB free, has no room for the PDF.
    #[error("The PDF is too large: the browser's temporary directory has room for {0} MiB.")]
    PdfTooLarge(u64),
    /// The page still loads after the time that one command may take.
    #[error("The document did not finish loading within {}s.", seconds(*.0))]
    LoadTimeout(TimeSpan),
    #[error(
        "The document requested an external resource or navigation denied by the rendering network policy."
    )]
    PolicyDenied,
    #[error("The document has more than {0} requests under way at once.")]
    TooManyRequests(usize),
    #[error("{0}")]
    Busy(String),
    /// The operation's owner gave up on it.
    #[error("The operation was canceled.")]
    Canceled,
    /// Nobody reads the PDF any more.
    #[error("The destination of the PDF was closed.")]
    SinkClosed,
    /// A defect, or an operating system failure the engine does not anticipate.
    #[error("{0}")]
    Unexpected(String),
}

impl EngineError {
    pub(crate) const SHUTTING_DOWN: Self =
        Self::BrowserUnavailable(Cow::Borrowed("The reports engine is shutting down."));

    pub(crate) fn unavailable(message: impl Into<Cow<'static, str>>) -> Self {
        Self::BrowserUnavailable(message.into())
    }

    pub(crate) const fn is_browser_unavailable(&self) -> bool {
        matches!(
            self,
            Self::BrowserUnavailable(_)
                | Self::SandboxUnavailable { .. }
                | Self::ConnectionClosed(_)
        )
    }

    /// Whether this is a failure the engine anticipates rather than a defect.
    pub(crate) const fn is_expected(&self) -> bool {
        !matches!(self, Self::Unexpected(_))
    }

    /// The type name .NET records for the same failure (`error.type`, `exception.type`), so that
    /// dashboards work with either server.
    pub(crate) const fn type_name(&self) -> &'static str {
        match self {
            Self::BrowserUnavailable(_) => {
                "Atli.Reports.Engine.Chromium.BrowserUnavailableException"
            }
            Self::SandboxUnavailable { .. } => {
                "Atli.Reports.Engine.Chromium.BrowserSandboxUnavailableException"
            }
            Self::ConnectionClosed(_) => {
                "Atli.Reports.Engine.Chromium.BrowserConnectionClosedException"
            }
            Self::TargetCrashed => "Atli.Reports.Engine.Chromium.TargetCrashedException",
            Self::Protocol { .. } | Self::InvalidOptions(_) | Self::PdfTooLarge(_) => {
                "Atli.Reports.Engine.Chromium.Protocol.DevToolsProtocolException"
            }
            Self::CommandTimeout { .. } | Self::LoadTimeout(_) => {
                "Atli.Reports.Engine.Chromium.Protocol.DevToolsTimeoutException"
            }
            Self::PolicyDenied | Self::TooManyRequests(_) => {
                "Atli.Reports.Engine.Chromium.Network.NetworkPolicyException"
            }
            Self::Busy(_) => "Atli.Reports.Engine.Conversion.ConversionBusyException",
            Self::Canceled => "System.OperationCanceledException",
            Self::SinkClosed => "System.IO.IOException",
            Self::Unexpected(_) => "System.InvalidOperationException",
        }
    }

    /// The error a conversion that failed in `stage` reports.
    pub(crate) fn to_conversion_error(&self, stage: &str) -> ConversionError {
        use ConversionErrorKind as Kind;
        let kind = match self {
            Self::Canceled | Self::SinkClosed => return canceled(),
            Self::PolicyDenied | Self::TooManyRequests(_) => {
                return ConversionError::new(Kind::PolicyDenied, self.to_string());
            }
            Self::Busy(message) => return ConversionError::new(Kind::Busy, message.clone()),
            Self::Unexpected(_) => return ConversionError::new(Kind::RenderFailed, stage),
            Self::BrowserUnavailable(_)
            | Self::SandboxUnavailable { .. }
            | Self::ConnectionClosed(_) => Kind::BrowserUnavailable,
            Self::CommandTimeout { .. } | Self::LoadTimeout(_) => Kind::Timeout,
            Self::InvalidOptions(_) => Kind::InvalidRequest,
            Self::Protocol { .. } | Self::TargetCrashed | Self::PdfTooLarge(_) => {
                Kind::RenderFailed
            }
        };
        ConversionError::new(kind, format!("{stage}: {self}"))
    }
}

pub(crate) fn canceled() -> ConversionError {
    ConversionError::new(
        ConversionErrorKind::Canceled,
        "The conversion was canceled.",
    )
}

/// `is_cut` if the document asked for more time than it got.
pub(crate) fn signal_timeout(
    signal_name: &str,
    timeout: TimeSpan,
    is_cut: bool,
) -> ConversionError {
    ConversionError::new(
        ConversionErrorKind::SignalTimeout,
        format!(
            "Timed out waiting for signal '{signal_name}' after {}s{}",
            double(timeout.as_secs_f64()),
            if is_cut {
                ", the longest this server waits"
            } else {
                ""
            }
        ),
    )
}

pub(crate) fn conversion_timeout(timeout: TimeSpan) -> ConversionError {
    ConversionError::new(
        ConversionErrorKind::Timeout,
        format!(
            "The conversion did not finish within the conversion timeout of {}s.",
            seconds(timeout)
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_map_to_the_kind_and_message_clients_see() {
        use ConversionErrorKind as Kind;
        for (error, stage, kind, message) in [
            (
                EngineError::Busy("The engine is busy.".into()),
                "Failed to open a browser page",
                Kind::Busy,
                "The engine is busy.",
            ),
            (
                EngineError::unavailable("No Chrome executable was found."),
                "Failed to open a browser page",
                Kind::BrowserUnavailable,
                "Failed to open a browser page: No Chrome executable was found.",
            ),
            (
                EngineError::ConnectionClosed("The DevTools connection to the browser was lost."),
                "PDF generation failed",
                Kind::BrowserUnavailable,
                "PDF generation failed: The DevTools connection to the browser was lost.",
            ),
            (
                EngineError::CommandTimeout {
                    method: "Page.printToPDF",
                    timeout: TimeSpan::from_secs(30),
                },
                "PDF generation failed",
                Kind::Timeout,
                "PDF generation failed: The browser did not answer Page.printToPDF within 30s.",
            ),
            (
                EngineError::LoadTimeout(TimeSpan::from_secs(30)),
                "Failed waiting for the page",
                Kind::Timeout,
                "Failed waiting for the page: The document did not finish loading within 30s.",
            ),
            (
                EngineError::TargetCrashed,
                "Failed waiting for the page",
                Kind::RenderFailed,
                "Failed waiting for the page: The page crashed or was closed while it was rendering.",
            ),
            (
                EngineError::PdfTooLarge(120),
                "PDF generation failed",
                Kind::RenderFailed,
                "PDF generation failed: The PDF is too large: the browser's temporary directory has room for 120 MiB.",
            ),
            (
                EngineError::InvalidOptions("scale is outside of [0.1 - 2] range".into()),
                "PDF generation failed",
                Kind::InvalidRequest,
                "PDF generation failed: scale is outside of [0.1 - 2] range",
            ),
            (
                EngineError::PolicyDenied,
                "Failed to set HTML content",
                Kind::PolicyDenied,
                "The document requested an external resource or navigation denied by the rendering network policy.",
            ),
            (
                EngineError::Unexpected("boom".into()),
                "Failed to set HTML content",
                Kind::RenderFailed,
                "Failed to set HTML content",
            ),
            (
                EngineError::SinkClosed,
                "PDF generation failed",
                Kind::Canceled,
                "The conversion was canceled.",
            ),
        ] {
            let mapped = error.to_conversion_error(stage);
            assert_eq!((mapped.kind, mapped.message.as_str()), (kind, message));
        }
        assert_eq!(
            signal_timeout("ready", TimeSpan::from_millis(500), false).message,
            "Timed out waiting for signal 'ready' after 0.5s"
        );
        assert_eq!(
            conversion_timeout(TimeSpan::from_millis(200)).message,
            "The conversion did not finish within the conversion timeout of 0.2s."
        );
    }
}
