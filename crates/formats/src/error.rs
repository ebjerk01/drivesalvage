// SPDX-License-Identifier: GPL-3.0-or-later
//! The error type of this crate.
//!
//! Provenance: original code.

use std::fmt;
use std::io;
use std::path::Path;

/// What went wrong while reading, converting or writing an image.
#[derive(Debug)]
pub enum FormatError {
    /// An I/O error on a named file.
    Io {
        /// What was being done ("cannot read ...").
        context: String,
        /// The error.
        error: io::Error,
    },
    /// A text file (cue sheet, CCD) does not parse.
    Parse {
        /// The file.
        file: String,
        /// 1-based line number; 0 when the problem is not tied to a line.
        line: usize,
        /// What is wrong.
        message: String,
    },
    /// The layout is inconsistent (indexes out of order, files too short, ...).
    Layout(String),
    /// The input uses a feature this crate does not read (MP3 files, ...).
    Unsupported(String),
    /// The target format cannot hold the data (Form 2 sectors in an ISO, ...).
    NotRepresentable(String),
    /// A safety rule refused the operation (output equals an input, exists, ...).
    Refused(String),
}

impl FormatError {
    /// An I/O error with context naming `path`.
    pub fn io(what: &str, path: &Path, error: io::Error) -> FormatError {
        FormatError::Io {
            context: format!("{what} {}", path.display()),
            error,
        }
    }
}

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FormatError::Io { context, error } => write!(f, "{context}: {error}"),
            FormatError::Parse {
                file,
                line,
                message,
            } => {
                if *line == 0 {
                    write!(f, "{file}: {message}")
                } else {
                    write!(f, "{file}:{line}: {message}")
                }
            }
            FormatError::Layout(m) => write!(f, "invalid layout: {m}"),
            FormatError::Unsupported(m) => write!(f, "unsupported: {m}"),
            FormatError::NotRepresentable(m) => write!(f, "not representable: {m}"),
            FormatError::Refused(m) => write!(f, "refused: {m}"),
        }
    }
}

impl std::error::Error for FormatError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            FormatError::Io { error, .. } => Some(error),
            _ => None,
        }
    }
}
