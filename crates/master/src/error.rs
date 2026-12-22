// SPDX-License-Identifier: GPL-3.0-or-later
//! The error type of this crate.
//!
//! Provenance: original code.

use std::fmt;
use std::io;
use std::path::Path;

use drivesalvage_formats::FormatError;

/// What went wrong while building or writing an image.
#[derive(Debug)]
pub enum MasterError {
    /// An I/O error, with what was being done.
    Io {
        /// What was being done ("cannot read ...").
        context: String,
        /// The error.
        error: io::Error,
    },
    /// An option or the input tree is invalid.
    Invalid(String),
    /// Something does not fit the chosen file systems (a file too large for the
    /// ISO level, too many directories for the path table, ...).
    TooLarge(String),
    /// A safety rule refused the operation (output inside the source tree, output
    /// exists, ...).
    Refused(String),
    /// An error from `drivesalvage-formats` (output file handling).
    Format(FormatError),
}

impl MasterError {
    /// An I/O error with context naming `path`.
    pub fn io(what: &str, path: &Path, error: io::Error) -> MasterError {
        MasterError::Io {
            context: format!("{what} {}", path.display()),
            error,
        }
    }
}

impl From<FormatError> for MasterError {
    fn from(e: FormatError) -> Self {
        match e {
            FormatError::Refused(m) => MasterError::Refused(m),
            other => MasterError::Format(other),
        }
    }
}

impl fmt::Display for MasterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MasterError::Io { context, error } => write!(f, "{context}: {error}"),
            MasterError::Invalid(m) => write!(f, "invalid: {m}"),
            MasterError::TooLarge(m) => write!(f, "does not fit: {m}"),
            MasterError::Refused(m) => write!(f, "refused: {m}"),
            MasterError::Format(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for MasterError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            MasterError::Io { error, .. } => Some(error),
            MasterError::Format(e) => Some(e),
            _ => None,
        }
    }
}
