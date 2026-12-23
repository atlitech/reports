//! The reports engine: HTML to PDF in one long-lived Chromium, one isolated browser context per
//! conversion, over a single `DevTools` connection. A port of `src/Atli.Reports.Engine`; see
//! `docs/engine/architecture.md` for the design both share.
//!
//! # Cancellation
//!
//! A conversion's future can be dropped at any await. Three rules make that safe:
//!
//! - A conversion never touches the socket. It hands finished messages to the connection's writer
//!   task, so dropping it cannot leave half a WebSocket frame behind.
//! - Whatever the browser has to be told to undo is owned by a value whose `Drop` starts the undoing
//!   in the background: a page disposes of its browser context, a PDF stream closes its handle.
//! - The browser lease and the conversion slot are released only after that work, whether the
//!   conversion finished, failed, was cancelled, or was dropped.
//!
//! Cancelling is therefore implemented as dropping: the converter races its work against the token,
//! the deadline, and the closed sink, and drops the work when one of them wins.
//!
//! # Telemetry
//!
//! Spans and span events have the target [`TELEMETRY_NAME`]. Log events have the .NET logger category
//! as their target and the .NET event ID in `event_id`. Metrics go to the global meter provider,
//! which must be installed before [`Engine::new`].

mod browser;
mod conversion;
mod devtools;
mod document;
mod engine;
mod error;
mod format;
mod health;
mod limiter;
mod loading;
mod network;
mod options;
mod page;
mod pdf;
mod signal;
mod telemetry;
#[cfg(test)]
mod tests;

pub use engine::Engine;
pub use options::{
    BrowserKind, BrowserOptions, BrowserTransport, ConcurrencyOptions, EngineOptions, NetworkMode,
    NetworkOptions,
};
pub use telemetry::TELEMETRY_NAME;
