// SPDX-License-Identifier: GPL-3.0-or-later
//! Offline pipeline for raw NAND dumps (roadmap milestone M5).
//!
//! A raw dump is the byte-for-byte content of one or more NAND chips, read page by page
//! including the spare (out-of-band) area. Turning it back into a linear image means:
//!
//! 1. splitting the dump into pages and each page into data, metadata and ECC parity
//!    regions ([`layout`], [`dump`]);
//! 2. correcting bit errors with the BCH code that protects each chunk ([`bch`]);
//! 3. removing the XOR scrambling the controller applied ([`scramble`]), estimating the
//!    key statistically when it is not known ([`xorkey`]);
//! 4. undoing the interleave across chips, dies and planes and rebuilding the flash
//!    translation layer from the spare-area records ([`ftl`], [`reconstruct`]).
//!
//! [`synth`] is the other direction: a deterministic generator that turns a logical
//! image into a synthetic raw dump with known geometry, layout, ECC, scrambling, FTL and
//! injected bit errors. All tests in this crate use it; no real dump is ever needed.
//!
//! # Provenance
//!
//! Written from public textbook knowledge only (see each module's header):
//! - S. Lin and D. J. Costello, *Error Control Coding* (2nd ed., 2004), chapters 2 and 6
//!   (finite fields, binary BCH codes, Berlekamp–Massey, Chien search);
//! - J. L. Massey, "Shift-register synthesis and BCH decoding", IEEE Trans. Inf.
//!   Theory 15(1), 1969;
//! - ONFI and JEDEC NAND concepts of page, spare area, block, plane and die;
//! - M. Breeuwsma, M. de Jongh, C. Klaver, R. van der Knijff and M. Roeloffs,
//!   "Forensic Data Recovery from Flash Memory", Small Scale Digital Device Forensics
//!   Journal 1(1), 2007 (dump layout, spare-area FTL records, XOR scrambling analysis).
//!
//! The author read no firmware, NAND dumps, vendor tools or controller-specific
//! recovery code.
//!
//! # Limitations
//!
//! - **ECC:** binary BCH only. LDPC (most current TLC/QLC controllers) is not
//!   implemented; neither are erased-page-friendly parity inversion or ECC over
//!   scrambled-vs-plain data variants beyond "ECC protects the scrambled bytes".
//! - **Scrambling:** static keys are estimated statistically ([`xorkey`]). An LFSR
//!   seeded per page-in-block is estimated the same way, per position. An LFSR seeded
//!   per absolute page cannot be recovered blind: [`scramble::recurrence_from_known_plaintext`]
//!   identifies the LFSR (Berlekamp–Massey) from one known-plaintext page, but each
//!   other page's seed must then be known or found from L known plaintext bits of that
//!   page; reconstruction needs the scrambler as [`reconstruct::Descramble::Known`].
//! - **FTL:** only the simple spare-record model of [`ftl`] (LPN + sequence number,
//!   newest wins) or a static interleave. Real controllers keep mapping tables, block
//!   headers, wear-levelling and garbage-collection state in their own formats; those
//!   need per-controller specs.
//! - **Dumps:** one container format of our own ([`dump`]); no bad-block tables,
//!   factory-marker handling or per-chip geometry differences yet.

pub mod bch;
pub mod dump;
pub mod ftl;
pub mod gf;
pub mod layout;
pub mod prng;
pub mod reconstruct;
pub mod scramble;
pub mod synth;
pub mod xorkey;

use std::fmt;

/// Errors from building codes, layouts and dumps, or from reconstruction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// A finite-field or BCH parameter is out of range or inconsistent.
    InvalidEcc(String),
    /// The chip geometry is invalid.
    InvalidGeometry(String),
    /// The page layout is invalid for the geometry or the ECC.
    InvalidLayout(String),
    /// A buffer has the wrong length.
    SizeMismatch {
        /// What the buffer is.
        what: &'static str,
        /// Expected length in bytes.
        expected: usize,
        /// Actual length in bytes.
        actual: usize,
    },
    /// The logical image does not fit the synthetic dump.
    Capacity(String),
    /// Dump metadata text could not be parsed.
    Metadata(String),
    /// XOR key estimation found no usable key.
    KeyEstimation(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::InvalidEcc(s) => write!(f, "invalid ECC parameters: {s}"),
            Error::InvalidGeometry(s) => write!(f, "invalid geometry: {s}"),
            Error::InvalidLayout(s) => write!(f, "invalid page layout: {s}"),
            Error::SizeMismatch {
                what,
                expected,
                actual,
            } => write!(f, "{what}: expected {expected} bytes, got {actual}"),
            Error::Capacity(s) => write!(f, "capacity: {s}"),
            Error::Metadata(s) => write!(f, "dump metadata: {s}"),
            Error::KeyEstimation(s) => write!(f, "XOR key estimation: {s}"),
        }
    }
}

impl std::error::Error for Error {}

/// Result type of this crate.
pub type Result<T> = std::result::Result<T, Error>;
