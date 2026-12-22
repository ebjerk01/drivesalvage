// SPDX-License-Identifier: GPL-3.0-or-later
//! Codec for raw 2352-byte CD-ROM sectors: the foundation for recovering damaged CDs
//! by reading sectors several times and repairing them ourselves.
//!
//! - [`layout`]: sync, header (BCD MSF address and mode byte), Mode 0, Mode 1,
//!   Mode 2 formless, Mode 2 XA Form 1 and Form 2; MSF/LBA conversion.
//! - [`edc`]: the 32-bit EDC (CRC) of ECMA-130 14.3.
//! - [`ecc`]: the RSPC P and Q parity of ECMA-130 Annex A: encoding, syndromes,
//!   single-error and two-erasure decoding per codeword.
//! - [`analyze()`]: read-only classification (mode, form, address, EDC, ECC), robust
//!   against damaged headers.
//! - [`repair()`]: iterative P/Q decoding with optional C2 erasures ([`C2Map`]); a
//!   repair is accepted only when the EDC matches afterwards.
//! - [`scramble`]: the scrambler of ECMA-130 Annex B.
//! - [`synth`]: deterministic synthetic sectors and damage for tests.
//!
//! # Provenance
//!
//! Written from public standards only: ECMA-130 2nd edition (1996, identical to
//! ISO/IEC 10149), clauses 14, 15, 20, 21 and Annexes A and B; MMC-6 for the READ CD
//! sector types (CD-ROM XA Mode 2 Form 1/Form 2 layout) and the C2 error pointer
//! format; and textbook Reed-Solomon decoding (S. Lin and D. J. Costello, *Error
//! Control Coding*, 2nd ed.). No code from other CD tools was consulted or copied. See
//! each module's header.
//!
//! # Limits
//!
//! - Only Mode 1 and Mode 2 Form 1 have ECC. Form 2 has an optional EDC and no ECC:
//!   damage is detected, never repaired. Mode 2 formless has neither, and audio
//!   sectors (CD-DA) have no sync, EDC or ECC at all: they are reported unverifiable.
//! - Per codeword the code corrects one unknown error or two erasures. Beyond that,
//!   repair depends on the other direction and on accurate C2 flags; multiple reads
//!   (merging) are left to the caller.
//! - The Form 1 and Form 2 header is outside the EDC and ECC; a damaged address
//!   there is reported by [`analyze()`] but not repaired.
//! - CIRC (the C1/C2 layer below the sector) is the drive's job; this crate sees
//!   only its output and, through C2 pointers, its failures.

pub mod analyze;
pub mod c2;
pub mod ecc;
pub mod edc;
mod gf;
pub mod layout;
pub mod repair;
pub mod scramble;
pub mod synth;

use std::fmt;

pub use analyze::{analyze, EccStatus, EdcStatus, Integrity, ModeEvidence, SectorInfo, SyncStatus};
pub use c2::{BitOrder, C2Map};
pub use layout::{Mode, Msf, Subheader, SECTOR_SIZE};
pub use repair::{repair, RepairOutcome, UnrepairableReason, UnverifiableReason};

use layout::{HEADER, MODE1_INTERMEDIATE, MODE_BYTE, SUBHEADER_COPIES, SYNC, SYNC_LEN};

/// Errors from building a sector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildError {
    /// The user data does not have the mode's length.
    WrongLength {
        /// The mode.
        mode: Mode,
        /// Expected bytes.
        expected: usize,
        /// Bytes given.
        actual: usize,
    },
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BuildError::WrongLength {
                mode,
                expected,
                actual,
            } => write!(
                f,
                "{mode} needs {expected} bytes of user data, got {actual}"
            ),
        }
    }
}

impl std::error::Error for BuildError {}

fn check_len(mode: Mode, data: &[u8]) -> Result<(), BuildError> {
    if data.len() == mode.user_len() {
        Ok(())
    } else {
        Err(BuildError::WrongLength {
            mode,
            expected: mode.user_len(),
            actual: data.len(),
        })
    }
}

fn header(mode: Mode, msf: Msf) -> [u8; SECTOR_SIZE] {
    let mut s = [0u8; SECTOR_SIZE];
    s[..SYNC_LEN].copy_from_slice(&SYNC);
    s[12..15].copy_from_slice(&msf.to_bcd());
    s[MODE_BYTE] = mode.mode_byte();
    s
}

fn put_edc(s: &mut [u8; SECTOR_SIZE], mode: Mode) {
    if let Some((covered, field)) = mode.edc_layout() {
        let v = edc::edc(&s[covered]);
        s[field].copy_from_slice(&v.to_le_bytes());
    }
}

/// Builds a valid sector: sync, header, user data, and the EDC and ECC the mode has.
///
/// `user_data` must be [`Mode::user_len`] bytes (empty for Mode 0). Mode 2 Form 1 and
/// Form 2 get a plain data subheader ([`Subheader::data`]) and, for Form 2, an EDC;
/// use [`build_xa_sector`] to choose them.
pub fn build_sector(
    mode: Mode,
    msf: Msf,
    user_data: &[u8],
) -> Result<[u8; SECTOR_SIZE], BuildError> {
    match mode {
        Mode::Mode2Form1 | Mode::Mode2Form2 => build_xa_sector(
            msf,
            Subheader::data(mode == Mode::Mode2Form2),
            user_data,
            true,
        ),
        Mode::Mode0 | Mode::Mode1 | Mode::Mode2Formless => {
            check_len(mode, user_data)?;
            let mut s = header(mode, msf);
            s[mode.user_range()].copy_from_slice(user_data);
            if mode == Mode::Mode1 {
                put_edc(&mut s, mode);
                s[MODE1_INTERMEDIATE].fill(0);
                ecc::encode(&mut s);
            }
            Ok(s)
        }
    }
}

/// Builds a Mode 2 XA sector; the form follows `subheader` (submode bit 5). Form 1
/// gets EDC and ECC (computed with the header as zero); Form 2 gets an EDC when
/// `form2_edc` is set, else an all-zero EDC field.
pub fn build_xa_sector(
    msf: Msf,
    subheader: Subheader,
    user_data: &[u8],
    form2_edc: bool,
) -> Result<[u8; SECTOR_SIZE], BuildError> {
    let mode = if subheader.is_form2() {
        Mode::Mode2Form2
    } else {
        Mode::Mode2Form1
    };
    check_len(mode, user_data)?;
    let mut s = header(mode, msf);
    for r in SUBHEADER_COPIES {
        s[r].copy_from_slice(&subheader.to_bytes());
    }
    s[mode.user_range()].copy_from_slice(user_data);
    if mode == Mode::Mode2Form1 {
        put_edc(&mut s, mode);
        let hdr: [u8; 4] = s[HEADER].try_into().expect("4-byte header");
        s[HEADER].fill(0);
        ecc::encode(&mut s);
        s[HEADER].copy_from_slice(&hdr);
    } else if form2_edc {
        put_edc(&mut s, mode);
    }
    Ok(s)
}

/// The user data of a sector as [`analyze()`] identifies it: 2048 bytes for Mode 1 and
/// Form 1, 2324 for Form 2, 2336 for Mode 2 formless, none for Mode 0, and all 2352
/// bytes for a sector that is not recognised as data (audio).
pub fn user_data(raw: &[u8; SECTOR_SIZE]) -> &[u8] {
    match analyze(raw).mode {
        Some(m) => &raw[m.user_range()],
        None => &raw[..],
    }
}
