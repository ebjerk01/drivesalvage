// SPDX-License-Identifier: GPL-3.0-or-later
//! Reed-Solomon error-correction data for disc images, so that a future scratch
//! loses nothing.
//!
//! - **Sidecar ECC file** ([`create_sidecar`]): parity for any file (ISO, BIN,
//!   anything), with selectable redundancy.
//! - **Augmented image** ([`augment`]): the image followed by its ECC area, sized
//!   to fill a medium, for burning; [`augmented`] finds the area again in an
//!   image read back from the disc.
//! - **Verify** ([`verify`]) locates damaged blocks (per-block CRC-32C, the image
//!   file's length, a ddrescue mapfile); **repair** ([`repair`]) rebuilds them by
//!   erasure decoding and never writes a block it cannot confirm.
//! - **dvdisaster** RS01 and RS03 ecc files and RS03 augmented images
//!   ([`dvd`]): verify and repair; RS02 augmented images ([`rs02`]): verify,
//!   repair and create; all from the public codec specification.
//!
//! The format is versioned and documented in `docs/ECC-FORMAT.md`; the user
//! guide is `docs/ECC.md`.
//!
//! Provenance: original code. Reed-Solomon and finite-field arithmetic from
//! textbooks (Lin and Costello; Blahut), code parameters of CCSDS 131.0-B as also
//! given in the public dvdisaster codec specification v1.01 (appendix C); no
//! dvdisaster source code was read. dvdisaster 0.79.10 (Ubuntu package) was used
//! as a black-box oracle only.

pub mod augmented;
pub mod check;
pub mod crc;
pub mod create;
pub mod dvd;
pub mod format;
pub mod gf;
pub mod io;
pub mod rs;
pub mod rs02;
mod simd;

pub use check::{
    mark_repaired, repair, verify, Ecc, EccSource, ImageSpec, RepairOutput, RepairReport,
    VerifyReport,
};
pub use create::{
    augment, create_sidecar, medium_capacity, parse_redundancy, plan_augment, AugmentOptions,
    CreateOptions, CreateReport, MEDIA,
};
pub use format::{Header, Kind, Params};
pub use io::{Bitmap, Control, Progress};

/// The vector kernel in use (`avx2` or `scalar`).
pub fn kernel_name() -> &'static str {
    simd::kernel_name()
}

/// Errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Reading or writing failed.
    Io(String),
    /// Bad arguments or input that cannot be processed.
    Invalid(String),
    /// ECC data damaged beyond use, or inconsistent.
    Corrupt(String),
    /// A newer or unknown format or parameter.
    Unsupported(String),
    /// The output exists (and overwriting was not asked for).
    Exists(String),
    /// No ECC data found.
    NotFound(String),
    /// The file is a dvdisaster ecc file (use the [`dvd`] functions).
    Dvdisaster,
    /// Stopped by the caller.
    Cancelled,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(s) | Error::Invalid(s) | Error::NotFound(s) => f.write_str(s),
            Error::Corrupt(s) => write!(f, "damaged or inconsistent ECC data: {s}"),
            Error::Unsupported(s) => write!(f, "not supported: {s}"),
            Error::Exists(s) => write!(f, "{s} exists; pass --force to replace it"),
            Error::Dvdisaster => f.write_str("this is a dvdisaster ecc file"),
            Error::Cancelled => f.write_str("cancelled"),
        }
    }
}

impl std::error::Error for Error {}
