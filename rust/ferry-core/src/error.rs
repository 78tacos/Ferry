//! Errors shared by every part of Ferry, and cooperative cancellation.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("This migration file is password protected. Enter the password it was saved with.")]
    PasswordRequired,

    #[error("The password is not correct for this migration file.")]
    WrongPassword,

    /// The data (a migration file, a plan, a network message) is damaged or not what was expected.
    #[error("{0}")]
    InvalidData(String),

    /// Reading a source file failed part-way; the entry was marked abandoned and the package is still valid.
    #[error("{}", io_message(.0))]
    SourceRead(io::Error),

    /// Writing to the destination (file, drive, network) failed. The package cannot be completed.
    #[error("Could not write the migration data: {}", io_message(.0))]
    Destination(io::Error),

    /// Reading the package itself failed (network, drive or the other PC); the restore can't continue.
    #[error("{}", io_message(.0))]
    PackageRead(io::Error),

    /// The old PC could not finish reading this file while saving it; the entry carries no usable content.
    #[error("The old PC could not read this file completely while saving it.")]
    EntryAborted,

    #[error("The operation was cancelled.")]
    Cancelled,

    /// The new PC's disk filled up; the restore stops instead of failing every remaining file.
    #[error("The disk is full while writing {0}. Free up space on the new PC and run the migration again.")]
    DiskFull(String),

    /// Pairing with the other PC failed: a wrong code, or the two PCs run incompatible versions.
    #[error("{0}")]
    PairingFailed(String),

    /// The other PC sent an error or cancelled the migration.
    #[error("{0}")]
    Remote(String),

    #[error("{}", io_message(.0))]
    Io(#[from] io::Error),

    #[error("{0}")]
    Message(String),
}

impl Error {
    pub fn invalid(text: impl Into<String>) -> Self {
        Error::InvalidData(text.into())
    }

    pub fn msg(text: impl Into<String>) -> Self {
        Error::Message(text.into())
    }

    pub fn is_cancelled(&self) -> bool {
        matches!(self, Error::Cancelled)
    }

    /// The underlying I/O error, if this is one.
    pub fn io(&self) -> Option<&io::Error> {
        match self {
            Error::SourceRead(e) | Error::Destination(e) | Error::PackageRead(e) | Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::InvalidData(e.to_string())
    }
}

/// An I/O error's text the way Windows words it, without Rust's " (os error N)" suffix.
pub fn io_message(e: &io::Error) -> String {
    let text = e.to_string();
    match text.rfind(" (os error ") {
        Some(i) if text.ends_with(')') => text[..i].trim_end().to_string(),
        _ => text,
    }
}

/// The Win32 error code of an I/O error (2 = not found, 5 = access denied, 32/33 = in use).
pub fn win32_code(e: &io::Error) -> Option<i32> {
    e.raw_os_error()
}

/// True for "the file is being used by another process" and lock violations.
pub fn is_lock_error(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(32) | Some(33))
}

/// Cooperative cancellation shared between the UI or CLI and the engine's threads.
#[derive(Clone, Default, Debug)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    /// Returns `Err(Error::Cancelled)` once cancellation has been requested.
    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() { Err(Error::Cancelled) } else { Ok(()) }
    }
}
