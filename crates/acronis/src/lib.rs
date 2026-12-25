// SPDX-License-Identifier: GPL-3.0-or-later
//! Read-only reader for Acronis True Image backups.
//!
//! - [`tibx`]: the `.tibx` archive format of True Image 2020 and later (disk and
//!   partition images): backup versions inside one file, differential versions
//!   in `NAME-000N.tibx` files, split volumes, AES-128/192/256 opened with the
//!   user's own password. A chosen disk or partition of a chosen version is a
//!   byte view ([`tibx::View`]) with the bytes of damaged or missing chunks
//!   listed as bad ranges, never filled with invented data.
//! - [`tib`]: the `.tib` file-level backups (full and incremental slices):
//!   the listing of every version and each file's data, with damaged blocks
//!   reported per file.
//!
//! # Provenance
//!
//! Acronis publishes no specification. This crate was written from:
//!
//! - prose format notes (no source code was opened): the `doc/` notes of
//!   github.com/prasadvagdargi/tibreader (`Format-Tibx.md`, `Format-Windows.md`,
//!   `Format-Sector.md`, `Files.md`) and the `docs/` write-ups of
//!   github.com/TreadingTheTiber/acronis-tib-reader (`FORMAT_TIBX.md`,
//!   `legacy/ARCHIVE3_ENCRYPTION.md`);
//! - our own study of backups made with Acronis True Image 30.2.1.42980 from a
//!   generated disk whose every file is known (path, size, SHA-256): page and
//!   tree layout, the meaning of the data-map key fields (backup version
//!   number), versions and their streams, the partition descriptors, the
//!   chunk index granularity, segment checksums, split and differential file
//!   placement and the encrypted layout were all checked or worked out there.
//!
//! Every fact used, and how it was confirmed, is listed in docs/ACRONIS.md.
//! Other readers were only run as black boxes (docs/PROVENANCE.md).
//!
//! # Safety
//!
//! Read-only: backup files are opened read-only and read with positional
//! reads. Every size and count read from a file is checked against the file
//! and a fixed cap before anything is allocated; decompression is bounded by
//! the declared size; parsers return errors on garbage and never panic
//! (deterministic fuzz tests per module). A password is used once per key
//! record of the archive: there is no guessing.

pub mod lz4;
pub mod tib;
pub mod tibx;
mod util;

/// Synthetic backups for tests in this workspace (not a writer for real
/// use: the layout is only what this reader expects).
#[doc(hidden)]
pub mod testkit;
#[cfg(test)]
mod tests;

use std::fmt;
use std::path::Path;

use serde::Serialize;

pub use drivesalvage_unlock::Key;

/// What went wrong, for callers that act on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// Not an Acronis backup.
    NotAcronis,
    /// The backup is encrypted and no password was given.
    NeedPassword,
    /// The password does not open the backup.
    WrongPassword,
    /// A part of the backup this reader cannot read (a variant not seen yet).
    Unsupported,
    /// The backup is too damaged to open.
    Damaged,
    /// A file of the backup is missing.
    MissingPart,
    /// The request does not match the backup (no such version, disk, ...).
    Usage,
    /// Reading a file failed.
    Io,
}

/// An error with its kind and an actionable message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    /// Kind.
    pub kind: ErrorKind,
    /// For people.
    pub msg: String,
}

impl Error {
    pub fn new(kind: ErrorKind, msg: impl Into<String>) -> Error {
        Error {
            kind,
            msg: msg.into(),
        }
    }
    pub(crate) fn damaged(msg: impl Into<String>) -> Error {
        Error::new(ErrorKind::Damaged, msg)
    }
    pub(crate) fn io(path: &Path, e: std::io::Error) -> Error {
        Error::new(ErrorKind::Io, format!("{}: {e}", path.display()))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for Error {}

/// Which Acronis format a file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// `.tibx` (True Image 2020 and later): disk and partition images.
    Tibx,
    /// `.tib` file-level backup (and the 2015+ .tib container in general).
    Tib,
}

impl Kind {
    /// Short name.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Tibx => "tibx",
            Kind::Tib => "tib",
        }
    }
}

/// The Acronis format of `path`, from its first bytes (never its name).
/// `None` for anything else or an unreadable file.
pub fn detect(path: &Path) -> Option<Kind> {
    use std::os::unix::fs::FileExt;
    let f = std::fs::File::open(path).ok()?;
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    let mut page = vec![0u8; tibx::PAGE];
    let n = f.read_at(&mut page, 0).ok()?;
    if n >= 32 && tib::is_header(&page[..32]) {
        return Some(Kind::Tib);
    }
    if n == tibx::PAGE && tibx::is_page(&page) {
        return Some(Kind::Tibx);
    }
    None
}
