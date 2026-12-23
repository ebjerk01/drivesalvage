// SPDX-License-Identifier: GPL-3.0-or-later
//! The error type of the flux crate.
//!
//! Provenance: original code.

use std::fmt;

/// A failure to read or understand an input, with an actionable message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);

impl Error {
    pub fn new(msg: impl Into<String>) -> Error {
        Error(msg.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Error {
        Error(e.to_string())
    }
}

/// Shorthand for a format error.
pub(crate) fn bad(msg: impl Into<String>) -> Error {
    Error(msg.into())
}
