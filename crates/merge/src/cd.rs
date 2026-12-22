// SPDX-License-Identifier: GPL-3.0-or-later
//! [`SectorCheck`] for raw 2352-byte CD-ROM sectors, backed by `drivesalvage-cdsector`
//! (ECMA-130 EDC and RSPC P/Q).
//!
//! - `check`: [`CheckResult::Valid`] only when every check the sector's mode has
//!   passes (sync, EDC *and* a clean P/Q syndrome for Mode 1 and Form 1) **and** the
//!   header address matches the LBA the sample was read at. A drive that returns a
//!   neighbouring sector after a bad seek is then caught, not merged in. Sectors
//!   without a check (audio, Mode 2 formless, Form 2 without EDC) are
//!   [`CheckResult::Unknown`].
//! - `repair`: runs [`drivesalvage_cdsector::repair`] with the erasures as a C2 map.
//!   The merge engine re-checks every claimed repair, including the address.
//!
//! Limits: the Form 1 and Form 2 header is not protected by EDC or ECC, so a Form
//! 1/2 sector whose header address byte is damaged never checks `Valid` with the
//! address check on (it ends as BestGuess); [`CdCheck::without_address_check`]
//! accepts it, at the cost of not catching misplaced sectors. Scrambled input must be
//! descrambled first.
//!
//! Provenance: original code over `drivesalvage-cdsector` (ECMA-130 clause 14
//! EDC and Annex A RSPC; see that crate).

use drivesalvage_cdsector::{analyze, repair, C2Map, Integrity, RepairOutcome, SECTOR_SIZE};

use crate::check::{CheckResult, RepairResult, SectorCheck};

/// CD-ROM sector checker. See the module docs.
#[derive(Debug, Clone, Copy)]
pub struct CdCheck {
    check_address: bool,
}

impl Default for CdCheck {
    fn default() -> Self {
        CdCheck::new()
    }
}

impl CdCheck {
    /// A checker that also requires the header address to match the LBA.
    pub fn new() -> Self {
        CdCheck {
            check_address: true,
        }
    }

    /// A checker that ignores the header address.
    pub fn without_address_check() -> Self {
        CdCheck {
            check_address: false,
        }
    }

    fn address_ok(&self, lba: i64, raw: &[u8; SECTOR_SIZE]) -> bool {
        if !self.check_address {
            return true;
        }
        match analyze(raw).msf {
            Some(msf) => i64::from(msf.to_lba()) == lba,
            None => false,
        }
    }
}

impl SectorCheck for CdCheck {
    fn check(&self, lba: i64, data: &[u8]) -> CheckResult {
        let Ok(raw) = <&[u8; SECTOR_SIZE]>::try_from(data) else {
            return CheckResult::Unknown;
        };
        match analyze(raw).integrity {
            Integrity::Verified if self.address_ok(lba, raw) => CheckResult::Valid,
            Integrity::Verified | Integrity::Damaged => CheckResult::Invalid,
            Integrity::Unprotected => CheckResult::Unknown,
        }
    }

    fn repair(&self, _lba: i64, data: &mut [u8], erasures: &[bool]) -> RepairResult {
        let Ok(raw) = <&mut [u8; SECTOR_SIZE]>::try_from(data) else {
            return RepairResult::Unsupported;
        };
        let mut map = C2Map::new();
        for (pos, _) in erasures
            .iter()
            .take(SECTOR_SIZE)
            .enumerate()
            .filter(|(_, &e)| e)
        {
            map.set(pos);
        }
        let c2 = (!map.is_empty()).then_some(&map);
        match repair(raw, c2) {
            RepairOutcome::Clean | RepairOutcome::Repaired { .. } => RepairResult::Repaired,
            RepairOutcome::Unrepairable { .. } => RepairResult::Failed,
            RepairOutcome::Unverifiable { .. } => RepairResult::Unsupported,
        }
    }
}
