//! Tests of the engine as a whole. Those in `chrome` run the installed browser; the others run a
//! scripted one, or a shell script that fails to be one.

mod chrome;
mod connection;
mod conversion;
mod lifecycle;
pub(crate) mod support;
mod telemetry;
