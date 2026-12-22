// SPDX-License-Identifier: GPL-3.0-or-later
//! Sector repair: iterative RSPC decoding with optional C2 erasures, accepted only
//! when the EDC confirms it.
//!
//! # Provenance
//!
//! Original code. Codeword decoding from [`crate::ecc`] (ECMA-130 Annex A codes,
//! textbook RS decoding); alternating row/column decoding of a product code with
//! erasures, the standard way to decode product codes (Lin and Costello, *Error
//! Control Coding*, 2nd ed., on product codes). The acceptance rule is our own.
//!
//! # The model
//!
//! Each of the 86 P and 52 Q codewords has two parity bytes (minimum distance 3). Per
//! codeword the decoder fixes one error of unknown position, or two erasures (bytes
//! flagged by the drive's C2 pointers, [`C2Map`]), or one erasure checked by the
//! second syndrome. A codeword with more damage is left alone: the other direction
//! may reduce it later. P and Q passes alternate until a round changes nothing (at
//! most [`MAX_ROUNDS`]).
//!
//! A distance-3 code miscorrects some double errors into a third wrong byte, and two
//! erasures leave no check at all, so the decoder alone may produce a wrong sector.
//! The **EDC is the arbiter**: a result is accepted only if its EDC matches (a wrong
//! sector passes with probability about 2^-32). Then the parity is regenerated from
//! the verified content. If the EDC does not match, the decoder is re-run without the
//! C2 flags (they may be wrong or misaligned) and with erasures only (no blind
//! single-error guesses); if no attempt yields a matching EDC, the sector is reported
//! [`RepairOutcome::Unrepairable`] and left unchanged.

use crate::analyze::{analyze, ecc_view, edc_status, EdcStatus};
use crate::c2::C2Map;
use crate::ecc::{
    self, locate_single, single_erasure_consistent, solve_two_erasures, syndromes, P_VECTORS,
    Q_VECTORS,
};
use crate::layout::{Mode, HEADER, MODE1_INTERMEDIATE, MODE_BYTE, SECTOR_SIZE, SYNC, SYNC_LEN};

/// Most P+Q rounds per attempt.
pub const MAX_ROUNDS: u32 = 16;

/// Why a sector could not be repaired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnrepairableReason {
    /// The check failed and the mode has no ECC to repair with: Mode 0 with a
    /// non-zero body, or Mode 2 Form 2 with a failing EDC.
    NoEcc,
    /// Decoding stalled with failing codewords (counts after the first attempt).
    TooManyErrors {
        /// Failing P codewords (of 86).
        p_bad: usize,
        /// Failing Q codewords (of 52).
        q_bad: usize,
    },
    /// Decoding reached a sector with valid ECC but the EDC rejects it: the damage
    /// exceeded the code and the decoder converged on a wrong sector.
    EdcMismatch,
}

/// Why a sector cannot be checked at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnverifiableReason {
    /// Not recognised as a data sector (audio, or a damaged sync with no EDC or ECC
    /// evidence).
    NotDataSector,
    /// Mode 2 formless, or Form 2 without a recorded EDC.
    NoEdc,
}

/// Result of [`repair`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepairOutcome {
    /// Nothing to repair: every check passed. The sector is unchanged.
    Clean,
    /// Repaired and verified by the EDC; the sector now holds the repaired bytes.
    Repaired {
        /// Number of bytes changed.
        bytes_changed: usize,
        /// Positions of the changed bytes, ascending.
        positions: Vec<u16>,
        /// P+Q rounds that changed something in the accepted attempt.
        passes: u32,
        /// Whether C2 erasures were used by the accepted attempt.
        used_erasures: bool,
    },
    /// Damaged beyond repair; the sector is unchanged.
    Unrepairable {
        /// Why.
        reason: UnrepairableReason,
    },
    /// No EDC to verify against; the sector is unchanged.
    Unverifiable {
        /// Why.
        reason: UnverifiableReason,
    },
}

impl RepairOutcome {
    /// Clean or repaired: the sector content is verified.
    pub fn is_good(&self) -> bool {
        matches!(self, RepairOutcome::Clean | RepairOutcome::Repaired { .. })
    }
}

/// What the per-codeword decoder may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Strategy {
    /// Use the erasure flags, and locate single unknown errors too.
    ErrorsAndErasures,
    /// Ignore the flags; single-error correction only.
    ErrorsOnly,
    /// Only fill flagged bytes; never guess an error position.
    ErasuresOnly,
}

/// Which passes run in each round (tests use one direction alone).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Plan {
    pub p: bool,
    pub q: bool,
}

impl Plan {
    pub(crate) const BOTH: Plan = Plan { p: true, q: true };
}

/// Decodes one codeword in place. Returns whether bytes or flags changed.
fn fix_codeword(
    buf: &mut [u8; SECTOR_SIZE],
    erased: &mut [bool; SECTOR_SIZE],
    v: &[u16],
    strategy: Strategy,
) -> bool {
    let n = v.len();
    let (s0, s1) = syndromes(buf, v);
    let mut idx = [0usize; 2];
    let mut k = 0;
    for (i, &p) in v.iter().enumerate() {
        if erased[p as usize] {
            if k < 2 {
                idx[k] = i;
            }
            k += 1;
        }
    }
    if (s0, s1) == (0, 0) {
        // A valid codeword: its flagged bytes were right after all.
        if k == 0 {
            return false;
        }
        for &p in v {
            erased[p as usize] = false;
        }
        return true;
    }
    if k == 1 && single_erasure_consistent(n, idx[0], s0, s1) {
        let p = v[idx[0]] as usize;
        buf[p] ^= s0;
        erased[p] = false;
        return true;
    }
    if k == 2 {
        let (ei, ej) = solve_two_erasures(n, idx[0], idx[1], s0, s1);
        for (i, e) in [(idx[0], ei), (idx[1], ej)] {
            let p = v[i] as usize;
            buf[p] ^= e;
            erased[p] = false;
        }
        return true;
    }
    if strategy == Strategy::ErasuresOnly {
        return false;
    }
    match locate_single(n, s0, s1) {
        // With three or more flags, only trust a located error that is flagged.
        Some(i) if k <= 1 || erased[v[i] as usize] => {
            let p = v[i] as usize;
            buf[p] ^= s0;
            erased[p] = false;
            true
        }
        _ => false,
    }
}

/// Alternating P and Q passes until a round changes nothing. Returns the number of
/// rounds that changed something.
pub(crate) fn iterate(
    buf: &mut [u8; SECTOR_SIZE],
    erased: &mut [bool; SECTOR_SIZE],
    strategy: Strategy,
    plan: Plan,
) -> u32 {
    for round in 0..MAX_ROUNDS {
        let mut changed = false;
        if plan.p {
            for v in P_VECTORS.iter() {
                changed |= fix_codeword(buf, erased, v, strategy);
            }
        }
        if plan.q {
            for v in Q_VECTORS.iter() {
                changed |= fix_codeword(buf, erased, v, strategy);
            }
        }
        if !changed {
            return round;
        }
    }
    MAX_ROUNDS
}

/// Install `fixed` if it differs from `raw`.
fn finish(
    raw: &mut [u8; SECTOR_SIZE],
    fixed: &[u8; SECTOR_SIZE],
    passes: u32,
    used_erasures: bool,
) -> RepairOutcome {
    let positions: Vec<u16> = (0..SECTOR_SIZE)
        .filter(|&i| raw[i] != fixed[i])
        .map(|i| i as u16)
        .collect();
    if positions.is_empty() {
        return RepairOutcome::Clean;
    }
    *raw = *fixed;
    RepairOutcome::Repaired {
        bytes_changed: positions.len(),
        positions,
        passes,
        used_erasures,
    }
}

/// Repair of a Mode 1 or Mode 2 Form 1 sector.
fn repair_rspc(raw: &mut [u8; SECTOR_SIZE], mode: Mode, erasures: Option<&C2Map>) -> RepairOutcome {
    let mut base = ecc_view(raw, mode);
    base[..SYNC_LEN].copy_from_slice(&SYNC);
    let mut flags = erasures.map_or([false; SECTOR_SIZE], |m| *m.as_flags());
    flags[..SYNC_LEN].fill(false);
    if mode == Mode::Mode2Form1 {
        flags[HEADER].fill(false);
    }
    let strategies: &[Strategy] = if flags.contains(&true) {
        &[
            Strategy::ErrorsAndErasures,
            Strategy::ErrorsOnly,
            Strategy::ErasuresOnly,
        ]
    } else {
        &[Strategy::ErrorsOnly]
    };
    let mut first_failure = None;
    let mut converged = false;
    for &strategy in strategies {
        let mut w = base;
        let mut fl = if strategy == Strategy::ErrorsOnly {
            [false; SECTOR_SIZE]
        } else {
            flags
        };
        let passes = iterate(&mut w, &mut fl, strategy, Plan::BOTH);
        if edc_status(&w, mode) == EdcStatus::Ok {
            // The content is verified: regenerate everything derived from it.
            if mode == Mode::Mode1 {
                w[MODE1_INTERMEDIATE].fill(0);
            }
            ecc::encode(&mut w);
            if mode == Mode::Mode2Form1 {
                w[HEADER].copy_from_slice(&raw[HEADER]);
                w[MODE_BYTE] = mode.mode_byte();
            }
            return finish(raw, &w, passes, strategy != Strategy::ErrorsOnly);
        }
        let (p_bad, q_bad) = ecc::bad_codewords(&w);
        converged |= p_bad == 0 && q_bad == 0;
        first_failure.get_or_insert(UnrepairableReason::TooManyErrors { p_bad, q_bad });
    }
    let reason = if converged {
        UnrepairableReason::EdcMismatch
    } else {
        first_failure.expect("at least one attempt ran")
    };
    RepairOutcome::Unrepairable { reason }
}

/// Checks a raw sector and repairs it in place when that can be verified.
///
/// `erasures` are the drive's C2 pointers for this read, if any. The sector is
/// changed only when the outcome is [`RepairOutcome::Repaired`]; the repaired
/// content always has a matching EDC (and, for Mode 1 and Form 1, valid P and Q
/// parity). For Mode 2 Form 1 and Form 2 the header address is not protected and is
/// left as read; the mode byte is set to 2 once the EDC has confirmed the form.
pub fn repair(raw: &mut [u8; SECTOR_SIZE], erasures: Option<&C2Map>) -> RepairOutcome {
    let info = analyze(raw);
    let Some(mode) = info.mode else {
        return RepairOutcome::Unverifiable {
            reason: UnverifiableReason::NotDataSector,
        };
    };
    match mode {
        Mode::Mode1 | Mode::Mode2Form1 => repair_rspc(raw, mode, erasures),
        Mode::Mode2Formless => RepairOutcome::Unverifiable {
            reason: UnverifiableReason::NoEdc,
        },
        Mode::Mode0 => {
            if raw[16..].iter().any(|&b| b != 0) {
                return RepairOutcome::Unrepairable {
                    reason: UnrepairableReason::NoEcc,
                };
            }
            let mut fixed = *raw;
            fixed[..SYNC_LEN].copy_from_slice(&SYNC);
            finish(raw, &fixed, 0, false)
        }
        Mode::Mode2Form2 => match info.edc {
            EdcStatus::Ok => {
                let mut fixed = *raw;
                fixed[..SYNC_LEN].copy_from_slice(&SYNC);
                fixed[MODE_BYTE] = mode.mode_byte();
                finish(raw, &fixed, 0, false)
            }
            EdcStatus::Absent => RepairOutcome::Unverifiable {
                reason: UnverifiableReason::NoEdc,
            },
            _ => RepairOutcome::Unrepairable {
                reason: UnrepairableReason::NoEcc,
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ecc::codewords_of;
    use crate::synth::{random_sector, Rng};

    fn run(buf: &mut [u8; SECTOR_SIZE], plan: Plan) {
        let mut fl = [false; SECTOR_SIZE];
        iterate(buf, &mut fl, Strategy::ErrorsOnly, plan);
    }

    /// x and z share a P codeword, x and y share a Q codeword; y is alone in its P
    /// codeword and z alone in its Q codeword. P alone fixes y but is stuck on {x, z};
    /// Q alone fixes z but is stuck on {x, y}; alternating fixes all three.
    #[test]
    fn product_iteration_beats_either_direction() {
        let orig = random_sector(&mut Rng::new(11), Mode::Mode1, 1234);
        // Byte positions: word w at plane 0 is byte 12 + 2w. Row r, column c is word
        // 43r + c, on diagonal (r - c) mod 26.
        let at = |r: usize, c: usize| 12 + 2 * (43 * r + c);
        let x = at(5, 3); // P column 3, diagonal 2
        let z = at(9, 3); // P column 3, diagonal 6
        let y = at(6, 4); // P column 4, diagonal 2
        assert_eq!(codewords_of(x).0, codewords_of(z).0);
        assert_eq!(codewords_of(x).1, codewords_of(y).1);
        assert_ne!(codewords_of(x).1, codewords_of(z).1);
        assert_ne!(codewords_of(x).0, codewords_of(y).0);
        let mut damaged = orig;
        for p in [x, y, z] {
            damaged[p] ^= 0xA5;
        }
        for plan in [Plan { p: true, q: false }, Plan { p: false, q: true }] {
            let mut b = damaged;
            run(&mut b, plan);
            assert_ne!(b, orig, "{plan:?} alone must not suffice");
        }
        let mut b = damaged;
        run(&mut b, Plan::BOTH);
        assert_eq!(b, orig);
    }

    #[test]
    fn two_erasures_in_every_p_codeword() {
        let orig = random_sector(&mut Rng::new(12), Mode::Mode1, 99);
        let mut b = orig;
        let mut fl = [false; SECTOR_SIZE];
        for (i, v) in P_VECTORS.iter().enumerate() {
            for k in [i % 26, (i * 7 + 3) % 26] {
                b[v[k] as usize] ^= 0x3C;
                fl[v[k] as usize] = true;
            }
        }
        // P alone, erasures known: every codeword has exactly two.
        iterate(
            &mut b,
            &mut fl,
            Strategy::ErasuresOnly,
            Plan { p: true, q: false },
        );
        assert_eq!(b, orig);
        assert!(!fl.contains(&true));
    }

    #[test]
    fn two_erasures_in_every_q_codeword() {
        let orig = random_sector(&mut Rng::new(13), Mode::Mode1, 7);
        let mut b = orig;
        let mut fl = [false; SECTOR_SIZE];
        for (i, v) in Q_VECTORS.iter().enumerate() {
            for k in [i % 45, (i % 45 + 1 + i % 40) % 45] {
                b[v[k] as usize] ^= 0x81;
                fl[v[k] as usize] = true;
            }
        }
        iterate(
            &mut b,
            &mut fl,
            Strategy::ErasuresOnly,
            Plan { p: false, q: true },
        );
        assert_eq!(b, orig);
    }
}
