// SPDX-License-Identifier: GPL-3.0-or-later
//! [`SectorCheck`] for cooked 2048-byte reads (MMC READ (10) / READ (12)).
//!
//! A drive returns cooked user data only after its own error correction has
//! succeeded: ECMA-130 CIRC plus the sector EDC/ECC for CD-ROM, the ECMA-267 ECC
//! block and per-sector EDC for DVD, the LDC/BIS codes for BD. When correction
//! fails the command ends with CHECK CONDITION (MEDIUM ERROR) and the reader
//! records a failed sample, not data. So every data sample of the right length is
//! [`CheckResult::Valid`]: the check is the drive's, not ours. There is no repair.
//!
//! Limits:
//! - This trusts the drive. A drive whose Read/Write Error Recovery mode page
//!   (MMC-6 7.3) has RC (read continuous) set may return erroneous or fabricated
//!   data with GOOD status; the reader checks page 01h and refuses cooked reads
//!   then. The TB bit is harmless: data transferred before CHECK CONDITION is
//!   discarded.
//! - Two Valid samples of one LBA that differ are not detected here; the merge
//!   engine keeps the first.
//!
//! # Provenance
//!
//! Our own design, from MMC-6 (T10/1836-D r2g) 6.14 / 6.15 (READ (10)/(12)) and
//! 7.3 (error recovery page).

use crate::check::{CheckResult, RepairResult, SectorCheck};

/// Bytes of a cooked sector.
pub const COOKED_SECTOR: usize = 2048;

/// Checker for cooked 2048-byte reads. See the module docs.
#[derive(Debug, Clone, Copy, Default)]
pub struct CookedCheck;

impl SectorCheck for CookedCheck {
    fn check(&self, _lba: i64, data: &[u8]) -> CheckResult {
        if data.len() == COOKED_SECTOR {
            CheckResult::Valid
        } else {
            CheckResult::Unknown
        }
    }

    fn repair(&self, _lba: i64, _data: &mut [u8], _erasures: &[bool]) -> RepairResult {
        RepairResult::Unsupported
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge::{MergeConfig, Merger, SectorStatus};
    use crate::sample::{ReadSample, SourceId};

    #[test]
    fn any_cooked_data_is_valid_and_failures_are_no_data() {
        let m = Merger::new(COOKED_SECTOR, CookedCheck, MergeConfig::default());
        let src = SourceId::new("drive", 0, "read10");
        let fail = ReadSample::failed(7, 1, src.clone(), Some((3, 0x11, 0)));
        let r = m.merge_sector(7, std::slice::from_ref(&fail));
        assert_eq!(r.status, SectorStatus::NoData);
        let ok = ReadSample::data(7, 2, src, vec![0x5a; COOKED_SECTOR], None);
        let r = m.merge_sector(7, &[fail, ok]);
        assert_eq!(r.status, SectorStatus::Verified);
        assert_eq!(r.data.as_deref(), Some(&[0x5a; COOKED_SECTOR][..]));
        assert_eq!(CookedCheck.check(0, &[0; 2352]), CheckResult::Unknown);
    }
}
