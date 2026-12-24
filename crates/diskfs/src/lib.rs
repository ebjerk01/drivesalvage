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
///
/// A volume whose primary structure (boot sector, superblock, volume header)
/// is valid wins over one recognised only by a backup copy: when a disk is
/// reformatted, the new file system's start overwrites the old one's start,
/// but backups of the old one (an ext backup superblock at 128 MiB, a FAT32
/// backup boot sector) often survive inside the new volume.
pub fn analyze_volume<R: Read + Seek>(img: &mut DiscImage<R>, opts: FsOptions) -> Option<FsReport> {
    let kind = probe_volume(img).or_else(|| hfs::alternate_kind(img))?;
    Some(match kind {
        FsKind::Fat12 | FsKind::Fat16 | FsKind::Fat32 => fat::analyze(img, opts),
        FsKind::ExFat => exfat::analyze(img, opts),
        FsKind::Ntfs => ntfs::analyze(img, opts),
        FsKind::Ext2 | FsKind::Ext3 | FsKind::Ext4 => ext::analyze(img, opts),
        FsKind::F2fs => f2fs::analyze(img, opts),
        FsKind::Erofs => erofs::analyze(img, opts),
        FsKind::Zfs => zfs::analyze(img, opts),
        FsKind::Btrfs => btrfs::analyze(img, opts),
        FsKind::Xfs => xfs::analyze(img, opts),
        FsKind::Hfs | FsKind::HfsPlus => hfs::analyze(img, opts),
        FsKind::Apfs => apfs::analyze(img, opts),
    })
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
/// Primary structures first, then backups (see [`analyze_volume`]).
pub fn probe_volume<R: Read + Seek>(img: &mut DiscImage<R>) -> Option<FsKind> {
    if let Some(k) = probe_primary(img) {
        return Some(k);
    }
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
    if btrfs::probe(img) {
        return Some(FsKind::Btrfs);
    }
    if xfs::probe(img) {
        return Some(FsKind::Xfs);
    }
    None
}

/// The file system whose primary structure is at its place, in the order
/// the readers have always been tried.
fn probe_primary<R: Read + Seek>(img: &mut DiscImage<R>) -> Option<FsKind> {
    if fat::probe_primary(img) {
        return fat::kind(img);
    }
    if exfat::probe_primary(img) {
        return Some(FsKind::ExFat);
    }
    if ntfs::probe_primary(img) {
        return Some(FsKind::Ntfs);
    }
    if ext::probe_primary(img) {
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
    if btrfs::probe_primary(img) {
        return Some(FsKind::Btrfs);
    }
    if xfs::probe_primary(img) {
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
