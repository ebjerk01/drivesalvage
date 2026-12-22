// SPDX-License-Identifier: GPL-3.0-or-later
//! Read-only classification of a raw sector: mode and form, address, and whether the
//! EDC and the ECC agree with the content.
//!
//! # Provenance
//!
//! Original code over the layouts of [`crate::layout`] (ECMA-130 clause 14, CD-ROM XA
//! as tabulated in MMC-6). The detection order is our own design:
//!
//! 1. **EDC.** An EDC that matches for one layout (Mode 1: 0..2064 with the sync taken
//!    as the standard pattern; Form 1: 16..2072; Form 2: 16..2348, non-zero field) is
//!    decisive: a random match has probability 2^-32. A match over an all-zero region
//!    is not counted (its EDC is zero in every layout).
//! 2. **ECC.** Otherwise the P and Q syndromes are evaluated twice, once with the
//!    header (Mode 1) and once with it zeroed (Form 1). A random byte pattern zeroes a
//!    codeword's two syndromes with probability 2^-16, so when at least
//!    [`ECC_EVIDENCE`] codewords that are not all zero check out under one reading, and
//!    no fewer than fail, that is the mode, even if the mode byte or sync is damaged.
//!    All-zero codewords are valid in every reading and count for nothing, so a
//!    mostly empty Form 2 sector is not mistaken for Form 1.
//! 3. **Header.** Otherwise the mode byte decides; for Mode 2 the subheader picks the
//!    form, using the copy pair that agrees. A Mode 2 sector whose subheader copies
//!    disagree in three or more of their four bytes has no XA structure and is
//!    formless.
//!
//! A sector whose sync has more than [`MAX_SYNC_ERRORS`] wrong bytes and that has no
//! EDC or ECC evidence is not recognised as a data sector (`mode: None`): audio, or
//! data too damaged to identify.

use crate::ecc;
use crate::edc::{edc, edc_update};
use crate::layout::{
    Mode, Msf, Subheader, HEADER, MODE2_USER, MODE_BYTE, SECTOR_SIZE, SUBHEADER_COPIES, SYNC,
    SYNC_LEN,
};

/// Most wrong sync bytes tolerated without EDC or ECC evidence.
pub const MAX_SYNC_ERRORS: usize = 3;
/// Non-zero codewords (of 138) that must check out for ECC evidence of a mode.
pub const ECC_EVIDENCE: usize = 8;

/// State of the 12-byte sync field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncStatus {
    /// The standard pattern.
    Exact,
    /// This many bytes differ from the pattern.
    Damaged(usize),
}

/// What the mode decision rests on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModeEvidence {
    /// The EDC of that layout matches.
    Edc,
    /// Most RSPC codewords check out under that layout.
    Ecc,
    /// The header mode byte (and the subheader, for Mode 2).
    Header,
    /// Mode 0 inferred from an all-zero body under an invalid mode byte.
    ZeroBody,
    /// Not recognised.
    None,
}

/// EDC verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdcStatus {
    /// Matches.
    Ok,
    /// Does not match.
    Mismatch,
    /// Form 2 sector with an all-zero (absent) EDC field.
    Absent,
    /// The mode has no EDC.
    NotApplicable,
}

/// RSPC verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EccStatus {
    /// All 86 P and 52 Q codewords have zero syndromes.
    Clean,
    /// Codewords with non-zero syndromes.
    Errors {
        /// Failing P codewords (of 86).
        p_bad: usize,
        /// Failing Q codewords (of 52).
        q_bad: usize,
    },
    /// The mode has no ECC.
    NotApplicable,
}

/// Overall verdict of [`analyze`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Integrity {
    /// Every check the mode has passed: sync, EDC and ECC; or a Mode 0 sector whose
    /// body is all zero.
    Verified,
    /// A check failed (the sector may still be repairable).
    Damaged,
    /// The content cannot be checked: Mode 2 formless, Form 2 without EDC, or not a
    /// data sector.
    Unprotected,
}

/// Everything [`analyze`] finds out about a sector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectorInfo {
    /// The sync field.
    pub sync: SyncStatus,
    /// The detected mode; `None` if this does not look like a data sector.
    pub mode: Option<Mode>,
    /// What the mode decision rests on.
    pub evidence: ModeEvidence,
    /// The raw header mode byte.
    pub mode_byte: u8,
    /// The header address, if it is valid BCD. For Mode 2 Form 1 and Form 2 the
    /// header is protected by neither EDC nor ECC, so it may be wrong even in a
    /// verified sector.
    pub msf: Option<Msf>,
    /// The XA subheader (from the copy that agrees with the other, else the first),
    /// for Form 1 and Form 2.
    pub subheader: Option<Subheader>,
    /// Whether the two subheader copies are equal (Form 1 and Form 2 only).
    pub subheader_copies_match: Option<bool>,
    /// EDC verdict.
    pub edc: EdcStatus,
    /// RSPC verdict.
    pub ecc: EccStatus,
    /// Summary.
    pub integrity: Integrity,
}

impl SectorInfo {
    /// Whether the EDC matches.
    pub fn edc_ok(&self) -> bool {
        self.edc == EdcStatus::Ok
    }

    /// Whether all ECC syndromes are zero (false for modes without ECC).
    pub fn ecc_clean(&self) -> bool {
        self.ecc == EccStatus::Clean
    }
}

fn sync_status(raw: &[u8; SECTOR_SIZE]) -> SyncStatus {
    let bad = raw[..SYNC_LEN]
        .iter()
        .zip(SYNC.iter())
        .filter(|(a, b)| a != b)
        .count();
    if bad == 0 {
        SyncStatus::Exact
    } else {
        SyncStatus::Damaged(bad)
    }
}

/// EDC check for `mode`; Mode 1 is computed with the standard sync pattern in place
/// of bytes 0..12, so that a damaged sync does not hide good data.
pub(crate) fn edc_status(raw: &[u8; SECTOR_SIZE], mode: Mode) -> EdcStatus {
    let Some((covered, field)) = mode.edc_layout() else {
        return EdcStatus::NotApplicable;
    };
    let stored = u32::from_le_bytes(raw[field].try_into().expect("4-byte EDC field"));
    if mode == Mode::Mode2Form2 && stored == 0 {
        return EdcStatus::Absent;
    }
    let computed = if covered.start == 0 {
        edc_update(edc(&SYNC), &raw[SYNC_LEN..covered.end])
    } else {
        edc(&raw[covered])
    };
    if computed == stored {
        EdcStatus::Ok
    } else {
        EdcStatus::Mismatch
    }
}

/// The sector as the RSPC sees it for `mode`: Form 1 with the header zeroed.
pub(crate) fn ecc_view(raw: &[u8; SECTOR_SIZE], mode: Mode) -> [u8; SECTOR_SIZE] {
    let mut v = *raw;
    if mode == Mode::Mode2Form1 {
        v[HEADER].fill(0);
    }
    v
}

fn ecc_status(raw: &[u8; SECTOR_SIZE], mode: Mode) -> EccStatus {
    if !mode.has_ecc() {
        return EccStatus::NotApplicable;
    }
    match ecc::bad_codewords(&ecc_view(raw, mode)) {
        (0, 0) => EccStatus::Clean,
        (p_bad, q_bad) => EccStatus::Errors { p_bad, q_bad },
    }
}

fn subheader_copies(raw: &[u8; SECTOR_SIZE]) -> [[u8; 4]; 2] {
    SUBHEADER_COPIES.map(|r| raw[r].try_into().expect("4-byte subheader"))
}

/// Decide the mode. Returns the mode and the evidence.
fn detect(raw: &[u8; SECTOR_SIZE], sync: SyncStatus) -> (Option<Mode>, ModeEvidence) {
    // 1. EDC. A match over an all-zero region (EDC 0) says nothing: an empty Mode 0
    //    or Mode 2 sector matches the Form 1 layout that way.
    let [c0, c1] = subheader_copies(raw);
    for mode in [Mode::Mode1, Mode::Mode2Form1, Mode::Mode2Form2] {
        let informative = match mode.edc_layout() {
            Some((covered, _)) if covered.start > 0 => raw[covered].iter().any(|&b| b != 0),
            _ => true,
        };
        if informative && edc_status(raw, mode) == EdcStatus::Ok {
            return (Some(mode), ModeEvidence::Edc);
        }
    }

    // 2. ECC.
    let score = |mode| ecc::census(&ecc_view(raw, mode));
    let (s1, sf1) = (score(Mode::Mode1), score(Mode::Mode2Form1));
    let qualifies = |c: ecc::Census| c.good_nonzero >= ECC_EVIDENCE && c.good_nonzero >= c.bad;
    let margin = |c: ecc::Census| c.good_nonzero as isize - c.bad as isize;
    if qualifies(s1) || qualifies(sf1) {
        let mode = match margin(s1).cmp(&margin(sf1)) {
            std::cmp::Ordering::Greater => Mode::Mode1,
            std::cmp::Ordering::Less => Mode::Mode2Form1,
            std::cmp::Ordering::Equal if raw[MODE_BYTE] == 1 => Mode::Mode1,
            std::cmp::Ordering::Equal => Mode::Mode2Form1,
        };
        return (Some(mode), ModeEvidence::Ecc);
    }

    // 3. Header.
    if let SyncStatus::Damaged(n) = sync {
        if n > MAX_SYNC_ERRORS {
            return (None, ModeEvidence::None);
        }
    }
    let body_zero = raw[MODE2_USER].iter().all(|&b| b == 0);
    let mode = match raw[MODE_BYTE] {
        0 => Mode::Mode0,
        1 => Mode::Mode1,
        2 => {
            let differing = c0.iter().zip(c1.iter()).filter(|(a, b)| a != b).count();
            if differing >= 3 {
                Mode::Mode2Formless
            } else if c0[2] == c1[2] {
                if c0[2] & crate::layout::SUBMODE_FORM2 != 0 {
                    Mode::Mode2Form2
                } else {
                    Mode::Mode2Form1
                }
            } else {
                // The submode copies disagree and the ECC does not support Form 1.
                Mode::Mode2Form2
            }
        }
        _ if body_zero => return (Some(Mode::Mode0), ModeEvidence::ZeroBody),
        _ => return (None, ModeEvidence::None),
    };
    (Some(mode), ModeEvidence::Header)
}

/// Classifies a raw 2352-byte sector without changing it.
pub fn analyze(raw: &[u8; SECTOR_SIZE]) -> SectorInfo {
    let sync = sync_status(raw);
    let (mode, evidence) = detect(raw, sync);
    let msf = Msf::from_bcd([raw[12], raw[13], raw[14]]);
    let (mut subheader, mut copies_match) = (None, None);
    if mode.is_some_and(Mode::has_subheader) {
        let [c0, c1] = subheader_copies(raw);
        subheader = Some(Subheader::from_bytes(c0));
        copies_match = Some(c0 == c1);
    }
    let (edc, ecc) = match mode {
        Some(m) => (edc_status(raw, m), ecc_status(raw, m)),
        None => (EdcStatus::NotApplicable, EccStatus::NotApplicable),
    };
    let integrity = match mode {
        None | Some(Mode::Mode2Formless) => Integrity::Unprotected,
        Some(Mode::Mode2Form2) if edc == EdcStatus::Absent => Integrity::Unprotected,
        Some(Mode::Mode0) => {
            if sync == SyncStatus::Exact && raw[16..].iter().all(|&b| b == 0) {
                Integrity::Verified
            } else {
                Integrity::Damaged
            }
        }
        Some(m) => {
            let ecc_ok = !m.has_ecc() || ecc == EccStatus::Clean;
            if sync == SyncStatus::Exact && edc == EdcStatus::Ok && ecc_ok {
                Integrity::Verified
            } else {
                Integrity::Damaged
            }
        }
    };
    SectorInfo {
        sync,
        mode,
        evidence,
        mode_byte: raw[MODE_BYTE],
        msf,
        subheader,
        subheader_copies_match: copies_match,
        edc,
        ecc,
        integrity,
    }
}
