// SPDX-License-Identifier: GPL-3.0-or-later
//! The sector verifier interface the merge engine relies on.
//!
//! The merge engine never decides on its own that a sector is correct. Only a
//! [`SectorCheck`] returning [`CheckResult::Valid`] can promote a sector to
//! Verified, Repaired or Searched. For CD data sectors the intended implementation
//! is the ECMA-130 EDC check plus the P/Q (RSPC) erasure decoder; for 2048-byte
//! cooked reads or audio there may be no check at all ([`NoCheck`]).
//!
//! Provenance: original code; an interface of our own design.

/// Verdict of [`SectorCheck::check`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CheckResult {
    /// The sector carries an integrity code and it matches.
    Valid,
    /// The sector carries an integrity code and it does not match.
    Invalid,
    /// The sector cannot be checked (no code, unknown mode, audio, ...).
    Unknown,
}

/// Verdict of [`SectorCheck::repair`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RepairResult {
    /// `data` was changed and the checker believes it is now correct. The merge
    /// engine re-runs [`SectorCheck::check`] and accepts only `Valid`.
    Repaired,
    /// Repair was attempted and failed; `data` may have been changed.
    Failed,
    /// This checker cannot repair this sector.
    Unsupported,
}

/// Integrity check and erasure-aware repair for one sector.
///
/// Implementations must be deterministic and must not keep state between calls.
pub trait SectorCheck {
    /// Checks `data` (one sector, the store's sector size) read at `lba`.
    fn check(&self, lba: i64, data: &[u8]) -> CheckResult;

    /// Tries to correct `data` in place. `erasures` has one entry per byte of `data`;
    /// `true` marks a byte believed wrong (from C2 pointers or the vote).
    fn repair(&self, lba: i64, data: &mut [u8], erasures: &[bool]) -> RepairResult;
}

/// A checker that knows nothing: every sector is [`CheckResult::Unknown`] and repair
/// is [`RepairResult::Unsupported`]. With it the merge engine can only produce
/// BestGuess and NoData.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoCheck;

impl SectorCheck for NoCheck {
    fn check(&self, _lba: i64, _data: &[u8]) -> CheckResult {
        CheckResult::Unknown
    }

    fn repair(&self, _lba: i64, _data: &mut [u8], _erasures: &[bool]) -> RepairResult {
        RepairResult::Unsupported
    }
}

impl<T: SectorCheck + ?Sized> SectorCheck for &T {
    fn check(&self, lba: i64, data: &[u8]) -> CheckResult {
        (**self).check(lba, data)
    }

    fn repair(&self, lba: i64, data: &mut [u8], erasures: &[bool]) -> RepairResult {
        (**self).repair(lba, data, erasures)
    }
}

impl<T: SectorCheck + ?Sized> SectorCheck for Box<T> {
    fn check(&self, lba: i64, data: &[u8]) -> CheckResult {
        (**self).check(lba, data)
    }

    fn repair(&self, lba: i64, data: &mut [u8], erasures: &[bool]) -> RepairResult {
        (**self).repair(lba, data, erasures)
    }
}
