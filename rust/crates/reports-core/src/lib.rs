//! Types and contracts shared by the engine, the gateway, and the HTTP server.
//!
//! Everything here mirrors a public type or a wire format of the .NET implementation, so the two
//! servers can be compared like for like.

pub mod config;
mod convert;
mod health;
mod identity;
pub mod problem;
mod time_span;

pub use convert::{
    ConversionContext, ConversionError, ConversionErrorKind, ConvertRequest, Converter, Margins,
    PageOrientation, PaperSize, PdfOptions, PdfSink,
};
pub use futures_util::future::BoxFuture;
pub use health::{HealthCheck, HealthReport, HealthStatus};
pub use identity::Caller;
pub use time_span::{ParseTimeSpanError, TimeSpan};
