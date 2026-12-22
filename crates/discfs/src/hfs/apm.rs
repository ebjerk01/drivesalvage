// SPDX-License-Identifier: GPL-3.0-or-later
//! Apple partition map.
//!
//! Provenance: original code, written from Inside Macintosh: Devices (Apple,
//! 1994), chapter 3 "SCSI Manager", "Disk partitioning": the Driver Descriptor
//! Record in block 0 (`sbSig` 'ER', `sbBlkSize`, `sbBlkCount`) and the
//! partition map entries in blocks 1.. (`pmSig` 'PM', `pmMapBlkCnt`,
//! `pmPyPartStart`, `pmPartBlkCnt`, `pmPartName`, `pmParType`). No
//! implementation source code was read.
//!
//! Optical discs use 512-byte map blocks (`xorriso -hfsplus` and Apple's own
//! CDs) or 2048-byte ones; the block size the entries are found at is the unit
//! of their start and length fields. The caller checks the HFS signature and
//! retries with the other unit when it is not where the first one says.

use std::io::{Read, Seek};

use serde::Serialize;

use super::be16;
use crate::bytes::{be32, slice};
use crate::image::{DiscImage, ReadError, SECTOR};
use crate::report::{Issue, Severity};

/// Most partition map entries read.
const MAX_ENTRIES: u32 = 256;

/// One entry of an Apple partition map.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ApmEntry {
    /// Map block number (1-based).
    pub index: u32,
    /// Partition name (`pmPartName`).
    pub name: String,
    /// Partition type (`pmParType`), e.g. `Apple_HFS`.
    #[serde(rename = "type")]
    pub part_type: String,
    /// First block (`pmPyPartStart`), in map blocks.
    pub start_block: u64,
    /// Blocks (`pmPartBlkCnt`).
    pub block_count: u64,
    /// Disc byte position of the partition.
    pub offset: u64,
    /// Bytes.
    pub length: u64,
}

impl ApmEntry {
    /// Whether the type names an HFS or HFS+ volume.
    pub fn is_hfs(&self) -> bool {
        self.part_type.eq_ignore_ascii_case("Apple_HFS")
            || self.part_type.eq_ignore_ascii_case("Apple_HFSX")
    }
}

/// A parsed map.
#[derive(Debug, Clone, Default)]
pub(super) struct Apm {
    /// Bytes per map block (where the entries were found).
    pub unit: u64,
    /// Entries, in map order.
    pub entries: Vec<ApmEntry>,
}

impl Apm {
    /// Recompute the byte positions with another unit.
    pub fn set_unit(&mut self, unit: u64) {
        self.unit = unit;
        for e in &mut self.entries {
            e.offset = e.start_block.saturating_mul(unit);
            e.length = e.block_count.saturating_mul(unit);
        }
    }
}

fn cstr(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    super::macroman::decode(&b[..end])
}

/// One entry, if the block holds one.
fn entry(b: &[u8], index: u32, unit: u64) -> Option<(ApmEntry, u32)> {
    if be16(b, 0)? != 0x504D {
        return None;
    }
    let map_blocks = be32(b, 4)?;
    let start = u64::from(be32(b, 8)?);
    let count = u64::from(be32(b, 12)?);
    Some((
        ApmEntry {
            index,
            name: cstr(slice(b, 16, 32)?),
            part_type: cstr(slice(b, 48, 32)?),
            start_block: start,
            block_count: count,
            offset: start.saturating_mul(unit),
            length: count.saturating_mul(unit),
        },
        map_blocks,
    ))
}

/// Read the map whose Driver Descriptor Record is `ddr` (block 0). `None` when
/// no partition map entry follows it.
pub(super) fn read<R: Read + Seek>(
    img: &mut DiscImage<R>,
    ddr: &[u8],
    issues: &mut Vec<Issue>,
) -> Option<Apm> {
    if be16(ddr, 0)? != 0x4552 {
        return None;
    }
    let ddr_bs = u32::from(be16(ddr, 2)?);
    let mut units = Vec::new();
    if matches!(ddr_bs, 512 | 1024 | 2048 | 4096) {
        units.push(u64::from(ddr_bs));
    }
    for u in [512, SECTOR] {
        if !units.contains(&u) {
            units.push(u);
        }
    }
    for unit in units {
        let Ok(b) = img.read_meta(unit, 512) else {
            continue;
        };
        let Some((first, n)) = entry(&b, 1, unit) else {
            continue;
        };
        let n = n.clamp(1, MAX_ENTRIES);
        let mut apm = Apm {
            unit,
            entries: vec![first],
        };
        for i in 2..=n {
            let pos = u64::from(i) * unit;
            match img.read_meta(pos, 512) {
                Ok(b) => match entry(&b, i, unit) {
                    Some((e, _)) => apm.entries.push(e),
                    None => {
                        issues.push(Issue::new(
                            Severity::Warning,
                            super::AREA,
                            Some(pos / SECTOR),
                            format!("Apple partition map: entry {i} of {n} has no 'PM' signature"),
                        ));
                        break;
                    }
                },
                Err(e) => {
                    issues.push(Issue::new(
                        if matches!(e, ReadError::Bad(_)) {
                            Severity::Error
                        } else {
                            Severity::Warning
                        },
                        super::AREA,
                        Some(pos / SECTOR),
                        format!("Apple partition map entry {i}: {e}"),
                    ));
                }
            }
        }
        return Some(apm);
    }
    None
}
