// SPDX-License-Identifier: GPL-3.0-or-later
//! HFS and HFS+ (HFSX) volumes on disks: Mac disks, Time Machine and
//! external drives formatted on a Mac before APFS.
//!
//! The reading is `drivesalvage_discfs::hfs`, the reader used for Mac CDs,
//! which already handles damaged volumes (alternate volume header, lost
//! B-tree nodes, catalog rebuilt by a leaf scan), Apple partition maps and
//! HFS wrappers. This module only recognises the volume at the start of a
//! partition, assesses every file against the mapfile and turns the result
//! into an [`FsReport`]. See `docs/diskfs/hfs.md`.
//!
//! Deleted files are not searched for (HFS+ removes catalog records and
//! rebalances the B-tree; what is left is for carving).
//!
//! Provenance: original glue code over `drivesalvage_discfs::hfs` (written
//! from Apple TN1150 and Inside Macintosh, see that module).

use std::io::{Read, Seek};

use drivesalvage_discfs::report::assess;
use drivesalvage_discfs::{hfs, DiscImage, Issue, Severity, Summary};

use crate::{empty_report, FsKind, FsOptions, FsReport};

fn be16(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([b[o], b[o + 1]])
}

fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes(b[o..o + 4].try_into().unwrap())
}

/// The kind of volume whose header is at byte 1024, or behind an Apple
/// partition map at byte 0.
pub fn kind<R: Read + Seek>(img: &mut DiscImage<R>) -> Option<FsKind> {
    header_kind(img, 1024).or_else(|| apm_kind(img))
}

/// The kind of volume whose alternate header (1024 bytes before the end of
/// `img`) is valid while byte 1024 holds none: the start of the volume was
/// overwritten. Only for a region known to be one volume (a partition, or an
/// image with no partition table): on a whole disk the last partition's
/// alternate header can sit there too.
pub fn alternate_kind<R: Read + Seek>(img: &mut DiscImage<R>) -> Option<FsKind> {
    let size = img.size();
    if size < 3 * 1024 || header_kind(img, 1024).is_some() {
        return None;
    }
    header_kind(img, size - 1024)
}

/// The kind of volume whose header (or HFS master directory block) is at
/// byte `at`.
fn header_kind<R: Read + Seek>(img: &mut DiscImage<R>, at: u64) -> Option<FsKind> {
    if let Ok(b) = img.read_meta(at, 512) {
        match &b[0..2] {
            // HFS+ version 4, HFSX version 5; a power-of-two block size.
            b"H+" | b"HX" => {
                let v = be16(&b, 2);
                let bs = be32(&b, 40);
                if matches!(v, 4 | 5) && bs >= 512 && bs.is_power_of_two() && be32(&b, 44) > 0 {
                    return Some(FsKind::HfsPlus);
                }
            }
            // HFS master directory block: allocation block size a multiple
            // of 512, some blocks. An embedded HFS+ volume is read as HFS+.
            b"BD" => {
                let al = be32(&b, 20);
                if al >= 512 && al.is_multiple_of(512) && be16(&b, 18) > 0 {
                    return Some(if &b[124..126] == b"H+" {
                        FsKind::HfsPlus
                    } else {
                        FsKind::Hfs
                    });
                }
            }
            _ => {}
        }
    }
    None
}

/// The kind of volume behind an Apple partition map at byte 0.
fn apm_kind<R: Read + Seek>(img: &mut DiscImage<R>) -> Option<FsKind> {
    // A whole Mac disk: Driver Descriptor Record and a partition map entry
    // in the next block (512 bytes on disks; 2048 on CDs and on the disk
    // images macOS makes, `sbBlkSize`).
    let b0 = img.read_meta(0, 512).ok()?;
    let unit = u64::from(be16(&b0, 2));
    let pm_at =
        |img: &mut DiscImage<R>, at: u64| img.read_meta(at, 512).is_ok_and(|b| &b[0..2] == b"PM");
    if &b0[0..2] == b"ER"
        && (pm_at(img, 512)
            || (unit > 512 && unit <= 4096 && unit.is_power_of_two() && pm_at(img, unit)))
    {
        let v = hfs::read(img)?;
        if v.info.kind == "apm" {
            return None;
        }
        return Some(if v.plus { FsKind::HfsPlus } else { FsKind::Hfs });
    }
    None
}

/// Whether byte 0 of `img` starts an HFS or HFS+ volume (or a disk with an
/// Apple partition map holding one).
pub fn probe<R: Read + Seek>(img: &mut DiscImage<R>) -> bool {
    kind(img).is_some()
}

/// Read the volume.
pub fn analyze<R: Read + Seek>(img: &mut DiscImage<R>, opts: FsOptions) -> FsReport {
    let Some(v) = hfs::read(img) else {
        return empty_report(
            FsKind::HfsPlus,
            vec![Issue::new(
                Severity::Error,
                "hfs",
                None,
                "no HFS or HFS+ volume header",
            )],
        );
    };
    let kind = if v.plus { FsKind::HfsPlus } else { FsKind::Hfs };
    let mut rep = empty_report(kind, v.issues);
    let i = &v.info;
    rep.label = i.volume_name.clone();
    rep.size_bytes = i.total_blocks * i.block_size;
    rep.cluster_bytes = i.block_size;
    let d = &mut rep.details;
    d.insert("format".into(), i.kind.clone());
    d.insert("volume_header".into(), i.header.clone());
    d.insert(
        "blocks".into(),
        format!(
            "{} of {} bytes, {} free",
            i.total_blocks, i.block_size, i.free_blocks
        ),
    );
    d.insert(
        "files_and_folders".into(),
        format!(
            "{} files, {} folders (volume header)",
            i.file_count, i.folder_count
        ),
    );
    if let Some(n) = i.catalog_node_size {
        d.insert("catalog_node_size".into(), n.to_string());
    }
    d.insert("journaled".into(), i.journaled.to_string());
    d.insert("case_sensitive".into(), i.case_sensitive.to_string());
    if let Some(c) = &i.created {
        d.insert("created".into(), c.clone());
    }
    if let Some(m) = &i.modified {
        d.insert("modified".into(), m.clone());
    }
    if i.volume_offset != 0 {
        d.insert("volume_offset".into(), i.volume_offset.to_string());
    }
    if !i.partitions.is_empty() {
        d.insert(
            "apple_partition_map".into(),
            format!("{} entries", i.partitions.len()),
        );
    }
    if i.reconstructed {
        d.insert(
            "catalog".into(),
            "rebuilt by scanning for leaf nodes".into(),
        );
    }
    if !i.hidden.is_empty() {
        d.insert("hidden".into(), i.hidden.join(", "));
    }
    if i.journaled {
        rep.issues.push(Issue::new(
            Severity::Info,
            "hfs",
            None,
            "the volume is journaled; the journal is not replayed, so changes after the last checkpoint may be missing",
        ));
    }
    if opts.deleted {
        rep.issues.push(Issue::new(
            Severity::Info,
            "hfs",
            None,
            "deleted files are not searched for on HFS/HFS+ (their catalog records are removed); carving the free space may still find their contents",
        ));
    }
    let mut entries = v.tree.unwrap_or_default();
    for e in &mut entries {
        assess(e, img);
    }
    rep.issues.sort_by_key(|a| std::cmp::Reverse(a.severity));
    rep.summary = Summary::of(&entries);
    rep.entries = entries;
    rep
}
