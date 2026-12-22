// SPDX-License-Identifier: GPL-3.0-or-later
//! Errors of the project library.
//!
//! Provenance: original code.

use std::fmt;
use std::io;

use drivesalvage_merge::{MergeError, StoreError};

/// Anything that can go wrong with a project.
#[derive(Debug)]
pub enum Error {
    /// File I/O failed.
    Io {
        /// What was being done.
        context: String,
        /// The OS error.
        source: io::Error,
    },
    /// An observation log could not be read or written.
    Store {
        /// Which log.
        context: String,
        /// The store error.
        source: StoreError,
    },
    /// The merge failed.
    Merge(MergeError),
    /// The manifest is missing, damaged, not ours or too new.
    Manifest(String),
    /// Another process holds the project.
    Locked(String),
    /// The project is inconsistent or damaged in a way that makes the operation
    /// unsafe.
    Damaged(String),
    /// The request is not valid (wrong sector size, existing output, ...).
    Invalid(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io { context, source } => write!(f, "{context}: {source}"),
            Error::Store { context, source } => write!(f, "{context}: {source}"),
            Error::Merge(e) => write!(f, "merge failed: {e}"),
            Error::Manifest(m) => write!(f, "manifest: {m}"),
            Error::Locked(m) => write!(f, "project is locked: {m}"),
            Error::Damaged(m) => write!(f, "project is damaged: {m}"),
            Error::Invalid(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io { source, .. } => Some(source),
            Error::Store { source, .. } => Some(source),
            Error::Merge(e) => Some(e),
            _ => None,
        }
    }
}

impl From<MergeError> for Error {
    fn from(e: MergeError) -> Self {
        Error::Merge(e)
    }
}

/// Result alias.
pub type Result<T> = std::result::Result<T, Error>;

/// Wraps an I/O error with context.
pub(crate) fn io_err(context: impl Into<String>) -> impl FnOnce(io::Error) -> Error {
    let context = context.into();
    move |source| Error::Io { context, source }
}

/// Wraps a store error with context.
pub(crate) fn store_err(context: impl Into<String>) -> impl FnOnce(StoreError) -> Error {
    let context = context.into();
    move |source| Error::Store { context, source }
}
