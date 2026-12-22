// SPDX-License-Identifier: GPL-3.0-or-later
//! Raw CD images (2352-byte sectors) of a backup: how many sectors inside
//! given LBA ranges (the sessions of a multi-session CD) are unrecovered.
//!
//! Files in CD-ROM XA Mode 2 Form 2 sectors (Video CD, Picture CD, CD-i) are
//! listed and extracted by the CLI library itself (`disc files|extract
//! IMAGE --raw --first-lba N`, docs/DISCFS.md); nothing here reads sectors.
//!
//! Provenance: original code over the GNU ddrescue mapfile format (manual
//! chapter 8, through `drivesalvage-image`).

use std::path::Path;

use drivesalvage_image::mapfile::{BlockStatus, Mapfile};

use crate::Result;

const RAW: u64 = 2352;

/// Unrecovered sectors of a raw image (byte 0 = `first_lba`, 2352-byte
/// sectors) inside `ranges` of LBAs, from its mapfile.
pub fn unrecovered_in(map: &Path, first_lba: i64, ranges: &[(i64, i64)]) -> Result<u64> {
    let m = Mapfile::load(map).map_err(|e| format!("{}: {e}", map.display()))?;
    let mut n = 0u64;
    for b in m
        .blocks
        .iter()
        .filter(|b| b.status != BlockStatus::Finished)
    {
        let lo = first_lba + (b.pos / RAW) as i64;
        let hi = first_lba + b.end().div_ceil(RAW) as i64;
        for &(a, z) in ranges {
            n += (hi.min(z) - lo.max(a)).max(0) as u64;
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_sectors_inside_the_ranges_count() {
        let dir = std::env::temp_dir().join(format!("ds-ui-xa-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let map = dir.join("a.img.map");
        // Sectors 0..10 good, 10..20 bad, 20..40 untried, 40..50 good.
        let r = RAW;
        std::fs::write(
            &map,
            format!(
                "0x0 ?\n0x0 0x{:x} +\n0x{:x} 0x{:x} -\n0x{:x} 0x{:x} ?\n0x{:x} 0x{:x} +\n",
                10 * r,
                10 * r,
                10 * r,
                20 * r,
                20 * r,
                40 * r,
                10 * r
            ),
        )
        .unwrap();
        assert_eq!(unrecovered_in(&map, 0, &[(0, 50)]).unwrap(), 30);
        assert_eq!(unrecovered_in(&map, 0, &[(0, 15), (35, 50)]).unwrap(), 10);
        // Byte 0 is LBA 100.
        assert_eq!(unrecovered_in(&map, 100, &[(110, 120)]).unwrap(), 10);
        assert!(unrecovered_in(&dir.join("none.map"), 0, &[(0, 1)]).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
