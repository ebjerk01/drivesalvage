// SPDX-License-Identifier: GPL-3.0-or-later
//! FAT12, FAT16 and FAT32: damage-aware listing, deleted files and lost
//! clusters.
//!
//! Provenance: written from the Microsoft "FAT32 File System Specification"
//! (fatgen103, version 1.03, December 2000: boot sector and BPB, FAT type
//! determination, FAT entries, FSInfo, directory entries, long file names and
//! their checksum) and ECMA-107 2nd edition (1995, the FAT volume layout).
//! The meaning of the NT case bits (byte 12 of a short entry) and the 0xE5
//! deleted marker are from the same specification and the public Wikipedia
//! article "Design of the FAT file system". No code of any FAT
//! implementation (Linux vfat/msdos, dosfstools, mtools, TestDisk, The Sleuth
//! Kit, ...) was read; mtools and dosfstools were used only as black-box
//! oracles to create test volumes.
//!
//! # How it reads a damaged volume
//!
//! - The boot sector is read from sector 0; when that is unreadable or not a
//!   valid BPB, a FAT32 volume's backup boot sector (sector 6, or the sector
//!   the backup records) is used instead.
//! - The FAT is read from the active copy; sectors that were not rescued are
//!   read from the other copy ([`table`]). Disagreements between the copies
//!   are reported.
//! - Cluster chains are walked with cycle and cross-link detection; a chain
//!   that runs through an unreadable FAT sector is assumed to continue
//!   contiguously (the entry is marked reconstructed).
//! - Directory clusters that were not rescued become "lost" entries (the
//!   names stored there are gone); the rest of the directory is still read.
//! - Clusters the FAT marks as used that no directory reaches are listed as
//!   `/LOST.DIR/FILE0001.CHK`, ...; a lost chain that starts like a directory
//!   (with `.` and `..` entries) is read as one (`/LOST.DIR/DIR0001/...`),
//!   which recovers subtrees whose parent directory was lost.
//!
//! # Deleted files
//!
//! A deleted entry keeps its name (except the first byte, replaced by 0xE5),
//! size and first cluster; its chain in the FAT is cleared. The standard
//! undelete assumption is used: the data lies in consecutive clusters from
//! the first one. Recovery is rated `good` when all of those clusters are
//! still free in the FAT, `partial` when some are in use again, `poor` when
//! the first one is in use or out of range. The first letter of a short name
//! is unknown (shown as `_`) unless the deleted long-name entries survive:
//! their checksum then gives it back. Deleted directories are read when
//! their first cluster still holds a directory.

pub(crate) mod common;
pub(crate) mod table;

use std::collections::HashSet;
use std::io::{Read, Seek};

use drivesalvage_discfs::{
    DiscImage, Entry, EntryKind, Issue, Recovery, Severity, Source, Summary,
};

use self::common::{dos_time, extents_of, finish_status, oem_char, u16le, u32le, Bits};
use self::table::{FatTable, Next, Width};
use crate::{empty_report, FsKind, FsOptions, FsReport};

/// Most entries listed per volume (bounds memory on garbage).
const MAX_ENTRIES: usize = 5_000_000;
/// Largest directory: 65,536 entries of 32 bytes (fatgen103, "FAT Directory
/// Structure").
const MAX_DIR_BYTES: u64 = 65_536 * 32;
/// Deepest directory nesting followed.
const MAX_DEPTH: usize = 128;
/// Most lost chains listed.
const MAX_LOST: usize = 10_000;

/// The BIOS Parameter Block and what follows from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bpb {
    /// Bytes per sector.
    pub bytes_per_sector: u64,
    /// Sectors per cluster.
    pub sectors_per_cluster: u64,
    /// Reserved sectors before the first FAT.
    pub reserved: u64,
    /// Number of FAT copies.
    pub fats: u64,
    /// Root directory entries (FAT12/16).
    pub root_entries: u64,
    /// Total sectors of the volume.
    pub total_sectors: u64,
    /// Sectors per FAT copy.
    pub fat_sectors: u64,
    /// Media descriptor.
    pub media: u8,
    /// FAT12, FAT16 or FAT32 (from the cluster count).
    pub kind: FsKind,
    /// Number of data clusters.
    pub clusters: u64,
    /// FAT32: first cluster of the root directory.
    pub root_cluster: u32,
    /// FAT32: sector of the FSInfo structure.
    pub fsinfo: u16,
    /// FAT32: sector of the backup boot sector.
    pub backup: u16,
    /// FAT32: extended flags (bit 7: only one FAT active, bits 0-3: which).
    pub ext_flags: u16,
    /// Volume serial number, when the extended boot signature is present.
    pub serial: Option<u32>,
    /// Volume label from the boot sector.
    pub label: Option<String>,
    /// OEM name.
    pub oem: String,
}

impl Bpb {
    /// Parse and validate a boot sector (at least 512 bytes).
    pub fn parse(b: &[u8]) -> Option<Bpb> {
        if b.len() < 512 {
            return None;
        }
        let jump_ok = b[0] == 0xE9 || (b[0] == 0xEB && b[2] == 0x90);
        let sig_ok = b[510] == 0x55 && b[511] == 0xAA;
        if !jump_ok && !sig_ok {
            return None;
        }
        let bps = u64::from(u16le(b, 11));
        let spc = u64::from(b[13]);
        let reserved = u64::from(u16le(b, 14));
        let fats = u64::from(b[16]);
        let root_entries = u64::from(u16le(b, 17));
        let tot16 = u64::from(u16le(b, 19));
        let media = b[21];
        let fat16 = u64::from(u16le(b, 22));
        let tot32 = u64::from(u32le(b, 32));
        if !matches!(bps, 512 | 1024 | 2048 | 4096)
            || !spc.is_power_of_two()
            || spc > 128
            || reserved == 0
            || !(1..=4).contains(&fats)
            || !(media == 0xF0 || media >= 0xF8)
        {
            return None;
        }
        let total = if tot16 != 0 { tot16 } else { tot32 };
        let fat_sectors = if fat16 != 0 {
            fat16
        } else {
            u64::from(u32le(b, 36))
        };
        if total == 0 || fat_sectors == 0 {
            return None;
        }
        let root_dir_sectors = (root_entries * 32).div_ceil(bps);
        let meta = reserved + fats * fat_sectors + root_dir_sectors;
        if meta >= total {
            return None;
        }
        let clusters = (total - meta) / spc;
        if clusters == 0 {
            return None;
        }
        let kind = if clusters < 4085 {
            FsKind::Fat12
        } else if clusters < 65525 {
            FsKind::Fat16
        } else {
            FsKind::Fat32
        };
        // The FAT must be large enough for every cluster.
        let need = match kind {
            FsKind::Fat12 => (clusters + 2) * 3 / 2,
            FsKind::Fat16 => (clusters + 2) * 2,
            _ => (clusters + 2) * 4,
        };
        if fat_sectors * bps < need {
            return None;
        }
        let fat32 = kind == FsKind::Fat32;
        if fat32 && (root_entries != 0 || fat16 != 0 || clusters > 0x0FFF_FFF5) {
            return None;
        }
        if !fat32 && root_entries == 0 {
            return None;
        }
        let ext = if fat32 { 64 } else { 36 };
        let (serial, label) = if b[ext + 2] == 0x29 {
            let l: String = b[ext + 7..ext + 18]
                .iter()
                .map(|&c| oem_char(c))
                .collect::<String>()
                .trim_end()
                .to_string();
            let l = (!l.is_empty() && l != "NO NAME").then_some(l);
            (Some(u32le(b, ext + 3)), l)
        } else {
            (None, None)
        };
        Some(Bpb {
            bytes_per_sector: bps,
            sectors_per_cluster: spc,
            reserved,
            fats,
            root_entries,
            total_sectors: total,
            fat_sectors,
            media,
            kind,
            clusters,
            root_cluster: if fat32 { u32le(b, 44) } else { 0 },
            fsinfo: if fat32 { u16le(b, 48) } else { 0 },
            backup: if fat32 { u16le(b, 50) } else { 0 },
            ext_flags: if fat32 { u16le(b, 40) } else { 0 },
            serial,
            label,
            oem: b[3..11]
                .iter()
                .map(|&c| oem_char(c))
                .collect::<String>()
                .trim_end()
                .to_string(),
        })
    }

    /// Bytes per cluster.
    pub fn cluster_bytes(&self) -> u64 {
        self.bytes_per_sector * self.sectors_per_cluster
    }

    /// Highest valid cluster number.
    pub fn max_cluster(&self) -> u64 {
        self.clusters + 1
    }

    fn root_dir_sectors(&self) -> u64 {
        (self.root_entries * 32).div_ceil(self.bytes_per_sector)
    }

    /// Volume byte offset of the first data cluster (cluster 2).
    pub fn data_offset(&self) -> u64 {
        (self.reserved + self.fats * self.fat_sectors + self.root_dir_sectors())
            * self.bytes_per_sector
    }

    /// Volume byte offset of cluster `c`.
    pub fn cluster_offset(&self, c: u32) -> u64 {
        self.data_offset() + u64::from(c.saturating_sub(2)) * self.cluster_bytes()
    }

    /// Volume size in bytes.
    pub fn volume_bytes(&self) -> u64 {
        self.total_sectors * self.bytes_per_sector
    }
}

/// Where the boot sector was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootFrom {
    /// Sector 0.
    Primary,
    /// The FAT32 backup boot sector at this byte offset.
    Backup(u64),
}

/// The boot sector of the volume at byte 0 of `img`: sector 0, else the
/// FAT32 backup (sector 6 of 512 to 4096-byte sectors).
pub fn boot<R: Read + Seek>(img: &mut DiscImage<R>) -> Option<(Bpb, BootFrom)> {
    if let Some(b) = img.read_meta(0, 512).ok().and_then(|b| Bpb::parse(&b)) {
        return Some((b, BootFrom::Primary));
    }
    for bps in [512u64, 1024, 2048, 4096] {
        let pos = 6 * bps;
        if let Some(b) = img.read_meta(pos, 512).ok().and_then(|b| Bpb::parse(&b)) {
            // The FAT must start where this boot sector says: otherwise
            // this is the boot sector of a volume that starts 6 sectors
            // later, not the backup of one starting here.
            if b.kind == FsKind::Fat32
                && b.bytes_per_sector == bps
                && b.backup == 6
                && fat_start_ok(img, &b) != Some(false)
            {
                return Some((b, BootFrom::Backup(pos)));
            }
        }
    }
    None
}

/// Whether a FAT starts where `b` puts it: entry 0 holds the media byte with
/// the other bits set, entry 1 has its high bits set (fatgen103, "FAT Data
/// Structure"). `None` when no copy's first sector was rescued.
pub fn fat_start_ok<R: Read + Seek>(img: &mut DiscImage<R>, b: &Bpb) -> Option<bool> {
    let mut seen = None;
    for i in 0..b.fats.min(2) {
        let pos = (b.reserved + i * b.fat_sectors) * b.bytes_per_sector;
        if let Ok(s) = img.read_meta(pos, 4) {
            let ok = s[0] == b.media && s[1] == 0xFF && (b.kind != FsKind::Fat32 || s[2] == 0xFF);
            if ok {
                return Some(true);
            }
            seen = Some(false);
        }
    }
    seen
}

/// Whether byte 0 of `img` starts a FAT volume (or a FAT32 volume whose
/// boot sector is lost but whose backup boot sector survives).
pub fn probe<R: Read + Seek>(img: &mut DiscImage<R>) -> bool {
    boot(img).is_some()
}

/// Whether sector 0 itself holds the boot sector (not only the backup).
pub(crate) fn probe_primary<R: Read + Seek>(img: &mut DiscImage<R>) -> bool {
    matches!(boot(img), Some((_, BootFrom::Primary)))
}

/// FAT12, FAT16 or FAT32, when [`probe`] matches.
pub fn kind<R: Read + Seek>(img: &mut DiscImage<R>) -> Option<FsKind> {
    boot(img).map(|(b, _)| b.kind)
}

/// Read the volume.
pub fn analyze<R: Read + Seek>(img: &mut DiscImage<R>, opts: FsOptions) -> FsReport {
    analyze_with(img, opts, &|| false)
}

/// [`analyze`], stopping early (with what was read so far) when `cancel`
/// returns true.
pub fn analyze_with<R: Read + Seek>(
    img: &mut DiscImage<R>,
    opts: FsOptions,
    cancel: &dyn Fn() -> bool,
) -> FsReport {
    let Some((bpb, from)) = boot(img) else {
        return empty_report(
            FsKind::Fat32,
            vec![Issue::new(
                Severity::Error,
                "fat",
                Some(0),
                "no readable FAT boot sector (sector 0 nor the FAT32 backup)",
            )],
        );
    };
    let mut issues = Vec::new();
    match from {
        BootFrom::Primary => {}
        BootFrom::Backup(pos) => issues.push(Issue::new(
            Severity::Error,
            "fat",
            Some(0),
            format!(
                "the boot sector is unreadable or damaged; using the backup boot sector at byte \
                 {pos}"
            ),
        )),
    }
    if from == BootFrom::Primary && bpb.kind == FsKind::Fat32 && bpb.backup != 0 {
        let pos = u64::from(bpb.backup) * bpb.bytes_per_sector;
        if let (Ok(a), Ok(b)) = (img.read_meta(0, 90), img.read_meta(pos, 90)) {
            if a[11..90] != b[11..90] {
                issues.push(Issue::new(
                    Severity::Warning,
                    "fat",
                    None,
                    "the backup boot sector differs from the boot sector",
                ));
            }
        }
    }
    let mut details = std::collections::BTreeMap::new();
    details.insert("oem_name".into(), bpb.oem.clone());
    details.insert("bytes_per_sector".into(), bpb.bytes_per_sector.to_string());
    details.insert("clusters".into(), bpb.clusters.to_string());
    details.insert("fat_copies".into(), bpb.fats.to_string());
    details.insert("media".into(), format!("0x{:02X}", bpb.media));
    if let BootFrom::Backup(pos) = from {
        details.insert("boot_sector".into(), format!("backup at byte {pos}"));
    }
    // FSInfo (FAT32): free cluster count and next free hint.
    let mut fsinfo_free = None;
    if bpb.kind == FsKind::Fat32 && bpb.fsinfo != 0 && bpb.fsinfo != 0xFFFF {
        let pos = u64::from(bpb.fsinfo) * bpb.bytes_per_sector;
        match img.read_meta(pos, 512) {
            Ok(s)
                if u32le(&s, 0) == 0x4161_5252
                    && u32le(&s, 484) == 0x6141_7272
                    && u32le(&s, 508) == 0xAA55_0000 =>
            {
                let free = u32le(&s, 488);
                if free != 0xFFFF_FFFF {
                    fsinfo_free = Some(u64::from(free));
                    details.insert("fsinfo_free_clusters".into(), free.to_string());
                }
            }
            Ok(_) => issues.push(Issue::new(
                Severity::Info,
                "fat",
                None,
                "the FSInfo sector has no valid signatures",
            )),
            Err(e) => issues.push(Issue::new(
                Severity::Info,
                "fat",
                None,
                format!("the FSInfo sector is {e}"),
            )),
        }
    }
    // FAT copies, the active one first.
    let fat_bytes = bpb.fat_sectors * bpb.bytes_per_sector;
    let mut copies: Vec<u64> = (0..bpb.fats)
        .map(|i| (bpb.reserved + i * bpb.fat_sectors) * bpb.bytes_per_sector)
        .collect();
    if bpb.kind == FsKind::Fat32 && bpb.ext_flags & 0x80 != 0 {
        let active = u64::from(bpb.ext_flags & 0x0F);
        if active < bpb.fats {
            copies.swap(0, active as usize);
            details.insert("active_fat".into(), (active + 1).to_string());
        }
    }
    let width = match bpb.kind {
        FsKind::Fat12 => Width::Fat12,
        FsKind::Fat16 => Width::Fat16,
        _ => Width::Fat32,
    };
    let fat = FatTable::new(
        width,
        copies,
        fat_bytes,
        bpb.bytes_per_sector,
        bpb.max_cluster() + 1,
    );
    let mut w = Walker {
        img,
        used: Bits::new(bpb.max_cluster() + 1),
        bpb: bpb.clone(),
        fat,
        issues,
        entries: Vec::new(),
        deleted: Vec::new(),
        opts,
        dirs_seen: HashSet::new(),
        cancel,
        label: None,
        truncated: false,
    };
    w.walk_root();
    if opts.deleted {
        w.issues.push(Issue::new(
            Severity::Info,
            "fat",
            None,
            "deleted files are recovered on the assumption that their clusters were \
             consecutive (the FAT no longer records their chain)",
        ));
    }
    if !cancel() {
        w.lost_clusters();
    }
    if w.fat.copies() > 1 && !cancel() {
        let (n, first) = w.fat.compare(w.img, cancel);
        if n > 0 {
            w.issues.push(Issue::new(
                Severity::Warning,
                "fat",
                None,
                format!(
                    "the FAT copies disagree in {n} place(s) (first near cluster {}); the active \
                     copy was used",
                    first.unwrap_or(0)
                ),
            ));
            details.insert("fat_copy_differences".into(), n.to_string());
        }
    }
    if w.fat.free_links_from_copy > 0 {
        w.issues.push(Issue::new(
            Severity::Warning,
            "fat",
            None,
            format!(
                "{} link(s) of in-use cluster chains were free in the active FAT and were taken \
                 from the other copy (the active copy looks overwritten there)",
                w.fat.free_links_from_copy
            ),
        ));
    }
    if w.fat.fallback_sectors > 0 {
        w.issues.push(Issue::new(
            Severity::Warning,
            "fat",
            None,
            format!(
                "{} sector(s) of the first FAT were not rescued and were read from the other \
                 copy",
                w.fat.fallback_sectors
            ),
        ));
    }
    if w.fat.unknown_sectors > 0 {
        w.issues.push(Issue::new(
            Severity::Error,
            "fat",
            None,
            format!(
                "{} FAT sector(s) were rescued in no copy; chains through them are guessed as \
                 contiguous",
                w.fat.unknown_sectors
            ),
        ));
    }
    if let Some(f) = fsinfo_free {
        details.insert("fsinfo_free_clusters".into(), f.to_string());
    }
    if w.truncated {
        w.issues.push(Issue::new(
            Severity::Warning,
            "fat",
            None,
            format!("listing stopped at {MAX_ENTRIES} entries"),
        ));
    }
    if cancel() {
        w.issues.push(Issue::new(
            Severity::Warning,
            "fat",
            None,
            "cancelled: the listing is incomplete",
        ));
    }
    let mut issues = std::mem::take(&mut w.issues);
    issues.sort_by_key(|i| std::cmp::Reverse(i.severity));
    let label = w.label.take().or(bpb.label.clone());
    let entries = std::mem::take(&mut w.entries);
    let deleted = std::mem::take(&mut w.deleted);
    FsReport {
        kind: bpb.kind,
        label,
        id: bpb
            .serial
            .map(|s| format!("{:04X}-{:04X}", s >> 16, s & 0xFFFF)),
        size_bytes: bpb.volume_bytes(),
        cluster_bytes: bpb.cluster_bytes(),
        details,
        summary: Summary::of(&entries),
        entries,
        deleted,
        issues,
    }
}

/// One parsed short directory entry with its long name.
#[derive(Debug, Clone)]
struct Item {
    name: String,
    attr: u8,
    first: u32,
    size: u64,
    mtime: Option<String>,
    deleted: bool,
    notes: Vec<String>,
}

impl Item {
    fn is_dir(&self) -> bool {
        self.attr & 0x10 != 0
    }
}

/// Where a directory's bytes are.
#[derive(Debug, Clone, Copy)]
enum DirLoc {
    /// The fixed FAT12/16 root directory.
    FixedRoot,
    /// A cluster chain.
    Chain(u32),
    /// A deleted directory: consecutive free clusters from this one.
    Freed(u32),
}

/// LFN checksum of an 11-byte short name (fatgen103, "ChkSum").
pub fn lfn_checksum(short: &[u8]) -> u8 {
    short.iter().take(11).fold(0u8, |sum, &c| {
        (if sum & 1 != 0 { 0x80u8 } else { 0 })
            .wrapping_add(sum >> 1)
            .wrapping_add(c)
    })
}

/// The 13 UTF-16 units of a long-name entry.
fn lfn_units(e: &[u8]) -> [u16; 13] {
    let mut u = [0u16; 13];
    let offs = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
    for (i, &o) in offs.iter().enumerate() {
        u[i] = u16le(e, o);
    }
    u
}

fn lfn_string(parts: &[[u16; 13]]) -> String {
    let mut all: Vec<u16> = Vec::with_capacity(parts.len() * 13);
    for p in parts {
        all.extend_from_slice(p);
    }
    let end = all.iter().position(|&u| u == 0).unwrap_or(all.len());
    // Padding after the terminator is 0xFFFF; a name without a terminator
    // fills its entries exactly.
    let s = common::utf16_name(&all[..end]);
    s.trim_end_matches('\u{FFFF}').to_string()
}

/// The 8.3 name of a short entry, with the NT lower-case bits applied.
fn short_name(e: &[u8], first: Option<char>) -> String {
    let nt = e[12];
    let mut base: String = e[0..8].iter().map(|&c| oem_char(c)).collect();
    if let Some(f) = first {
        base = std::iter::once(f).chain(base.chars().skip(1)).collect();
    } else if e[0] == 0x05 {
        base = std::iter::once(oem_char(0xE5))
            .chain(base.chars().skip(1))
            .collect();
    }
    let mut base = base.trim_end().to_string();
    let mut ext = e[8..11]
        .iter()
        .map(|&c| oem_char(c))
        .collect::<String>()
        .trim_end()
        .to_string();
    if nt & 0x08 != 0 {
        base = base.to_lowercase();
    }
    if nt & 0x10 != 0 {
        ext = ext.to_lowercase();
    }
    if ext.is_empty() {
        base
    } else {
        format!("{base}.{ext}")
    }
}

/// Characters allowed in a short name (fatgen103, "Short name" rules).
fn short_char_ok(c: u8) -> bool {
    c >= 0x20
        && !matches!(
            c,
            b'"' | b'*'
                | b'+'
                | b','
                | b'.'
                | b'/'
                | b':'
                | b';'
                | b'<'
                | b'='
                | b'>'
                | b'?'
                | b'['
                | b'\\'
                | b']'
                | b'|'
        )
        && !c.is_ascii_lowercase()
}

/// Directory bytes of one cluster (or root area), or why they are missing.
type Chunk = (u64, Result<Vec<u8>, String>);

/// Parse the 32-byte entries of a directory (given as consecutive chunks).
fn parse_dir(
    chunks: &[Chunk],
    want_deleted: bool,
) -> (Vec<Item>, Vec<(u64, String)>, Option<String>) {
    let mut items = Vec::new();
    let mut lost = Vec::new();
    let mut label = None;
    // Live long name: (expected next ordinal, checksum, parts in order read).
    let mut lfn: Option<(u8, u8, Vec<[u16; 13]>)> = None;
    // Deleted long-name entries just before a deleted short entry.
    let mut dlfn: Vec<(u8, [u16; 13])> = Vec::new();
    'outer: for (pos, chunk) in chunks {
        let data = match chunk {
            Ok(d) => d,
            Err(why) => {
                lost.push((*pos, why.clone()));
                lfn = None;
                dlfn.clear();
                continue;
            }
        };
        for e in data.as_chunks::<32>().0 {
            let b0 = e[0];
            let attr = e[11];
            if b0 == 0 {
                break 'outer;
            }
            if attr & 0x3F == 0x0F {
                let units = lfn_units(e);
                let ck = e[13];
                if b0 == 0xE5 {
                    lfn = None;
                    if dlfn.first().is_some_and(|(c, _)| *c != ck) {
                        dlfn.clear();
                    }
                    dlfn.push((ck, units));
                    continue;
                }
                dlfn.clear();
                let ord = b0 & 0x1F;
                if b0 & 0x40 != 0 {
                    lfn = (1..=20).contains(&ord).then(|| (ord, ck, vec![units]));
                } else {
                    lfn = match lfn.take() {
                        Some((exp, c, mut parts)) if ord + 1 == exp && c == ck && ord >= 1 => {
                            parts.push(units);
                            Some((ord, c, parts))
                        }
                        _ => None,
                    };
                }
                continue;
            }
            // A short entry.
            let deleted = b0 == 0xE5;
            let long = if deleted {
                None
            } else {
                match lfn.take() {
                    Some((1, ck, parts)) if ck == lfn_checksum(e) => {
                        // Parts were read last-first.
                        let mut p = parts;
                        p.reverse();
                        Some(lfn_string(&p))
                    }
                    _ => None,
                }
            };
            let dparts = std::mem::take(&mut dlfn);
            lfn = None;
            if attr & 0x08 != 0 && attr & 0x10 == 0 {
                if !deleted && label.is_none() {
                    let l: String = e[0..11].iter().map(|&c| oem_char(c)).collect();
                    label = Some(l.trim_end().to_string());
                }
                continue;
            }
            if &e[0..11] == b".          " || &e[0..11] == b"..         " {
                continue;
            }
            if deleted && !want_deleted {
                continue;
            }
            let mut notes = Vec::new();
            let name = if deleted {
                // Rebuild the name from the deleted long-name entries when
                // their checksum fits the short name with some first byte.
                let mut long = None;
                let mut first = None;
                if !dparts.is_empty() {
                    let ck = dparts[0].0;
                    let mut parts: Vec<[u16; 13]> = dparts.iter().map(|p| p.1).collect();
                    parts.reverse();
                    let s = lfn_string(&parts);
                    let pref = s
                        .chars()
                        .next()
                        .map(|c| c.to_ascii_uppercase())
                        .filter(|c| c.is_ascii() && short_char_ok(*c as u8))
                        .map(|c| c as u8);
                    let mut sn = [0u8; 11];
                    sn.copy_from_slice(&e[0..11]);
                    let fits = |c: u8| {
                        sn[0] = c;
                        lfn_checksum(&sn) == ck
                    };
                    let mut fits = fits;
                    let found = pref.filter(|&c| fits(c)).or_else(|| {
                        (0x21u8..=0xFF).find(|&c| c != 0xE5 && short_char_ok(c) && fits(c))
                    });
                    if let Some(c) = found {
                        long = Some(s);
                        first = Some(oem_char(c));
                    }
                }
                match (long, first) {
                    (Some(l), _) if !l.is_empty() => l,
                    (_, Some(c)) => short_name(e, Some(c)),
                    _ => {
                        notes.push("the first letter of the name is unknown (shown as _)".into());
                        short_name(e, Some('_'))
                    }
                }
            } else if let Some(l) = long.filter(|l| !l.is_empty()) {
                l
            } else {
                short_name(e, None)
            };
            if attr & 0x02 != 0 {
                notes.push("hidden".into());
            }
            if attr & 0x04 != 0 {
                notes.push("system".into());
            }
            if attr & 0x01 != 0 {
                notes.push("read-only".into());
            }
            items.push(Item {
                name,
                attr,
                first: (u32::from(u16le(e, 20)) << 16) | u32::from(u16le(e, 26)),
                size: u64::from(u32le(e, 28)),
                mtime: dos_time(u16le(e, 24), u16le(e, 22), 0),
                deleted,
                notes,
            });
        }
    }
    (items, lost, label)
}

/// Whether a cluster's bytes start like a directory: `.` and `..` entries.
fn looks_like_dir(b: &[u8], first: u32, fat32: bool) -> bool {
    if b.len() < 64 || &b[0..11] != b".          " || &b[32..43] != b"..         " {
        return false;
    }
    if b[11] & 0x10 == 0 || b[43] & 0x10 == 0 {
        return false;
    }
    let hi = if fat32 {
        u32::from(u16le(b, 20)) << 16
    } else {
        0
    };
    hi | u32::from(u16le(b, 26)) == first
}

struct Walker<'a, R> {
    img: &'a mut DiscImage<R>,
    bpb: Bpb,
    fat: FatTable,
    used: Bits,
    issues: Vec<Issue>,
    entries: Vec<Entry>,
    deleted: Vec<Entry>,
    opts: FsOptions,
    dirs_seen: HashSet<u32>,
    cancel: &'a dyn Fn() -> bool,
    label: Option<String>,
    truncated: bool,
}

/// A walked chain.
struct Chain {
    clusters: Vec<u32>,
    /// How the walk ended when it ended early (problem description).
    problem: Option<String>,
    /// Clusters whose place was guessed (FAT entry unreadable).
    guessed: u64,
    /// Shares clusters with an earlier file.
    cross_linked: bool,
    /// The chain goes on past what was needed.
    longer: bool,
}

impl<R: Read + Seek> Walker<'_, R> {
    fn full(&mut self) -> bool {
        if self.entries.len() + self.deleted.len() >= MAX_ENTRIES {
            self.truncated = true;
            true
        } else {
            false
        }
    }

    /// Walk the chain from `first`, at most `limit` clusters, marking them
    /// used (`mark`).
    fn chain(&mut self, first: u32, limit: u64, mark: bool) -> Chain {
        let max = self.bpb.max_cluster();
        let mut ch = Chain {
            clusters: Vec::new(),
            problem: None,
            guessed: 0,
            cross_linked: false,
            longer: false,
        };
        let mut c = u64::from(first);
        loop {
            if c < 2 || c > max {
                ch.problem = Some(format!("the chain points outside the volume (cluster {c})"));
                break;
            }
            if mark && self.used.set(c) {
                let cycle = ch.clusters.len() < 200_000 && ch.clusters.contains(&(c as u32));
                if cycle {
                    ch.problem = Some(format!("the chain loops back to cluster {c}"));
                    break;
                }
                ch.cross_linked = true;
            }
            ch.clusters.push(c as u32);
            let last = ch.clusters.len() as u64 >= limit;
            match self.fat.next_in_chain(self.img, c, max) {
                Next::End => break,
                Next::Cluster(n) if !last => c = u64::from(n),
                Next::Cluster(_) => {
                    ch.longer = true;
                    break;
                }
                Next::Unknown if !last => {
                    ch.guessed += 1;
                    c += 1;
                }
                Next::Unknown => break,
                Next::Free => {
                    ch.problem = Some(format!("the chain ends in a free cluster ({c})"));
                    break;
                }
                Next::Bad => {
                    ch.problem = Some(format!("the chain runs into a cluster marked bad ({c})"));
                    break;
                }
                Next::Invalid(v) => {
                    ch.problem = Some(format!("invalid FAT entry 0x{v:X} at cluster {c}"));
                    break;
                }
            }
            if (self.cancel)() {
                break;
            }
        }
        ch
    }

    fn walk_root(&mut self) {
        if self.bpb.kind == FsKind::Fat32 {
            let rc = self.bpb.root_cluster;
            self.dirs_seen.insert(rc);
            self.dir(DirLoc::Chain(rc), &[], 0, false, false);
        } else {
            self.dir(DirLoc::FixedRoot, &[], 0, false, false);
        }
    }

    /// The bytes of a directory, chunk by chunk.
    fn dir_chunks(
        &mut self,
        loc: DirLoc,
        path: &[String],
        mark: bool,
    ) -> (Vec<Chunk>, Vec<u32>, Option<String>) {
        let mut out = Vec::new();
        let cb = self.bpb.cluster_bytes();
        match loc {
            DirLoc::FixedRoot => {
                let start = (self.bpb.reserved + self.bpb.fats * self.bpb.fat_sectors)
                    * self.bpb.bytes_per_sector;
                let len = self.bpb.root_dir_sectors() * self.bpb.bytes_per_sector;
                match self.img.read_meta(start, len) {
                    Ok(d) => out.push((start, Ok(d))),
                    Err(_) => {
                        // Sector by sector, so one bad sector loses 16 names.
                        let s = self.bpb.bytes_per_sector;
                        let mut p = start;
                        while p < start + len {
                            out.push((p, self.img.read_meta(p, s).map_err(|e| e.to_string())));
                            p += s;
                        }
                    }
                }
                (out, Vec::new(), None)
            }
            DirLoc::Chain(first) => {
                let ch = self.chain(first, MAX_DIR_BYTES / cb + 1, mark);
                let mut problem = ch.problem.clone();
                if ch.cross_linked {
                    problem = Some("the directory shares clusters with another entry".into());
                }
                if problem.is_some() {
                    self.issues.push(Issue::new(
                        Severity::Warning,
                        "fat",
                        None,
                        format!(
                            "directory {}: {}",
                            drivesalvage_discfs::report::join_path(path),
                            problem.clone().unwrap_or_default()
                        ),
                    ));
                }
                for &c in &ch.clusters {
                    let pos = self.bpb.cluster_offset(c);
                    out.push((pos, self.img.read_meta(pos, cb).map_err(|e| e.to_string())));
                }
                (out, ch.clusters, problem)
            }
            DirLoc::Freed(first) => {
                let max = self.bpb.max_cluster();
                let mut clusters = Vec::new();
                let mut c = u64::from(first);
                while c <= max && (clusters.len() as u64) < MAX_DIR_BYTES / cb {
                    if !clusters.is_empty() && self.fat.next(self.img, c, max) != Next::Free {
                        break;
                    }
                    let pos = self.bpb.cluster_offset(c as u32);
                    let d = self.img.read_meta(pos, cb).map_err(|e| e.to_string());
                    let end = d
                        .as_ref()
                        .map_or(true, |d| d.as_chunks::<32>().0.iter().any(|e| e[0] == 0));
                    out.push((pos, d));
                    clusters.push(c as u32);
                    if end {
                        break;
                    }
                    c += 1;
                }
                (out, clusters, None)
            }
        }
    }

    /// List a directory and recurse. `in_deleted`: the directory itself is a
    /// deleted one (every child is deleted). `lost`: found by the lost
    /// cluster scan.
    fn dir(&mut self, loc: DirLoc, path: &[String], depth: usize, in_deleted: bool, lost: bool) {
        if depth > MAX_DEPTH || (self.cancel)() || self.full() {
            return;
        }
        let (chunks, _clusters, _problem) = self.dir_chunks(loc, path, !in_deleted);
        let want_deleted = self.opts.deleted;
        let (items, lost_areas, label) = parse_dir(&chunks, want_deleted);
        if depth == 0 && !lost {
            self.label = label.filter(|l| !l.is_empty());
        }
        for (pos, why) in lost_areas {
            let mut e = Entry::lost(
                path,
                format!("unreadable directory area at byte {pos}"),
                why,
                Source::Fat,
            );
            e.reconstructed = lost;
            e.deleted = in_deleted;
            if in_deleted {
                if want_deleted {
                    self.deleted.push(e);
                }
            } else {
                self.entries.push(e);
            }
        }
        let mut names: HashSet<String> = HashSet::new();
        for it in items {
            if (self.cancel)() || self.full() {
                return;
            }
            let mut comps = path.to_vec();
            // Two entries with one name (possible in a damaged or deleted
            // listing): keep both.
            let mut name = it.name.clone();
            let mut n = 1;
            while !names.insert(name.clone()) {
                name = format!("{}~{n}", it.name);
                n += 1;
            }
            comps.push(name);
            if it.deleted || in_deleted {
                self.deleted_item(&it, comps, depth);
            } else {
                self.live_item(&it, comps, depth, lost);
            }
        }
    }

    fn live_item(&mut self, it: &Item, comps: Vec<String>, depth: usize, lost: bool) {
        let cb = self.bpb.cluster_bytes();
        let fat32 = self.bpb.kind == FsKind::Fat32;
        let first = if fat32 { it.first } else { it.first & 0xFFFF };
        let mut e = Entry::new(
            comps.clone(),
            if it.is_dir() {
                EntryKind::Directory
            } else {
                EntryKind::File
            },
            Source::Fat,
        );
        e.mtime = it.mtime.clone();
        e.notes = it.notes.clone();
        e.reconstructed = lost;
        if it.is_dir() {
            if first < 2 {
                e.set_unknown("the directory has no first cluster");
                self.entries.push(e);
                return;
            }
            if !self.dirs_seen.insert(first) {
                e.set_unknown(format!("directory loop: cluster {first} is already listed"));
                self.entries.push(e);
                return;
            }
            let idx = self.entries.len();
            self.entries.push(e);
            // List the children, then set the directory's own extents and status.
            let ch_start = first;
            self.dir(DirLoc::Chain(ch_start), &comps, depth + 1, false, lost);
            let ch = self.peek_chain(ch_start);
            let size = ch.len() as u64 * cb;
            let (x, _) = extents_of(&ch, cb, size, |c| self.bpb.cluster_offset(c));
            let d = &mut self.entries[idx];
            d.size = Some(size);
            d.extents = x;
            finish_status(d, self.img, size);
            if !d.is_unknown()
                && self
                    .img
                    .read_meta(self.bpb.cluster_offset(ch_start), cb)
                    .is_err()
            {
                d.set_unknown("the directory's first cluster was not rescued");
            }
            return;
        }
        e.size = Some(it.size);
        if it.size == 0 {
            self.entries.push(e);
            return;
        }
        if first < 2 {
            e.set_unknown("the file has a size but no first cluster");
            self.entries.push(e);
            return;
        }
        let need = it.size.div_ceil(cb);
        let ch = self.chain(first, need, true);
        let (x, located) = extents_of(&ch.clusters, cb, it.size, |c| self.bpb.cluster_offset(c));
        e.extents = x;
        if let Some(p) = &ch.problem {
            e.notes.push(p.clone());
            self.issues.push(Issue::new(
                Severity::Warning,
                "fat",
                None,
                format!("{}: {p}", e.path),
            ));
        }
        if ch.cross_linked {
            e.notes
                .push("cross-linked: shares clusters with another file".into());
            self.issues.push(Issue::new(
                Severity::Warning,
                "fat",
                None,
                format!("{}: cross-linked with another file", e.path),
            ));
        }
        if ch.guessed > 0 {
            e.notes.push(format!(
                "{} cluster(s) placed by assumption (their FAT entries were not rescued)",
                ch.guessed
            ));
            e.reconstructed = true;
        }
        if ch.longer {
            e.notes
                .push("the cluster chain is longer than the file size".into());
            // Mark the rest used so it is not reported as lost.
            let tail_from = ch.clusters.last().copied().unwrap_or(0);
            self.mark_tail(tail_from);
        }
        if located < it.size {
            e.notes.push(format!(
                "only {located} of {} bytes could be located",
                it.size
            ));
        }
        finish_status(&mut e, self.img, located);
        self.entries.push(e);
    }

    /// Mark the clusters after `c` in its chain as used (no listing).
    fn mark_tail(&mut self, c: u32) {
        let max = self.bpb.max_cluster();
        let mut c = u64::from(c);
        for _ in 0..=max {
            match self.fat.next(self.img, c, max) {
                Next::Cluster(n) => {
                    if self.used.set(u64::from(n)) {
                        break;
                    }
                    c = u64::from(n);
                }
                _ => break,
            }
        }
    }

    /// A directory's chain without marking (it was marked when listed).
    fn peek_chain(&mut self, first: u32) -> Vec<u32> {
        let cb = self.bpb.cluster_bytes();
        self.chain(first, MAX_DIR_BYTES / cb + 1, false).clusters
    }

    fn deleted_item(&mut self, it: &Item, comps: Vec<String>, depth: usize) {
        let cb = self.bpb.cluster_bytes();
        let max = self.bpb.max_cluster();
        let fat32 = self.bpb.kind == FsKind::Fat32;
        let mut first = if fat32 { it.first } else { it.first & 0xFFFF };
        let mut e = Entry::new(
            comps.clone(),
            if it.is_dir() {
                EntryKind::Directory
            } else {
                EntryKind::File
            },
            Source::Fat,
        );
        e.deleted = true;
        e.mtime = it.mtime.clone();
        e.notes = it.notes.clone();
        if it.is_dir() {
            // Read it when its first cluster still holds a directory.
            let ok = (2..=max).contains(&u64::from(first))
                && self
                    .img
                    .read_meta(self.bpb.cluster_offset(first), cb)
                    .is_ok_and(|b| looks_like_dir(&b, first, fat32))
                && self.dirs_seen.insert(first);
            e.recovery = Some(if ok {
                if self.fat.next(self.img, u64::from(first), max) == Next::Free {
                    Recovery::Good
                } else {
                    Recovery::Partial
                }
            } else {
                Recovery::Poor
            });
            if ok {
                e.extents = extents_of(&[first], cb, cb, |c| self.bpb.cluster_offset(c)).0;
                e.size = Some(cb);
                drivesalvage_discfs::report::assess(&mut e, self.img);
                self.deleted.push(e);
                self.dir(DirLoc::Freed(first), &comps, depth + 1, true, false);
            } else {
                e.notes
                    .push("its first cluster no longer holds the directory".into());
                self.deleted.push(e);
            }
            return;
        }
        e.size = Some(it.size);
        if it.size == 0 {
            e.recovery = Some(Recovery::Good);
            self.deleted.push(e);
            return;
        }
        let need = it.size.div_ceil(cb);
        let state = |w: &mut Self, f: u32| -> (u64, u64, bool) {
            // (free clusters, in range, first free)
            let mut free = 0;
            let mut n = 0;
            let mut first_free = false;
            for i in 0..need {
                let c = u64::from(f) + i;
                if c > max {
                    break;
                }
                n += 1;
                let fr = w.fat.next(w.img, c, max) == Next::Free;
                if fr {
                    free += 1;
                }
                if i == 0 {
                    first_free = fr;
                }
            }
            (free, n, first_free)
        };
        if !(2..=max).contains(&u64::from(first)) {
            e.recovery = Some(Recovery::Poor);
            e.notes
                .push(format!("its first cluster ({first}) is outside the volume"));
            self.deleted.push(e);
            return;
        }
        let (mut free, mut n, mut first_free) = state(self, first);
        // Some systems clear the high half of a FAT32 entry's first cluster
        // when deleting: if the cluster is in use, look for a free one with
        // the same low half.
        if fat32 && !first_free && it.first >> 16 == 0 && max > 0xFFFF {
            for hi in 1..=(max >> 16) as u32 {
                let cand = (hi << 16) | (first & 0xFFFF);
                if u64::from(cand) > max {
                    break;
                }
                let s = state(self, cand);
                if s.2 && s.0 == s.1 && s.1 == need {
                    first = cand;
                    (free, n, first_free) = s;
                    e.notes.push(
                        "the high half of its first cluster number was cleared; a free run with \
                         the same low half was assumed"
                            .into(),
                    );
                    break;
                }
            }
        }
        let clusters: Vec<u32> = (0..n).map(|i| first + i as u32).collect();
        let (x, located) = extents_of(&clusters, cb, it.size, |c| self.bpb.cluster_offset(c));
        e.extents = x;
        e.recovery = Some(if !first_free {
            e.notes.push(
                "its first cluster is in use by another file: the data is most likely gone".into(),
            );
            Recovery::Poor
        } else if free == need && n == need {
            Recovery::Good
        } else {
            e.notes.push(format!(
                "{} of its {need} cluster(s) are in use again",
                need - free
            ));
            Recovery::Partial
        });
        finish_status(&mut e, self.img, located);
        self.deleted.push(e);
    }

    /// List clusters marked used in the FAT that no directory reaches.
    fn lost_clusters(&mut self) {
        let cb = self.bpb.cluster_bytes();
        // Clusters past the end of the image hold nothing to list.
        let in_image = (self.img.size().saturating_sub(self.bpb.data_offset()) / cb) + 1;
        let max = self.bpb.max_cluster().min(in_image);
        let fat32 = self.bpb.kind == FsKind::Fat32;
        // Pass 1: lost clusters and which of them another lost one points to.
        let mut lost = Bits::new(max + 1);
        let mut any = false;
        for c in 2..=max {
            if c.is_multiple_of(65536) && (self.cancel)() {
                return;
            }
            if self.used.get(c) {
                continue;
            }
            match self.fat.next(self.img, c, max) {
                Next::Cluster(_) | Next::End | Next::Invalid(_) => {
                    lost.set(c);
                    any = true;
                }
                _ => {}
            }
        }
        if !any {
            return;
        }
        let mut has_pred = Bits::new(max + 1);
        for c in 2..=max {
            if !lost.get(c) {
                continue;
            }
            if let Next::Cluster(n) = self.fat.next(self.img, c, max) {
                if lost.get(u64::from(n)) && u64::from(n) != c {
                    has_pred.set(u64::from(n));
                }
            }
        }
        let heads: Vec<u32> = (2..=max)
            .filter(|&c| lost.get(c) && !has_pred.get(c))
            .map(|c| c as u32)
            .collect();
        let base =
            if self.entries.iter().any(|e| {
                e.components.len() == 1 && e.components[0].eq_ignore_ascii_case("LOST.DIR")
            }) {
                "LOST.DIR.1".to_string()
            } else {
                "LOST.DIR".to_string()
            };
        // Directories first: those whose `..` is not another lost directory.
        let mut dir_heads = Vec::new();
        for &h in &heads {
            if let Ok(b) = self.img.read_meta(self.bpb.cluster_offset(h), cb) {
                if looks_like_dir(&b, h, fat32) {
                    let hi = if fat32 {
                        u32::from(u16le(&b, 52)) << 16
                    } else {
                        0
                    };
                    dir_heads.push((h, hi | u32::from(u16le(&b, 58))));
                }
            }
        }
        let dir_set: HashSet<u32> = dir_heads.iter().map(|d| d.0).collect();
        let (roots, children): (Vec<_>, Vec<_>) = dir_heads
            .iter()
            .partition(|(_, parent)| !dir_set.contains(parent));
        let mut n_dir = 0;
        let mut listed = 0usize;
        let mut made_base = false;
        for &(h, _) in roots.into_iter().chain(children) {
            let h = &h;
            if self.used.get(u64::from(*h)) || listed >= MAX_LOST || (self.cancel)() {
                continue;
            }
            if !made_base {
                self.lost_base(&base);
                made_base = true;
            }
            n_dir += 1;
            listed += 1;
            let comps = vec![base.clone(), format!("DIR{n_dir:04}")];
            let mut e = Entry::new(comps.clone(), EntryKind::Directory, Source::Fat);
            e.reconstructed = true;
            e.notes.push(
                "a directory found in clusters no other directory refers to (its parent was \
                 lost); its own name is unknown"
                    .into(),
            );
            self.dirs_seen.insert(*h);
            self.entries.push(e);
            self.dir(DirLoc::Chain(*h), &comps, 1, false, true);
        }
        let mut n_file = 0;
        let mut skipped = 0;
        for h in heads {
            if self.used.get(u64::from(h)) {
                continue;
            }
            if listed >= MAX_LOST || (self.cancel)() || self.full() {
                skipped += 1;
                continue;
            }
            if !made_base {
                self.lost_base(&base);
                made_base = true;
            }
            let ch = self.chain(h, max, true);
            n_file += 1;
            listed += 1;
            let size = ch.clusters.len() as u64 * cb;
            let mut e = Entry::new(
                vec![base.clone(), format!("FILE{n_file:04}.CHK")],
                EntryKind::File,
                Source::Fat,
            );
            e.reconstructed = true;
            e.size = Some(size);
            e.extents = extents_of(&ch.clusters, cb, size, |c| self.bpb.cluster_offset(c)).0;
            e.notes.push(format!(
                "lost cluster chain from cluster {h}: the FAT marks {} cluster(s) as used but no \
                 directory refers to them (the file's name and exact size are unknown)",
                ch.clusters.len()
            ));
            finish_status(&mut e, self.img, size);
            self.entries.push(e);
        }
        if listed > 0 || skipped > 0 {
            self.issues.push(Issue::new(
                Severity::Warning,
                "fat",
                None,
                format!(
                    "{n_file} lost cluster chain(s) and {n_dir} lost director(y/ies) listed under \
                     /{base}{}",
                    if skipped > 0 {
                        format!(" ({skipped} more not listed)")
                    } else {
                        String::new()
                    }
                ),
            ));
        }
    }

    fn lost_base(&mut self, base: &str) {
        let mut e = Entry::new(vec![base.to_string()], EntryKind::Directory, Source::Fat);
        e.reconstructed = true;
        e.notes
            .push("not on the volume: holds what the lost cluster scan found".into());
        self.entries.push(e);
    }
}

/// Test volumes (for this crate's and its users' tests).
#[doc(hidden)]
pub mod testimg;
#[cfg(test)]
mod tests;
