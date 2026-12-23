//! The browser: finding it, running it, and keeping one alive for every conversion.

mod arguments;
mod environment;
mod finder;
mod instance;
mod manager;
mod process;

pub(crate) use finder::find;
pub(crate) use instance::BrowserInstance;
pub(crate) use manager::{BrowserLease, BrowserManager};
pub(crate) use process::delete_leftover_profiles;
#[cfg(test)]
pub(crate) use process::{BrowserProcess, delete_profiles_except};
