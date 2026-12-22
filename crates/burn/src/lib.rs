// SPDX-License-Identifier: GPL-3.0-or-later
//! Burning: writes a program (tracks from an image or a mastered folder) to
//! a blank or appendable optical disc, then reads it back and compares.
//!
//! - [`media`]: what the loaded medium is and how it is written.
//! - [`probe`]: the drive and the medium (identity, status, next writable
//!   address, free space, write speeds).
//! - [`program`]: the tracks to write and where their blocks come from.
//! - [`cdtext`] and [`cue`]: CD-TEXT packs and the session-at-once cue sheet.
//! - [`plan`]: checks a burn against the medium and decides how to write.
//! - [`exec`]: writes, blanks and formats, with progress events and a stop
//!   flag; reports the state the disc is left in from the drive itself.
//! - [`verify`]: reads the disc back; SHA-256 per track, mismatching sectors,
//!   and the files they belong to.
//!
//! Safety: every command goes through the transport's allow-lists. Queries
//! use the read-only tables; every command that changes the medium is in
//! the burn table with `Effect::WriteMedium` and runs only under
//! `Policy::WriteMedium`, which the caller chooses after the user confirmed
//! the drive and medium (see docs/SAFETY.md and docs/BURN.md). Nothing in
//! this crate opens a device.
//!
//! Provenance: MMC-3 (T10/1363-D revision 10g, public draft) for the write
//! model (Write Parameters Page, TAO/SAO, cue sheets, CLOSE TRACK/SESSION,
//! BLANK, RESERVE TRACK, Annex J CD-TEXT), MMC-6 (T10/1836-D revision 2g)
//! for DVD+R/BD-R finalisation, FORMAT UNIT format types and profiles. No
//! burner or driver source was consulted. Original code.

pub mod cdtext;
pub mod cue;
pub mod exec;
pub mod media;
pub mod plan;
pub mod probe;
pub mod program;
pub mod verify;

use std::fmt;

use drivesalvage_transport::TransportError;

pub use exec::{blank, burn, format, Event, Outcome, StopFlag};
pub use media::Medium;
pub use plan::{plan, CloseMode, Options, Plan, WriteMode};
pub use probe::{probe, Probe};
pub use program::{Program, ProgramData, ProgramTrack, TrackKind};
pub use verify::{verify, VerifyReport};

/// What went wrong, in classes a caller can act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// The burn is not possible as asked (medium, options, source); nothing
    /// was written.
    Refused,
    /// The source could not be read.
    Source,
    /// The drive reported an error.
    Device,
    /// The user stopped it.
    Cancelled,
}

/// An error with a message that says what to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub kind: ErrorKind,
    pub message: String,
}

impl Error {
    pub fn refused(m: impl Into<String>) -> Error {
        Error {
            kind: ErrorKind::Refused,
            message: m.into(),
        }
    }

    pub fn source(m: impl Into<String>) -> Error {
        Error {
            kind: ErrorKind::Source,
            message: m.into(),
        }
    }

    pub fn device(what: &str, e: &TransportError) -> Error {
        Error {
            kind: ErrorKind::Device,
            message: format!("{what}: {e}"),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

/// The sense key, ASC and ASCQ of a CHECK CONDITION, if that is what `e` is.
pub fn sense_of(e: &TransportError) -> Option<(u8, u8, u8)> {
    match e {
        TransportError::Sense { key, asc, ascq } => Some((*key, *asc, *ascq)),
        _ => None,
    }
}
