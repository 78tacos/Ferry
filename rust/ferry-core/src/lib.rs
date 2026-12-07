//! Ferry's engine: finds what can move on the old PC, packs it into a .ferry stream (a file or a network
//! transfer), and applies it on the new PC with every change journaled for undo.

pub mod engine;
pub mod error;
pub mod infrastructure;
pub mod json;
pub mod migrators;
pub mod model;
pub mod packaging;
pub mod reporting;
pub mod rollback;
#[cfg(test)]
pub(crate) mod test_support;
pub mod time;
pub mod transport;

pub use error::{CancelToken, Error, Result};

/// The version written into packages, reports and logs.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
