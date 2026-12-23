// SPDX-License-Identifier: GPL-3.0-or-later
//! Damage-aware readers for disk file systems and partition tables.
//!
//! A rescued disk image (from `drivesalvage image`, possibly with holes) and
//! its GNU ddrescue mapfile go in; out come the partitions ([`partition`]),
//! and for each volume every file with its extents and whether each byte was
//! rescued, plus the deleted files the file system still has records of. The
//! entries use the same types as the optical reader (`drivesalvage-discfs`),
//! so its extraction ([`drivesalvage_discfs::extract_entries`]) and reports
//! work unchanged.
//!
//! Layout: one module per file system ([`fat`], [`exfat`], [`ntfs`], [`ext`],
//! [`btrfs`], [`xfs`], [`hfs`], [`apfs`]),
//! each with `probe` and `analyze` of the signatures below; [`analyze_volume`]
//! tries them in turn. A [`drivesalvage_discfs::DiscImage`] is byte-addressed:
//! give it the partition's byte offset in the image as `offset`, so every
//! module reads its volume from byte 0.
//!
//! Provenance: original code (the shared report types and the dispatch). Each
//! module cites the public specification it implements.
//!
//! # Safety
//!
//! Read-only: the image is only read (`Read + Seek`). Metadata is used only
//! from bytes the mapfile marks as rescued (`DiscImage::read_meta`); parsing
//! is bounds-checked and must not panic on garbage (fuzz tests per module).

pub mod apfs;
pub mod btrfs;
pub mod erofs;
pub mod exfat;
pub mod ext;
pub mod f2fs;
pub mod fat;
pub mod hfs;
pub mod lzo;
pub mod ntfs;
pub mod partition;
pub mod xfs;
pub mod zfs;

use std::collections::BTreeMap;
use std::io::{Read, Seek};

use drivesalvage_discfs::{DiscImage, Entry, Issue, Summary};
use serde::Serialize;

/// Which file system a volume holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FsKind {
    /// FAT12.
    Fat12,
    /// FAT16.
    Fat16,
    /// FAT32.
    Fat32,
    /// exFAT.
    ExFat,
    /// NTFS.
    Ntfs,
    /// ext2.
    Ext2,
    /// ext3.
    Ext3,
    /// ext4.
    Ext4,
    /// F2FS (Android userdata).
    F2fs,
    /// EROFS (Android system images).
    Erofs,
    /// A ZFS pool member (read with `drivesalvage zfs`).
    Zfs,
    /// btrfs.
    Btrfs,
    /// XFS.
    Xfs,
    /// HFS (Mac OS Standard).
    Hfs,
    /// HFS+ or HFSX (Mac OS Extended).
    HfsPlus,
    /// APFS.
    Apfs,
}

impl FsKind {
    /// Human name.
    pub fn name(self) -> &'static str {
        match self {
            FsKind::Fat12 => "FAT12",
            FsKind::Fat16 => "FAT16",
            FsKind::Fat32 => "FAT32",
            FsKind::ExFat => "exFAT",
            FsKind::Ntfs => "NTFS",
            FsKind::Ext2 => "ext2",
            FsKind::Ext3 => "ext3",
            FsKind::Ext4 => "ext4",
            FsKind::F2fs => "F2FS",
            FsKind::Erofs => "EROFS",
            FsKind::Zfs => "ZFS",
            FsKind::Btrfs => "btrfs",
            FsKind::Xfs => "XFS",
            FsKind::Hfs => "HFS",
            FsKind::HfsPlus => "HFS+",
            FsKind::Apfs => "APFS",
        }
    }
}

/// What to read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FsOptions {
    /// Also list deleted files and directories (into [`FsReport::deleted`]).
    pub deleted: bool,
}

/// One volume, read.
#[derive(Debug, Clone, Serialize)]
pub struct FsReport {
    /// The file system.
    pub kind: FsKind,
    /// Volume label, when recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Volume serial or UUID, when recorded, as the file system shows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Volume size in bytes, as the file system records it.
    pub size_bytes: u64,
    /// Allocation unit (cluster/block) in bytes.
    pub cluster_bytes: u64,
    /// Further facts worth showing (name -> value), file system specific.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub details: BTreeMap<String, String>,
    /// Totals over [`FsReport::entries`].
    pub summary: Summary,
    /// Files and directories, in tree order (paths from the volume root).
    pub entries: Vec<Entry>,
    /// Deleted files and directories (with [`Entry::deleted`] set), when
    /// [`FsOptions::deleted`] was asked for.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub deleted: Vec<Entry>,
    /// Problems, worst first.
    pub issues: Vec<Issue>,
}

/// Read the volume that starts at byte 0 of `img` with whichever file system
/// recognises it; `None` when none does.
pub fn analyze_volume<R: Read + Seek>(img: &mut DiscImage<R>, opts: FsOptions) -> Option<FsReport> {
    if fat::probe(img) {
        return Some(fat::analyze(img, opts));
    }
    if exfat::probe(img) {
        return Some(exfat::analyze(img, opts));
    }
    if ntfs::probe(img) {
        return Some(ntfs::analyze(img, opts));
    }
    if ext::probe(img) {
        return Some(ext::analyze(img, opts));
    }
    if f2fs::probe(img) {
        return Some(f2fs::analyze(img, opts));
    }
    if erofs::probe(img) {
        return Some(erofs::analyze(img, opts));
    }
    if zfs::probe(img) {
        return Some(zfs::analyze(img, opts));
    }
    if btrfs::probe(img) {
        return Some(btrfs::analyze(img, opts));
    }
    if xfs::probe(img) {
        return Some(xfs::analyze(img, opts));
    }
    if hfs::probe(img) {
        return Some(hfs::analyze(img, opts));
    }
    if apfs::probe(img) {
        return Some(apfs::analyze(img, opts));
    }
    None
}

/// Make an entry from [`analyze_volume`] ready for the generic extraction
/// (`drivesalvage_discfs::extract_entries`): EROFS compressed files are
/// decompressed into [`Entry::synthetic`] here, one at a time, rather than
/// while listing. Other entries are left as they are.
pub fn prepare_entry<R: Read + Seek>(img: &mut DiscImage<R>, e: &mut Entry) -> Result<(), String> {
    if e.source == drivesalvage_discfs::Source::Erofs {
        return erofs::materialize(img, e);
    }
    Ok(())
}

/// The file system at byte 0 of `img`, without reading the whole volume.
pub fn probe_volume<R: Read + Seek>(img: &mut DiscImage<R>) -> Option<FsKind> {
    if fat::probe(img) {
        return fat::kind(img);
    }
    if exfat::probe(img) {
        return Some(FsKind::ExFat);
    }
    if ntfs::probe(img) {
        return Some(FsKind::Ntfs);
    }
    if ext::probe(img) {
        return ext::kind(img);
    }
    if f2fs::probe(img) {
        return Some(FsKind::F2fs);
    }
    if erofs::probe(img) {
        return Some(FsKind::Erofs);
    }
    if zfs::probe(img) {
        return Some(FsKind::Zfs);
    }
    if btrfs::probe(img) {
        return Some(FsKind::Btrfs);
    }
    if xfs::probe(img) {
        return Some(FsKind::Xfs);
    }
    if let Some(k) = hfs::kind(img) {
        return Some(k);
    }
    if apfs::probe(img) {
        return Some(FsKind::Apfs);
    }
    None
}

/// An empty report (for stubs and unreadable volumes).
pub fn empty_report(kind: FsKind, issues: Vec<Issue>) -> FsReport {
    FsReport {
        kind,
        label: None,
        id: None,
        size_bytes: 0,
        cluster_bytes: 0,
        details: BTreeMap::new(),
        summary: Summary::default(),
        entries: Vec::new(),
        deleted: Vec::new(),
        issues,
    }
}
