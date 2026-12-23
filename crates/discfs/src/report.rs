// SPDX-License-Identifier: GPL-3.0-or-later
//! The impact report: every file with its extents and whether its data was
//! rescued, plus problems found in the file system metadata.
//!
//! Provenance: original code.

use std::io::{Read, Seek};

use serde::Serialize;

use crate::image::{BadRanges, ByteRange, DiscImage, SECTOR};

/// Which file system view an entry comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// UDF (ECMA-167 / OSTA UDF).
    Udf,
    /// ISO 9660 primary volume descriptor, plain names.
    Iso9660,
    /// ISO 9660 primary tree with Rock Ridge names.
    RockRidge,
    /// Joliet supplementary volume descriptor.
    Joliet,
    /// Apple HFS (Inside Macintosh: Files).
    Hfs,
    /// Apple HFS Plus (TN1150).
    HfsPlus,
    /// FAT12, FAT16 or FAT32 (disks, memory cards, USB sticks).
    Fat,
    /// exFAT.
    ExFat,
    /// NTFS.
    Ntfs,
    /// ext2, ext3 or ext4.
    Ext,
    /// F2FS.
    F2fs,
    /// EROFS.
    Erofs,
    /// btrfs.
    Btrfs,
    /// XFS.
    Xfs,
    /// APFS.
    Apfs,
}

impl Source {
    /// Human name.
    pub fn name(self) -> &'static str {
        match self {
            Source::Udf => "UDF",
            Source::Iso9660 => "ISO 9660",
            Source::RockRidge => "ISO 9660 + Rock Ridge",
            Source::Joliet => "ISO 9660 Joliet",
            Source::Hfs => "HFS",
            Source::HfsPlus => "HFS+",
            Source::Fat => "FAT",
            Source::ExFat => "exFAT",
            Source::Ntfs => "NTFS",
            Source::Ext => "ext2/3/4",
            Source::F2fs => "F2FS",
            Source::Erofs => "EROFS",
            Source::Btrfs => "btrfs",
            Source::Xfs => "XFS",
            Source::Apfs => "APFS",
        }
    }
}

/// How likely the data of a deleted entry is still the original.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Recovery {
    /// Every cluster/block of the file is still unallocated and the file
    /// system's record of it is complete: the data is very likely intact.
    Good,
    /// Some of its space has been reused, or its record is incomplete (only the
    /// first cluster known, for example): part of the data may be wrong.
    Partial,
    /// Its space has been reused or cannot be located: the data is most likely
    /// gone, only the name and size remain.
    Poor,
}

/// What an entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    /// A regular file.
    File,
    /// A directory.
    Directory,
    /// A symbolic link (not extracted).
    Symlink,
    /// A device, FIFO, socket or other special file (not extracted).
    Other,
    /// Not a file: a piece of directory that could not be read, so the names
    /// recorded there are lost.
    Lost,
}

/// How an extent's bytes are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtentKind {
    /// Recorded in sectors on the disc.
    Data,
    /// Not recorded; reads as zeros (UDF extent types 1 and 2, ECMA-167 4/14.14.1.1).
    Sparse,
    /// Embedded in the file's ICB (UDF, ECMA-167 4/14.6.8 allocation type 3).
    Embedded,
    /// Not on the disc: bytes the reader generated (an AppleDouble header in
    /// front of an HFS resource fork, for example). They are taken from
    /// [`Entry::synthetic`] at the same file offset, and are never damaged.
    Synthetic,
}

/// A run of a file's bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Extent {
    /// Offset of the run within the file.
    pub file_offset: u64,
    /// Bytes of the file in the run.
    pub length: u64,
    /// How the bytes are stored.
    pub kind: ExtentKind,
    /// Disc byte position of the first byte (absent for sparse runs).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disc_offset: Option<u64>,
    /// First 2048-byte sector (absent for sparse runs).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_sector: Option<u64>,
    /// Sectors touched (0 for sparse runs).
    pub sectors: u64,
}

impl Extent {
    fn located(file_offset: u64, disc_offset: u64, length: u64, kind: ExtentKind) -> Self {
        Extent {
            file_offset,
            length,
            kind,
            disc_offset: Some(disc_offset),
            start_sector: Some(disc_offset / SECTOR),
            sectors: ByteRange::new(disc_offset, disc_offset.saturating_add(length)).sectors(),
        }
    }

    /// Recorded data.
    pub fn data(file_offset: u64, disc_offset: u64, length: u64) -> Self {
        Self::located(file_offset, disc_offset, length, ExtentKind::Data)
    }

    /// Data embedded in an ICB.
    pub fn embedded(file_offset: u64, disc_offset: u64, length: u64) -> Self {
        Self::located(file_offset, disc_offset, length, ExtentKind::Embedded)
    }

    /// Generated bytes `[file_offset, file_offset + length)` of
    /// [`Entry::synthetic`].
    pub fn synthetic(file_offset: u64, length: u64) -> Self {
        Extent {
            kind: ExtentKind::Synthetic,
            ..Self::sparse(file_offset, length)
        }
    }

    /// A hole that reads as zeros.
    pub fn sparse(file_offset: u64, length: u64) -> Self {
        Extent {
            file_offset,
            length,
            kind: ExtentKind::Sparse,
            disc_offset: None,
            start_sector: None,
            sectors: 0,
        }
    }

    /// End of the run within the file.
    pub fn file_end(&self) -> u64 {
        self.file_offset.saturating_add(self.length)
    }
}

/// Whether a file's data was rescued.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Status {
    /// Every byte of the file lies in rescued sectors.
    Intact,
    /// Some bytes lie in sectors that were not rescued.
    Damaged {
        /// Byte ranges within the file that hold no rescued data.
        bad_byte_ranges: Vec<ByteRange>,
        /// Total bytes in those ranges.
        bad_bytes: u64,
    },
    /// The file's own metadata could not be read, so its data cannot be located.
    Unknown {
        /// Why.
        reason: String,
    },
}

impl Status {
    /// Short label for tables.
    pub fn label(&self) -> &'static str {
        match self {
            Status::Intact => "intact",
            Status::Damaged { .. } => "DAMAGED",
            Status::Unknown { .. } => "UNKNOWN",
        }
    }
}

/// One file, directory or lost directory area.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Entry {
    /// Path from the root, `/`-separated, starting with `/`.
    pub path: String,
    /// The path's components as recorded (not sanitised).
    #[serde(skip)]
    pub components: Vec<String>,
    /// What the entry is.
    pub kind: EntryKind,
    /// Size in bytes, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Where the bytes are, in file order.
    pub extents: Vec<Extent>,
    /// Whether the data was rescued.
    #[serde(flatten)]
    pub status: Status,
    /// The view the entry was read from.
    pub source: Source,
    /// Modification time as recorded, ISO 8601.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mtime: Option<String>,
    /// POSIX mode (Rock Ridge PX or UDF permissions mapped), when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
    /// Remarks (hidden, multi-extent, interleaved, embedded, symlink target, ...).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Found by scanning for metadata structures, not by walking the file
    /// system tree: names, sizes or places may be incomplete.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub reconstructed: bool,
    /// A deleted file or directory, found in the file system's own records of
    /// removed entries (disk file systems): its data may since have been
    /// overwritten, see [`Entry::recovery`].
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub deleted: bool,
    /// For a deleted entry: how likely its data is still the original.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery: Option<Recovery>,
    /// Bytes of the [`ExtentKind::Synthetic`] extents, by file offset (the
    /// buffer covers file offsets `0..synthetic.len()`).
    #[serde(skip)]
    pub synthetic: Vec<u8>,
    /// Stored (partly) in CD-ROM XA Mode 2 Form 2 sectors of a raw image: the
    /// size and status are those of the XA file, and its data is read from the
    /// raw sectors (see [`crate::xa`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub xa: Option<crate::xa::XaFile>,
}

impl Entry {
    /// A new entry with no extents, status intact.
    pub fn new(components: Vec<String>, kind: EntryKind, source: Source) -> Self {
        Entry {
            path: join_path(&components),
            components,
            kind,
            size: None,
            extents: Vec::new(),
            status: Status::Intact,
            source,
            mtime: None,
            mode: None,
            notes: Vec::new(),
            reconstructed: false,
            deleted: false,
            recovery: None,
            synthetic: Vec::new(),
            xa: None,
        }
    }

    /// A lost directory area inside the directory `dir`.
    pub fn lost(dir: &[String], what: String, reason: String, source: Source) -> Self {
        let mut c = dir.to_vec();
        c.push(format!("<{what}>"));
        let mut e = Entry::new(c, EntryKind::Lost, source);
        e.status = Status::Unknown { reason };
        e
    }

    /// Mark unknown with a reason, keeping what is known.
    pub fn set_unknown(&mut self, reason: impl Into<String>) {
        self.status = Status::Unknown {
            reason: reason.into(),
        };
    }

    /// Whether the status is [`Status::Unknown`].
    pub fn is_unknown(&self) -> bool {
        matches!(self.status, Status::Unknown { .. })
    }
}

/// `/a/b` from components.
pub fn join_path(c: &[String]) -> String {
    let mut s = String::new();
    for x in c {
        s.push('/');
        s.push_str(x);
    }
    if s.is_empty() {
        s.push('/');
    }
    s
}

/// The bytes of a file (in file coordinates) that hold no rescued data.
pub fn file_damage<R: Read + Seek>(extents: &[Extent], img: &DiscImage<R>) -> Vec<ByteRange> {
    let mut out = Vec::new();
    for x in extents {
        let Some(d) = x.disc_offset else { continue };
        for b in img.bad_in(d, d.saturating_add(x.length)) {
            out.push(ByteRange::new(
                x.file_offset + (b.start - d),
                x.file_offset + (b.end - d),
            ));
        }
    }
    BadRanges::from_ranges(out).ranges().to_vec()
}

/// Set `status` from the extents unless it is already [`Status::Unknown`].
pub fn assess<R: Read + Seek>(e: &mut Entry, img: &DiscImage<R>) {
    if e.is_unknown() || e.kind == EntryKind::Lost || e.xa.is_some() {
        return;
    }
    let bad = file_damage(&e.extents, img);
    e.status = if bad.is_empty() {
        Status::Intact
    } else {
        Status::Damaged {
            bad_bytes: bad.iter().map(ByteRange::len).sum(),
            bad_byte_ranges: bad,
        }
    };
}

/// How bad a problem is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Worth knowing.
    Info,
    /// Something is off, but nothing was lost because of it.
    Warning,
    /// Metadata could not be read or is invalid; files may be missing.
    Error,
}

/// A problem found in the file system structures.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Issue {
    /// How bad.
    pub severity: Severity,
    /// Which part: `iso9660`, `joliet`, `rock_ridge`, `udf`, `hfs`, `bridge`,
    /// `session`, `scan`, `xa`, `image`.
    pub area: &'static str,
    /// Disc sector concerned, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sector: Option<u64>,
    /// What happened.
    pub message: String,
}

impl Issue {
    /// A new issue.
    pub fn new(
        severity: Severity,
        area: &'static str,
        sector: Option<u64>,
        message: impl Into<String>,
    ) -> Self {
        Issue {
            severity,
            area,
            sector,
            message: message.into(),
        }
    }
}

/// Totals over the listing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Summary {
    /// Regular files.
    pub files: u64,
    /// Directories (the root not counted).
    pub directories: u64,
    /// Symlinks and special files.
    pub other: u64,
    /// Files whose data was fully rescued.
    pub intact_files: u64,
    /// Files with unrescued bytes.
    pub damaged_files: u64,
    /// Files whose metadata is unreadable.
    pub unknown_files: u64,
    /// Directories whose own entry is unreadable (their contents are not listed).
    pub unreadable_directories: u64,
    /// Directory areas that could not be read (names there are lost).
    pub lost_areas: u64,
    /// Sum of all known file sizes.
    pub total_bytes: u64,
    /// Sum of the sizes of intact files.
    pub intact_bytes: u64,
    /// Sum of the sizes of damaged files.
    pub damaged_file_bytes: u64,
    /// Unrescued bytes inside damaged files.
    pub bad_bytes_in_files: u64,
    /// Sum of the known sizes of unknown files.
    pub unknown_bytes: u64,
}

impl Summary {
    /// Count the entries.
    pub fn of(entries: &[Entry]) -> Self {
        let mut s = Summary::default();
        for e in entries {
            match e.kind {
                EntryKind::Directory => {
                    s.directories += 1;
                    if e.is_unknown() {
                        s.unreadable_directories += 1;
                    }
                    continue;
                }
                EntryKind::Lost => {
                    s.lost_areas += 1;
                    continue;
                }
                EntryKind::Symlink | EntryKind::Other => {
                    s.other += 1;
                    continue;
                }
                EntryKind::File => {}
            }
            let size = e.size.unwrap_or(0);
            s.files += 1;
            s.total_bytes += size;
            match &e.status {
                Status::Intact => {
                    s.intact_files += 1;
                    s.intact_bytes += size;
                }
                Status::Damaged { bad_bytes, .. } => {
                    s.damaged_files += 1;
                    s.damaged_file_bytes += size;
                    s.bad_bytes_in_files += bad_bytes;
                }
                Status::Unknown { .. } => {
                    s.unknown_files += 1;
                    s.unknown_bytes += size;
                }
            }
        }
        s
    }
}

/// A disagreement between the UDF and ISO 9660 views of a bridge disc.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Mismatch {
    /// Path (as listed by UDF).
    pub path: String,
    /// What differs.
    pub reason: String,
}

/// Result of comparing the UDF and ISO 9660 listings of a bridge disc.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CrossCheck {
    /// The ISO 9660 view compared with UDF.
    pub iso_view: Option<Source>,
    /// Files found in both views.
    pub compared: u64,
    /// Files in both whose size and extents agree.
    pub agree: u64,
    /// Files in both that differ.
    pub mismatches: Vec<Mismatch>,
    /// Files only UDF lists (first 100).
    pub only_in_udf: Vec<String>,
    /// Number of files only UDF lists.
    pub only_in_udf_count: u64,
    /// Files only ISO 9660 lists (first 100).
    pub only_in_iso: Vec<String>,
    /// Number of files only ISO 9660 lists.
    pub only_in_iso_count: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn damage_maps_disc_to_file_offsets() {
        let img = DiscImage::new(
            Cursor::new(vec![0u8; 100 * SECTOR as usize]),
            0,
            BadRanges::from_sectors([(11, 2), (50, 1)]),
        )
        .unwrap();
        // File: 3 sectors at 10, a hole, then 4 sectors at 49 (the last one partial).
        let x = [
            Extent::data(0, 10 * SECTOR, 3 * SECTOR),
            Extent::sparse(3 * SECTOR, SECTOR),
            Extent::data(4 * SECTOR, 49 * SECTOR, 3 * SECTOR + 5),
        ];
        let d = file_damage(&x, &img);
        assert_eq!(
            d,
            vec![
                ByteRange::new(SECTOR, 3 * SECTOR),
                ByteRange::new(5 * SECTOR, 6 * SECTOR)
            ]
        );
        assert_eq!(x[2].sectors, 4);
        let mut e = Entry::new(vec!["a".into(), "b".into()], EntryKind::File, Source::Udf);
        assert_eq!(e.path, "/a/b");
        e.extents = x.to_vec();
        e.size = Some(7 * SECTOR + 5);
        assess(&mut e, &img);
        assert!(matches!(e.status, Status::Damaged { bad_bytes, .. } if bad_bytes == 3 * SECTOR));
        let s = Summary::of(&[e]);
        assert_eq!(
            (s.files, s.damaged_files, s.bad_bytes_in_files),
            (1, 1, 3 * SECTOR)
        );
    }
}
