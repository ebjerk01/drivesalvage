// SPDX-License-Identifier: GPL-3.0-or-later
//! A virtual optical drive: an MMC target that executes CDBs against a disc image.
//!
//! [`VirtualDrive`] answers the commands an optical drive answers (identification,
//! configuration, events, mode pages, capacity, TOC, disc and track information,
//! READ (10)/(12), READ CD and READ CD MSF, sub-channel, tray and lock, and
//! the volatile read speed and Read Retry Count settings) from a
//! [`Medium`]: an ISO, CUE/BIN or CloneCD image opened with
//! `drivesalvage-formats`, presented as a CD-ROM, CD-R, DVD-ROM or BD-ROM. The
//! medium is read-only.
//!
//! [`adapter::in_process`] puts the drive behind the transport crate's mock, so
//! drivesalvage's own optical code runs against it in tests and in `drivesalvage
//! vdrive probe`.
//!
//! Faithful replay ([`replay`]) is off unless a [`Replay`] is attached to the
//! medium: reads then return captured evidence (failed reads with their sense,
//! raw sectors with their C2 pointers, or the bad areas of a ddrescue mapfile).
//! Replay never invents errors or signatures, has no protection-specific
//! behaviour, and does not change how the drive identifies itself.
//!
//! [`recorder::VirtualRecorder`] is a writable recorder for blank CD-R/RW,
//! DVD±R (DL), DVD±RW, DVD-RAM and BD-R/RE media, for testing `burn`.
//!
//! Nothing here attaches to the operating system's SCSI layer; see the crate
//! README for the plan.
//!
//! # Provenance
//!
//! Written from the public standards only: MMC-6 (T10/1836-D revision 2g), MMC-3
//! (T10/1363-D revision 10g) where MMC-6 dropped a definition (mode page 2Ah, raw
//! P-W sub-channel, READ SUB-CHANNEL), SPC-4 (sense data, INQUIRY, VPD, CDB
//! format) and ECMA-130 (CD sector layout, through `drivesalvage-cdsector`). Each
//! module names the clauses it follows. No emulator, driver or firmware source was
//! consulted.

pub mod adapter;
pub mod audio;
pub mod config;
pub mod drive;
pub mod medium;
pub mod omnidrive;
pub mod readcd;
pub mod recorder;
pub mod replay;
pub mod sense;
pub mod state;
pub mod toc;

use std::fmt;

use drivesalvage_formats::FormatError;
use drivesalvage_merge::StoreError;

pub use adapter::{in_process, in_process_shared, SharedDrive};
pub use config::DriveConfig;
pub use drive::VirtualDrive;
pub use medium::{MediaKind, Medium, RawSector, SectorKind};
pub use recorder::{BlankMedia, RecorderConfig, SharedRecorder, VirtualRecorder};
pub use replay::{Replay, Replayed, SampleChoice};
pub use sense::{Completion, Sense, Status};
pub use state::{ConditionalSector, DriveStateModel};

/// Why a medium or a replay could not be set up.
#[derive(Debug)]
pub enum Error {
    /// The image could not be opened.
    Format(FormatError),
    /// The sample store could not be opened.
    Store(StoreError),
    /// The mapfile could not be read.
    Mapfile(String),
    /// A file could not be read.
    Io(String),
    /// The image or evidence does not fit the requested medium.
    Invalid(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Format(e) => write!(f, "{e}"),
            Error::Store(e) => write!(f, "sample store: {e}"),
            Error::Mapfile(e) => write!(f, "mapfile: {e}"),
            Error::Io(e) | Error::Invalid(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for Error {}

impl From<FormatError> for Error {
    fn from(e: FormatError) -> Error {
        Error::Format(e)
    }
}

impl From<StoreError> for Error {
    fn from(e: StoreError) -> Error {
        Error::Store(e)
    }
}
