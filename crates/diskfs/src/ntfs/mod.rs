// SPDX-License-Identifier: GPL-3.0-or-later
//! NTFS, read-only and damage-aware: every file with its clusters and whether
//! they were rescued, alternate data streams, hard links, compressed (LZNT1)
//! and sparse files, symbolic links and junctions, files whose MFT records
//! lie in unrescued areas (named from their directory's index), records found
//! outside the known MFT, and deleted files whose MFT records survive.
//!
//! Provenance: written from public documentation only: the Linux-NTFS
//! project's "NTFS Documentation" (R. Russon, Y. Fledel; documentation, not
//! code); J. Metz, "New Technologies File System (NTFS)" (libyal format
//! documentation, not libfsntfs); B. Carrier, *File System Forensic Analysis*
//! (Addison-Wesley 2005), ch. 11-13; Microsoft Learn pages on the Master File
//! Table, FILE_RECORD_SEGMENT_HEADER, ATTRIBUTE_RECORD_HEADER,
//! MULTI_SECTOR_HEADER, FILE_NAME, STANDARD_INFORMATION, reparse point tags,
//! file attribute constants, sparse files and file compression;
//! [MS-XCA] 2.5 (LZNT1). Behaviour was compared against ntfs-3g/ntfsprogs
//! 2022.10.3 used only as black boxes (mkntfs, ntfs-3g mounts of our own
//! image files, ntfsundelete). No file system implementation was read.
//!
//! How it reads a volume:
//! 1. The boot sector (or its backup in the last sector) gives the cluster
//!    and record sizes and where $MFT and $MFTMirr start.
//! 2. $MFT's own record (record 0, from $MFTMirr if unreadable) gives the
//!    runs of the whole MFT, following its attribute list if it has one.
//! 3. Every MFT record is read (fixups checked), extension records are joined
//!    to their base records, and the tree is built from the parent references
//!    in each record's $FILE_NAME, not from the directory indexes, so a
//!    damaged index loses nothing.
//! 4. If MFT records are unreadable or the MFT's run list is incomplete, the
//!    rest of the volume is scanned for `FILE` records (with valid fixups and
//!    record numbers) that fill the gaps, and the directory indexes are read to
//!    name the files whose records are lost.
//! 5. Deleted files are records whose in-use flag is clear; their clusters are
//!    checked against $Bitmap to say how likely the data is still there.

pub mod boot;
pub mod index;
pub mod lznt1;
pub mod record;
mod util;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek};

use drivesalvage_discfs::report::{file_damage, join_path};
use drivesalvage_discfs::{
    BadRanges, ByteRange, DiscImage, Entry, EntryKind, Extent, Issue, ReadError, Recovery,
    Severity, Source, Status, Summary,
};

use crate::{FsKind, FsOptions, FsReport};
use boot::Boot;
use record::{ref_num, ref_seq, ty, Body, FileName, Record, Run};

const AREA: &str = "ntfs";
/// MFT records read per batch.
const BATCH_BYTES: u64 = 1 << 20;
/// Most MFT records accepted (the format allows 2^32; this bounds memory
/// on corrupt volumes at about 1 GiB of bookkeeping).
const MAX_RECORDS: u64 = 1 << 26;
/// Largest compressed file decompressed into memory.
const MAX_SYNTH_FILE: u64 = 256 << 20;
/// Total decompressed bytes kept per volume.
const MAX_SYNTH_TOTAL: u64 = 1 << 30;
/// Bytes scanned at the end of the image for a backup boot sector.
const BACKUP_SCAN: u64 = 64 << 20;
/// Most issues of one kind listed one by one.
const MAX_LISTED: usize = 20;
/// Root directory record.
const ROOT: u64 = 5;
/// $Extend record.
const EXTEND: u64 = 11;

/// Reparse tags (Microsoft Learn, "Reparse Point Tags").
const TAG_SYMLINK: u32 = 0xA000_000C;
const TAG_MOUNT_POINT: u32 = 0xA000_0003;
const TAG_WOF: u32 = 0x8000_0017;
const TAG_DEDUP: u32 = 0x8000_0013;

/// File attribute flags in $STANDARD_INFORMATION (Microsoft Learn, "File
/// Attribute Constants").
const FA_HIDDEN: u32 = 0x2;
const FA_SYSTEM: u32 = 0x4;
const FA_ENCRYPTED: u32 = 0x4000;

/// Whether byte 0 of `img` starts an NTFS volume (or sector 0 is unreadable
/// and a backup boot sector sits at the end of the image).
pub fn probe<R: Read + Seek>(img: &mut DiscImage<R>) -> bool {
    find_boot(img).is_some()
}

/// Whether sector 0 itself holds the boot sector (not only the backup).
pub(crate) fn probe_primary<R: Read + Seek>(img: &mut DiscImage<R>) -> bool {
    matches!(find_boot(img), Some((_, BootFrom::Primary)))
}

/// Where the boot sector came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BootFrom {
    Primary,
    Backup(u64),
}

fn find_boot<R: Read + Seek>(img: &mut DiscImage<R>) -> Option<(Boot, BootFrom)> {
    match img.read_meta(0, 512) {
        Ok(b) => return boot::parse(&b).map(|b| (b, BootFrom::Primary)),
        Err(ReadError::Bad(_)) => {}
        Err(_) => return None,
    }
    // Sector 0 is unreadable: the backup is in the volume's last sector, at
    // the byte position `total_sectors * sector` it records itself.
    let size = img.size();
    let ok = |b: &Boot, pos: u64| b.total_sectors.checked_mul(b.sector) == Some(pos);
    for s in [512u64, 4096] {
        if size >= 2 * s {
            let pos = (size / s - 1) * s;
            if let Ok(b) = img.read_meta(pos, 512) {
                if let Some(b) = boot::parse(&b).filter(|b| ok(b, pos)) {
                    return Some((b, BootFrom::Backup(pos)));
                }
            }
        }
    }
    // The volume may end before the image does: look back from the end.
    let lo = size.saturating_sub(BACKUP_SCAN) / 512 * 512;
    let mut end = size / 512 * 512;
    while end > lo {
        let start = end.saturating_sub(1 << 20).max(lo);
        let buf = match img.read_meta(start, end - start) {
            Ok(b) => b,
            Err(_) => {
                end = start;
                continue;
            }
        };
        for i in (0..buf.len() / 512).rev() {
            let s = &buf[i * 512..i * 512 + 512];
            if &s[3..11] == b"NTFS    " {
                let pos = start + i as u64 * 512;
                if let Some(b) = boot::parse(s).filter(|b| ok(b, pos)) {
                    return Some((b, BootFrom::Backup(pos)));
                }
            }
        }
        end = start;
    }
    None
}

/// Read the volume.
pub fn analyze<R: Read + Seek>(img: &mut DiscImage<R>, opts: FsOptions) -> FsReport {
    let Some((b, from)) = find_boot(img) else {
        let msg = match img.read_meta(0, 512) {
            Err(e) => format!("boot sector {e}, and no backup boot sector was found"),
            Ok(_) => "not an NTFS boot sector".to_string(),
        };
        return crate::empty_report(
            FsKind::Ntfs,
            vec![Issue::new(Severity::Error, AREA, Some(0), msg)],
        );
    };
    let mut v = Vol::new(img, b, opts);
    if let BootFrom::Backup(pos) = from {
        v.issue(
            Severity::Warning,
            Some(pos),
            format!("boot sector unreadable; using the backup boot sector at byte {pos}"),
        );
    }
    v.run();
    v.report(from)
}

/// What one MFT slot holds.
#[derive(Debug)]
enum Slot {
    /// Not read yet / beyond the mapped MFT.
    Unmapped,
    /// In unrescued sectors.
    Unreadable(u64),
    /// No record (never used, or not a `FILE` record).
    Empty,
    /// A record.
    Rec(Box<Record>),
}

/// A data stream (or $I30 index allocation) of a file, joined across
/// extension records.
#[derive(Debug, Clone, Default)]
struct Stream {
    ty: u32,
    name: String,
    flags: u16,
    /// Resident value.
    resident: Option<Vec<u8>>,
    comp_unit: u8,
    size: u64,
    init: u64,
    runs: Vec<Run>,
    /// Parts of the run list are missing or malformed.
    gaps: bool,
}

/// A base record with what its extension records add.
#[derive(Debug, Default)]
struct Node {
    num: u64,
    seq: u16,
    in_use: bool,
    dir: bool,
    damaged_record: bool,
    reconstructed: bool,
    names: Vec<FileName>,
    si: Option<(u64, u32)>,
    streams: Vec<Stream>,
    reparse: Option<(u32, Option<String>)>,
    index_root: Option<Vec<u8>>,
    index_bitmap: Option<Vec<u8>>,
    /// Its attribute list names records that could not be read.
    missing: Vec<u64>,
}

impl Node {
    /// The names to list: Win32/POSIX ones, or the DOS ones when there are
    /// no others; one per (parent, name).
    fn links(&self) -> Vec<&FileName> {
        let long: Vec<&FileName> = self.names.iter().filter(|f| f.namespace != 2).collect();
        let pick = if long.is_empty() {
            self.names.iter().collect()
        } else {
            long
        };
        let mut seen = HashSet::new();
        pick.into_iter()
            .filter(|f| seen.insert((ref_num(f.parent), f.name.clone())))
            .collect()
    }

    fn mtime(&self) -> Option<String> {
        self.si
            .map(|s| s.0)
            .or_else(|| self.names.first().map(|f| f.mtime))
            .and_then(util::filetime)
    }
}

/// Where a part of a stream is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Piece {
    Disk(u64),
    Sparse,
    Unmapped,
}

/// Map bytes `[start, start + len)` of a stream with runs `runs` (sorted by
/// VCN) to pieces `(stream offset, length, where)`.
fn map_bytes(runs: &[Run], cluster: u64, start: u64, len: u64) -> Vec<(u64, u64, Piece)> {
    let mut out: Vec<(u64, u64, Piece)> = Vec::new();
    let end = start.saturating_add(len);
    let mut p = start;
    let mut i =
        runs.partition_point(|r| r.vcn.saturating_add(r.len).saturating_mul(cluster) <= start);
    while p < end {
        let (piece, until) = match runs.get(i) {
            Some(r) if r.vcn.saturating_mul(cluster) <= p => {
                i += 1;
                let rs = r.vcn.saturating_mul(cluster);
                let re = r.vcn.saturating_add(r.len).saturating_mul(cluster);
                if re <= p {
                    continue; // overlapping runs (garbage): skip
                }
                let w = match r.lcn {
                    Some(l) => Piece::Disk(l.saturating_mul(cluster).saturating_add(p - rs)),
                    None => Piece::Sparse,
                };
                (w, re)
            }
            Some(r) => (Piece::Unmapped, r.vcn.saturating_mul(cluster)),
            None => (Piece::Unmapped, end),
        };
        let n = until.min(end).saturating_sub(p);
        if n == 0 {
            break;
        }
        // Join with the previous piece when contiguous.
        let join = match (out.last(), piece) {
            (Some(l), Piece::Disk(d)) => {
                matches!(l.2, Piece::Disk(e) if e.saturating_add(l.1) == d)
            }
            (Some(l), w) => l.2 == w,
            (None, _) => false,
        };
        match out.last_mut() {
            Some(l) if join => l.1 += n,
            _ => out.push((p, n, piece)),
        }
        p += n;
    }
    out
}

struct Vol<'a, R> {
    img: &'a mut DiscImage<R>,
    b: Boot,
    opts: FsOptions,
    issues: Vec<Issue>,
    details: BTreeMap<String, String>,
    mft_runs: Vec<Run>,
    mft_runs_complete: bool,
    slots: Vec<Slot>,
    /// Disk position of records found by the scan.
    scanned: HashMap<u64, u64>,
    nodes: Vec<Node>,
    by_num: HashMap<u64, usize>,
    /// Names of unreadable records, from their parents' indexes.
    index_names: HashMap<u64, FileName>,
    bitmap: Option<(Vec<u8>, BadRanges)>,
    synth_total: u64,
    entries: Vec<Entry>,
    deleted: Vec<Entry>,
    label: Option<String>,
    version: Option<(u8, u8)>,
    metafiles: u64,
}

impl<'a, R: Read + Seek> Vol<'a, R> {
    fn new(img: &'a mut DiscImage<R>, b: Boot, opts: FsOptions) -> Self {
        Vol {
            img,
            b,
            opts,
            issues: Vec::new(),
            details: BTreeMap::new(),
            mft_runs: Vec::new(),
            mft_runs_complete: false,
            slots: Vec::new(),
            scanned: HashMap::new(),
            nodes: Vec::new(),
            by_num: HashMap::new(),
            index_names: HashMap::new(),
            bitmap: None,
            synth_total: 0,
            entries: Vec::new(),
            deleted: Vec::new(),
            label: None,
            version: None,
            metafiles: 0,
        }
    }

    fn issue(&mut self, sev: Severity, pos: Option<u64>, msg: impl Into<String>) {
        let sector = pos.map(|p| p / self.b.sector);
        self.issues.push(Issue::new(sev, AREA, sector, msg));
    }

    fn clusters(&self) -> u64 {
        self.b.clusters()
    }

    /// Most MFT records this volume and image can hold.
    fn max_records(&self) -> u64 {
        let bytes = self.b.size().min(self.img.size());
        (bytes / self.b.record).min(MAX_RECORDS)
    }

    fn run(&mut self) {
        if self.img.size() < self.b.size() {
            let (i, v) = (self.img.size(), self.b.size());
            self.issue(
                Severity::Warning,
                None,
                format!("the image ({i} bytes) ends before the volume ({v} bytes)"),
            );
        }
        self.locate_mft();
        self.read_mft();
        let lost = self.lost_slots();
        if lost > 0 || !self.mft_runs_complete {
            self.scan_for_records();
        }
        self.build_nodes();
        self.volume_info();
        if self.lost_slots() > 0 {
            self.read_indexes();
        }
        if self.opts.deleted {
            self.read_bitmap();
        }
        self.make_entries();
    }

    fn lost_slots(&self) -> usize {
        self.slots
            .iter()
            .filter(|s| matches!(s, Slot::Unreadable(_) | Slot::Unmapped))
            .count()
    }

    // ---- MFT location -------------------------------------------------

    /// Read one record at the disk pieces `pieces`; `Err` with the first bad
    /// position when unreadable.
    fn read_pieces(&mut self, pieces: &[(u64, u64, Piece)]) -> Result<Vec<u8>, u64> {
        let mut out = Vec::new();
        for &(_, n, w) in pieces {
            match w {
                Piece::Disk(d) => match self.img.read_meta(d, n) {
                    Ok(b) => out.extend_from_slice(&b),
                    Err(ReadError::Bad(r)) => return Err(r.first().map_or(d, |r| r.start)),
                    Err(_) => return Err(d),
                },
                _ => return Err(u64::MAX),
            }
        }
        Ok(out)
    }

    fn record_at(&mut self, pos: u64) -> Option<Record> {
        let mut buf = self.img.read_meta(pos, self.b.record).ok()?;
        record::parse(&mut buf, self.clusters()).ok()
    }

    fn locate_mft(&mut self) {
        let cl = self.b.cluster;
        let main = self.b.mft_lcn * cl;
        let mirr = self.b.mirr_lcn * cl;
        let mut rec0 = self.record_at(main).filter(|r| r.in_use());
        if rec0.is_none() {
            rec0 = self.record_at(mirr).filter(|r| r.in_use());
            if rec0.is_some() {
                self.issue(
                    Severity::Warning,
                    Some(main),
                    "$MFT's own record is unreadable; using its copy in $MFTMirr",
                );
            } else {
                self.issue(
                    Severity::Error,
                    Some(main),
                    "$MFT's own record and its copy in $MFTMirr are unreadable: \
                     the MFT is rebuilt by scanning the volume for file records",
                );
                return;
            }
        }
        let Some(rec0) = rec0 else { return };
        let mut frags: Vec<record::NonResident> = Vec::new();
        let mut al = None;
        for a in &rec0.attrs {
            match (&a.body, a.ty) {
                (Body::NonResident(nr), ty::DATA) if a.name.is_empty() => frags.push(nr.clone()),
                (Body::Resident { value, .. }, ty::ATTRIBUTE_LIST) => al = Some(value.clone()),
                _ => {}
            }
        }
        let Some(first) = frags.iter().find(|f| f.start_vcn == 0).cloned() else {
            self.issue(
                Severity::Error,
                Some(main),
                "$MFT's record has no $DATA attribute",
            );
            return;
        };
        self.mft_runs = first.runs.clone();
        // A fragmented MFT continues in extension records named by the
        // attribute list; they are read through the runs known so far.
        if let Some(al) = al {
            let ext: Vec<u64> = record::attr_list(&al)
                .into_iter()
                .filter(|(t, vcn, r, n)| {
                    *t == ty::DATA && n.is_empty() && *vcn > 0 && ref_num(*r) != 0
                })
                .map(|(_, _, r, _)| ref_num(r))
                .collect();
            let mut pending: Vec<u64> = ext;
            for _ in 0..64 {
                let mut progress = false;
                let mut still = Vec::new();
                for n in pending {
                    let pieces = map_bytes(&self.mft_runs, cl, n * self.b.record, self.b.record);
                    let rec = self
                        .read_pieces(&pieces)
                        .ok()
                        .and_then(|mut b| record::parse(&mut b, self.clusters()).ok());
                    match rec {
                        Some(r) => {
                            progress = true;
                            for a in r.attrs {
                                if let (Body::NonResident(nr), ty::DATA) = (a.body, a.ty) {
                                    if a.name.is_empty() {
                                        frags.push(nr);
                                    }
                                }
                            }
                            self.mft_runs = merge_runs(&frags).0;
                        }
                        None => still.push(n),
                    }
                }
                pending = still;
                if pending.is_empty() || !progress {
                    break;
                }
            }
            for n in &pending {
                let n = *n;
                self.issue(
                    Severity::Error,
                    None,
                    format!("$MFT extension record {n} is unreadable: part of the MFT cannot be located"),
                );
            }
        }
        let (runs, gaps) = merge_runs(&frags);
        self.mft_runs = runs;
        let mapped: u64 = self.mft_runs.iter().map(|r| r.len).sum();
        let need = first.size.div_ceil(cl);
        self.mft_runs_complete = !gaps && first.runs_ok && mapped >= need;
        let max = self.max_records();
        let count = (first.size / self.b.record).min(max);
        if first.size / self.b.record > max {
            self.issue(
                Severity::Warning,
                Some(main),
                format!(
                    "$MFT claims {} records; only the first {max} are read",
                    first.size / self.b.record
                ),
            );
        }
        self.slots = (0..count).map(|_| Slot::Unmapped).collect();
        if !self.mft_runs_complete {
            self.issue(
                Severity::Error,
                Some(main),
                "the MFT's run list is incomplete: records beyond it are looked for by scanning",
            );
        }
    }

    // ---- MFT records --------------------------------------------------

    fn read_mft(&mut self) {
        let rs = self.b.record;
        let per = (BATCH_BYTES / rs).max(1);
        let count = self.slots.len() as u64;
        let mut n = 0u64;
        while n < count {
            let k = per.min(count - n);
            let pieces = map_bytes(&self.mft_runs, self.b.cluster, n * rs, k * rs);
            let batch = if pieces.iter().all(|p| matches!(p.2, Piece::Disk(_))) {
                self.read_pieces(&pieces).ok()
            } else {
                None
            };
            match batch {
                Some(buf) => {
                    for (i, chunk) in buf.chunks_exact(rs as usize).enumerate() {
                        self.slots[(n + i as u64) as usize] = parse_slot(chunk, self.clusters());
                    }
                }
                None => {
                    for j in n..n + k {
                        let pieces = map_bytes(&self.mft_runs, self.b.cluster, j * rs, rs);
                        if pieces.iter().any(|p| !matches!(p.2, Piece::Disk(_))) {
                            continue; // stays Unmapped
                        }
                        self.slots[j as usize] = match self.read_pieces(&pieces) {
                            Ok(buf) => parse_slot(&buf, self.clusters()),
                            Err(pos) => Slot::Unreadable(pos),
                        };
                    }
                }
            }
            n += k;
        }
        // Report the unreadable ranges of the MFT.
        let mut ranges: Vec<(u64, u64, u64)> = Vec::new(); // first, last, pos
        for (i, s) in self.slots.iter().enumerate() {
            if let Slot::Unreadable(pos) = s {
                let i = i as u64;
                match ranges.last_mut() {
                    Some(r) if r.1 + 1 == i => r.1 = i,
                    _ => ranges.push((i, i, *pos)),
                }
            }
        }
        let total: u64 = ranges.iter().map(|r| r.1 - r.0 + 1).sum();
        if total > 0 {
            self.issue(
                Severity::Error,
                ranges.first().map(|r| r.2),
                format!(
                    "{total} MFT record(s) lie in unrescued areas; files they describe are \
                     named from their folder's index where possible"
                ),
            );
            for &(a, z, pos) in ranges.iter().take(MAX_LISTED) {
                self.issue(
                    Severity::Info,
                    Some(pos),
                    format!("MFT records {a}..={z} unreadable"),
                );
            }
        }
    }

    /// Scan the volume outside the known MFT runs for `FILE` records whose
    /// fixups check and whose header names their record number; they fill
    /// slots that could not be read.
    fn scan_for_records(&mut self) {
        let rs = self.b.record;
        let cl = self.b.cluster;
        let step = rs.min(cl);
        let vol = self.b.size().min(self.img.size());
        let mut skip: Vec<(u64, u64)> = self
            .mft_runs
            .iter()
            .filter_map(|r| r.lcn.map(|l| (l * cl, (l + r.len) * cl)))
            .collect();
        skip.sort_unstable();
        let chunk = (4u64 << 20) / step * step;
        let mut pos = 0u64;
        let mut found = 0u64;
        let mut used = 0u64;
        while pos < vol {
            let end = (pos + chunk).min(vol);
            let buf = self.img.read_meta(pos, end - pos).ok();
            let mut off = pos;
            while off + rs <= end {
                let sig = match &buf {
                    Some(b) => &b[(off - pos) as usize..(off - pos) as usize + 4] == b"FILE",
                    None => true,
                };
                if sig && !skip.iter().any(|&(a, z)| off >= a && off < z) {
                    let rec = match &buf {
                        Some(b) => {
                            let mut r = b[(off - pos) as usize..(off - pos + rs) as usize].to_vec();
                            record::parse(&mut r, self.clusters()).ok()
                        }
                        None => self.record_at(off),
                    };
                    if let Some(r) = rec.filter(|r| !r.torn && !r.truncated) {
                        if let Some(n) = r.number.filter(|&n| n < MAX_RECORDS) {
                            found += 1;
                            if self.place_scanned(n, r, off) {
                                used += 1;
                            }
                        }
                    }
                }
                off += step;
            }
            pos = end;
        }
        self.details
            .insert("scan_records_found".into(), found.to_string());
        self.issue(
            Severity::Info,
            None,
            format!(
                "scanned the volume for file records outside the MFT: {found} found, {used} \
                 used in place of unreadable MFT records"
            ),
        );
    }

    fn place_scanned(&mut self, n: u64, r: Record, pos: u64) -> bool {
        let max = self.max_records();
        if n >= max {
            return false;
        }
        let n = n as usize;
        if n >= self.slots.len() {
            // Grow the table only within reason (a stray record number must
            // not allocate gigabytes).
            if self.mft_runs_complete || n >= (1 << 24) {
                return false;
            }
            self.slots.resize_with(n + 1, || Slot::Unmapped);
        }
        let replace = match &self.slots[n] {
            Slot::Unreadable(_) | Slot::Unmapped => true,
            // Two candidates for a lost slot: keep the newer one (in use wins).
            Slot::Rec(old) => self.scanned.contains_key(&(n as u64)) && !old.in_use() && r.in_use(),
            Slot::Empty => false,
        };
        if replace {
            self.slots[n] = Slot::Rec(Box::new(r));
            self.scanned.insert(n as u64, pos);
        }
        replace
    }

    // ---- Nodes --------------------------------------------------------

    fn build_nodes(&mut self) {
        // Extension records by base record number.
        let mut ext: HashMap<u64, Vec<usize>> = HashMap::new();
        let mut torn = Vec::new();
        for (i, s) in self.slots.iter().enumerate() {
            if let Slot::Rec(r) = s {
                if r.base != 0 {
                    ext.entry(ref_num(r.base)).or_default().push(i);
                }
                if r.torn && r.in_use() {
                    torn.push(i as u64);
                }
            }
        }
        if !torn.is_empty() {
            let n = torn.len();
            let list: Vec<String> = torn.iter().take(MAX_LISTED).map(u64::to_string).collect();
            self.issue(
                Severity::Warning,
                None,
                format!(
                    "{n} MFT record(s) failed their update-sequence check (torn writes), \
                     their contents may be inconsistent: {}",
                    list.join(", ")
                ),
            );
        }
        let mut in_use_count = 0u64;
        let mut ext_joined = 0u64;
        for i in 0..self.slots.len() {
            let Slot::Rec(r) = &self.slots[i] else {
                continue;
            };
            if r.base != 0 {
                continue;
            }
            if r.in_use() {
                in_use_count += 1;
            }
            let exts = ext.get(&(i as u64)).map(Vec::as_slice).unwrap_or(&[]);
            let mut parts: Vec<&Record> = vec![r];
            for &j in exts {
                if let Slot::Rec(e) = &self.slots[j] {
                    let s = ref_seq(e.base);
                    let seq_ok =
                        s == 0 || s == r.seq || (!r.in_use() && s.wrapping_add(1) == r.seq);
                    if e.in_use() == r.in_use() && seq_ok {
                        parts.push(e);
                    }
                }
            }
            ext_joined += parts.len() as u64 - 1;
            let mut node = make_node(i as u64, &parts, self.scanned.contains_key(&(i as u64)));
            // Records the attribute list names but that could not be read.
            if let Some(al) = attribute_list(r) {
                for (_, _, rf, _) in al {
                    let n = ref_num(rf);
                    let have = n == i as u64 || exts.contains(&(n as usize));
                    if !have && !node.missing.contains(&n) {
                        node.missing.push(n);
                    }
                }
            }
            self.by_num.insert(i as u64, self.nodes.len());
            self.nodes.push(node);
        }
        self.details
            .insert("mft_records_in_use".into(), in_use_count.to_string());
        self.details
            .insert("extension_records".into(), ext_joined.to_string());
    }

    fn volume_info(&mut self) {
        let Some(&i) = self.by_num.get(&3) else {
            self.issue(
                Severity::Warning,
                None,
                "$Volume (MFT record 3) is unreadable",
            );
            return;
        };
        let n = &self.nodes[i];
        self.label = n
            .streams
            .iter()
            .find(|s| s.ty == ty::VOLUME_NAME)
            .and_then(|s| {
                let v = s.resident.as_ref()?;
                util::utf16(v, 0, v.len() / 2)
            });
        self.version = n
            .streams
            .iter()
            .find(|s| s.ty == ty::VOLUME_INFORMATION)
            .and_then(|s| {
                let v = s.resident.as_ref()?;
                Some((*v.get(8)?, *v.get(9)?))
            });
        let dirty = n
            .streams
            .iter()
            .find(|s| s.ty == ty::VOLUME_INFORMATION)
            .and_then(|s| util::le16(s.resident.as_ref()?, 0x0A))
            .is_some_and(|f| f & 1 != 0);
        if dirty {
            self.issue(
                Severity::Info,
                None,
                "the volume is marked dirty (not cleanly unmounted): the newest changes may be incomplete",
            );
        }
    }

    // ---- Indexes (only when records are lost) ---------------------------

    fn read_indexes(&mut self) {
        let lost: HashSet<u64> = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| matches!(s, Slot::Unreadable(_) | Slot::Unmapped))
            .map(|(i, _)| i as u64)
            .collect();
        let mut named = 0u64;
        let mut budget: u64 = (self.img.size() / self.b.index).clamp(1024, 1 << 22);
        for k in 0..self.nodes.len() {
            let n = &self.nodes[k];
            if !n.in_use || !n.dir {
                continue;
            }
            let mut found = Vec::new();
            if let Some(v) = &n.index_root {
                index::root_entries(v, &mut found);
            }
            let alloc = n
                .streams
                .iter()
                .find(|s| s.ty == ty::INDEX_ALLOCATION && s.name == "$I30")
                .cloned();
            let bitmap = n.index_bitmap.clone();
            let dir_ref = (n.num & 0xFFFF_FFFF_FFFF) | (u64::from(n.seq) << 48);
            if let Some(s) = alloc {
                let bs = self.b.index;
                let blocks = (s.size / bs).min(1 << 20);
                for i in 0..blocks {
                    // A global budget, so corrupt index sizes cannot make
                    // this read the volume over and over.
                    if budget == 0 {
                        break;
                    }
                    budget -= 1;
                    if let Some(bm) = &bitmap {
                        let used = bm
                            .get((i / 8) as usize)
                            .is_some_and(|b| b & (1 << (i % 8)) != 0);
                        if !used {
                            continue;
                        }
                    }
                    let pieces = map_bytes(&s.runs, self.b.cluster, i * bs, bs);
                    if let Ok(mut buf) = self.read_pieces(&pieces) {
                        index::indx_entries(&mut buf, &mut found);
                    }
                }
            }
            for (r, f) in found {
                let num = ref_num(r);
                if !lost.contains(&num) || ref_num(f.parent) != ref_num(dir_ref) {
                    continue;
                }
                match self.index_names.get(&num) {
                    Some(old) if old.namespace != 2 || f.namespace == 2 => {}
                    _ => {
                        if !self.index_names.contains_key(&num) {
                            named += 1;
                        }
                        self.index_names.insert(num, f);
                    }
                }
            }
        }
        if named > 0 {
            self.issue(
                Severity::Info,
                None,
                format!("{named} file(s) with unreadable MFT records were named from their folder's index"),
            );
        }
    }

    // ---- $Bitmap ------------------------------------------------------

    fn read_bitmap(&mut self) {
        let Some(&i) = self.by_num.get(&6) else {
            self.issue(
                Severity::Warning,
                None,
                "$Bitmap (MFT record 6) is unreadable: deleted files' clusters cannot be checked",
            );
            return;
        };
        let Some(s) = self.nodes[i]
            .streams
            .iter()
            .find(|s| s.ty == ty::DATA && s.name.is_empty())
            .cloned()
        else {
            return;
        };
        let want = self
            .clusters()
            .min(self.img.size() / self.b.cluster + 1)
            .div_ceil(8);
        let size = s.size.min(want);
        let mut out = vec![0u8; size as usize];
        let mut bad = Vec::new();
        if let Some(v) = &s.resident {
            let n = v.len().min(out.len());
            out[..n].copy_from_slice(&v[..n]);
        } else {
            let mut p = 0u64;
            while p < size {
                let n = BATCH_BYTES.min(size - p);
                for (so, len, w) in map_bytes(&s.runs, self.b.cluster, p, n) {
                    let ok = match w {
                        Piece::Disk(d) => match self.img.read_meta(d, len) {
                            Ok(b) => {
                                out[so as usize..(so + len) as usize].copy_from_slice(&b);
                                true
                            }
                            Err(_) => false,
                        },
                        Piece::Sparse => true,
                        Piece::Unmapped => false,
                    };
                    if !ok {
                        bad.push(ByteRange::new(so, so + len));
                    }
                }
                p += n;
            }
        }
        if !bad.is_empty() {
            self.issue(
                Severity::Warning,
                None,
                "parts of $Bitmap are unreadable: deleted files there are rated at best 'partial'",
            );
        }
        if size < want {
            bad.push(ByteRange::new(size, want));
        }
        self.bitmap = Some((out, BadRanges::from_ranges(bad)));
    }

    /// (allocated, free, unknown) clusters among `runs` (sparse runs skipped).
    fn cluster_use(&self, runs: &[Run]) -> (u64, u64, u64) {
        let Some((bm, bad)) = &self.bitmap else {
            let n = runs.iter().filter(|r| r.lcn.is_some()).map(|r| r.len).sum();
            return (0, 0, n);
        };
        let (mut a, mut f, mut u) = (0, 0, 0);
        for r in runs {
            let Some(l) = r.lcn else { continue };
            let end = l.saturating_add(r.len);
            let known = end.min(bm.len() as u64 * 8);
            // Clusters past the bitmap: unknown (a corrupt run or bitmap).
            u += end - known.max(l);
            for c in l..known {
                let byte = c / 8;
                if bad.overlaps(byte, byte + 1) {
                    u += 1;
                } else if bm
                    .get(byte as usize)
                    .is_some_and(|b| b & (1 << (c % 8)) != 0)
                {
                    a += 1;
                } else {
                    f += 1;
                }
            }
        }
        (a, f, u)
    }

    // ---- Paths --------------------------------------------------------

    /// The path of directory `num` (reference sequence `seq`): components and
    /// whether it is an orphan; `None` for NTFS metafiles ($Extend etc.).
    fn dir_path(&self, num: u64, seq: u16, deleted_ok: bool) -> Option<(Vec<String>, bool)> {
        let mut names: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        let (mut num, mut seq) = (num, seq);
        let orphan = loop {
            if num == ROOT {
                break false;
            }
            if num == EXTEND || (num < 16 && num != ROOT) {
                return None;
            }
            if !seen.insert(num) || names.len() > 1024 {
                break true;
            }
            let parent = match self.by_num.get(&num).map(|&i| &self.nodes[i]) {
                Some(n) => {
                    let seq_ok =
                        seq == 0 || seq == n.seq || (!n.in_use && seq.wrapping_add(1) == n.seq);
                    if !n.dir || !seq_ok || (!n.in_use && !deleted_ok) {
                        break true;
                    }
                    let Some(l) = n.links().first().copied() else {
                        break true;
                    };
                    names.push(l.name.clone());
                    l.parent
                }
                None => match self.index_names.get(&num) {
                    Some(f) => {
                        names.push(f.name.clone());
                        f.parent
                    }
                    None => break true,
                },
            };
            num = ref_num(parent);
            seq = ref_seq(parent);
        };
        names.reverse();
        if orphan {
            names.insert(0, "$Orphans".to_string());
        }
        Some((names, orphan))
    }

    // ---- Entries ------------------------------------------------------

    fn make_entries(&mut self) {
        let mut orphans = false;
        let mut del_orphans = false;
        for k in 0..self.nodes.len() {
            let n = &self.nodes[k];
            if n.num < 16 || (!n.in_use && !self.opts.deleted) {
                if n.num < 16 && n.in_use {
                    self.metafiles += 1;
                }
                continue;
            }
            let deleted = !n.in_use;
            let links: Vec<FileName> = n.links().into_iter().cloned().collect();
            if links.is_empty() {
                // An in-use base record without a name: an extension of a
                // lost record, or damaged. Deleted ones are skipped.
                // Records 16-23 are reserved by Windows and may be marked in use.
                if !deleted && n.num >= 24 && !n.streams.is_empty() {
                    let name = format!("record {}", n.num);
                    let comps = vec!["$Orphans".to_string(), name];
                    orphans = true;
                    self.node_entries(k, comps, true, 0, 1);
                }
                continue;
            }
            let total = if n.dir { 1 } else { links.len() };
            for (li, l) in links.iter().take(total).enumerate() {
                let Some((mut comps, orphan)) =
                    self.dir_path(ref_num(l.parent), ref_seq(l.parent), deleted)
                else {
                    if !deleted {
                        self.metafiles += 1;
                    }
                    break;
                };
                comps.push(l.name.clone());
                if orphan {
                    if deleted {
                        del_orphans = true;
                    } else {
                        orphans = true;
                    }
                }
                self.node_entries(k, comps, orphan, li, total);
            }
        }
        // Files whose records are lost but whose folder's index names them.
        let mut lost: Vec<(u64, FileName)> = self
            .index_names
            .iter()
            .map(|(k, v)| (*k, v.clone()))
            .collect();
        lost.sort_by_key(|x| x.0);
        for (num, f) in lost {
            let Some((mut comps, orphan)) =
                self.dir_path(ref_num(f.parent), ref_seq(f.parent), false)
            else {
                continue;
            };
            orphans |= orphan;
            comps.push(f.name.clone());
            let dir = f.flags & record::FN_DIRECTORY != 0;
            let mut e = Entry::new(
                comps,
                if dir {
                    EntryKind::Directory
                } else {
                    EntryKind::File
                },
                Source::Ntfs,
            );
            e.mtime = util::filetime(f.mtime);
            e.reconstructed = true;
            e.notes.push(format!(
                "MFT record {num} is unreadable; name, size and time from the folder's index"
            ));
            if !dir {
                e.size = Some(f.size);
                e.set_unknown(format!(
                    "MFT record {num} lies in an unrescued area: the file's data cannot be located"
                ));
            }
            self.entries.push(e);
        }
        if orphans {
            let mut e = Entry::new(vec!["$Orphans".into()], EntryKind::Directory, Source::Ntfs);
            e.reconstructed = true;
            e.notes
                .push("files and folders whose parent folder is unknown".into());
            self.entries.push(e);
        }
        if del_orphans {
            let mut e = Entry::new(vec!["$Orphans".into()], EntryKind::Directory, Source::Ntfs);
            e.deleted = true;
            e.reconstructed = true;
            e.notes
                .push("deleted files and folders whose parent folder is unknown".into());
            self.deleted.push(e);
        }
        self.entries.sort_by(|a, b| a.components.cmp(&b.components));
        self.deleted.sort_by(|a, b| a.components.cmp(&b.components));
    }

    /// The entries of node `k` at path `comps` (its `li`-th of `total` names).
    fn node_entries(
        &mut self,
        k: usize,
        comps: Vec<String>,
        orphan: bool,
        li: usize,
        total: usize,
    ) {
        let n = &self.nodes[k];
        let deleted = !n.in_use;
        let num = n.num;
        let mut base = Entry::new(comps.clone(), EntryKind::File, Source::Ntfs);
        base.mtime = n.mtime();
        base.deleted = deleted;
        base.reconstructed = orphan || n.reconstructed;
        if orphan {
            base.notes.push("parent folder unknown".into());
        }
        if n.reconstructed {
            base.notes
                .push(format!("MFT record {num} found by scanning the volume"));
        }
        if n.damaged_record {
            base.notes.push(format!(
                "MFT record {num} is damaged (torn write or bad attribute)"
            ));
        }
        if !n.missing.is_empty() {
            let m: Vec<String> = n.missing.iter().map(u64::to_string).collect();
            base.notes.push(format!(
                "extension MFT record(s) {} unreadable",
                m.join(", ")
            ));
        }
        let fa = n.si.map_or(0, |s| s.1);
        if fa & FA_HIDDEN != 0 {
            base.notes.push("hidden".into());
        }
        if fa & FA_SYSTEM != 0 {
            base.notes.push("system".into());
        }
        if total > 1 {
            base.notes.push(format!("hard link {} of {total}", li + 1));
        }
        let mut out = Vec::new();
        // Symbolic links and junctions.
        if let Some((tag, target)) = &n.reparse {
            if matches!(*tag, TAG_SYMLINK | TAG_MOUNT_POINT) {
                let mut e = base.clone();
                e.kind = EntryKind::Symlink;
                let what = if *tag == TAG_SYMLINK {
                    "symbolic link"
                } else {
                    "junction"
                };
                e.notes.push(match target {
                    Some(t) => format!("{what} to {t}"),
                    None => what.to_string(),
                });
                out.push(e);
                self.push(out, deleted);
                return;
            }
        }
        let streams: Vec<Stream> = n
            .streams
            .iter()
            .filter(|s| s.ty == ty::DATA)
            .cloned()
            .collect();
        // Interix (Services for UNIX) special files, which ntfs-3g also
        // writes: system files whose data starts with a magic.
        let unnamed = streams.iter().find(|s| s.name.is_empty());
        if let Some(v) = unnamed
            .and_then(|s| s.resident.as_ref())
            .filter(|_| fa & FA_SYSTEM != 0)
        {
            if let Some(kind) = interix(v) {
                let mut e = base.clone();
                match kind {
                    Ok(target) => {
                        e.kind = EntryKind::Symlink;
                        e.notes.push(format!("symbolic link (Interix) to {target}"));
                    }
                    Err(what) => {
                        e.kind = EntryKind::Other;
                        e.notes.push(what.to_string());
                    }
                }
                self.push(vec![e], deleted);
                return;
            }
        }
        let is_dir = n.dir;
        let reparse = n.reparse.clone();
        let missing = !n.missing.is_empty();
        let damaged_record = n.damaged_record;
        let efs = fa & FA_ENCRYPTED != 0;
        if is_dir {
            let mut e = base.clone();
            e.kind = EntryKind::Directory;
            if deleted {
                e.recovery = None;
            }
            out.push(e);
        } else if !streams.iter().any(|s| s.name.is_empty()) {
            let mut e = base.clone();
            e.set_unknown(if missing {
                "its data attribute is in an unreadable extension MFT record"
            } else {
                "no data attribute recorded"
            });
            if deleted {
                e.recovery = Some(Recovery::Poor);
            }
            out.push(e);
        }
        for s in &streams {
            if is_dir && s.name.is_empty() {
                continue;
            }
            let mut e = base.clone();
            if !s.name.is_empty() {
                if let Some(last) = e.components.last_mut() {
                    *last = format!("{last}:{}", s.name);
                }
                e.path = join_path(&e.components);
                e.notes.push("alternate data stream".into());
            }
            self.stream_data(&mut e, s, efs || s.flags & record::ATTR_ENCRYPTED != 0);
            if s.name.is_empty() {
                if let Some((tag, _)) = &reparse {
                    match *tag {
                        TAG_WOF => e.set_unknown(
                            "compressed by Windows (WOF/CompactOS, XPRESS or LZX): not supported",
                        ),
                        TAG_DEDUP => {
                            e.set_unknown("stored by Windows Data Deduplication: not supported")
                        }
                        t => e.notes.push(format!("reparse point tag {t:#010x}")),
                    }
                }
            }
            if deleted {
                e.recovery = Some(self.recovery(s, damaged_record || missing));
            }
            out.push(e);
        }
        self.push(out, deleted);
    }

    fn push(&mut self, v: Vec<Entry>, deleted: bool) {
        if deleted {
            self.deleted.extend(v);
        } else {
            self.entries.extend(v);
        }
    }

    fn recovery(&self, s: &Stream, damaged: bool) -> Recovery {
        if s.resident.is_some() {
            return if damaged {
                Recovery::Partial
            } else {
                Recovery::Good
            };
        }
        if s.size == 0 {
            return Recovery::Good;
        }
        if s.runs.iter().all(|r| r.lcn.is_none()) {
            return Recovery::Poor;
        }
        let (a, f, u) = self.cluster_use(&s.runs);
        if f == 0 && u == 0 {
            Recovery::Poor
        } else if a == 0 && u == 0 && !damaged && !s.gaps {
            Recovery::Good
        } else {
            Recovery::Partial
        }
    }

    /// Extents, size and status of stream `s` into `e`.
    fn stream_data(&mut self, e: &mut Entry, s: &Stream, encrypted: bool) {
        e.size = Some(s.size);
        if let Some(v) = &s.resident {
            let n = (v.len() as u64).min(s.size);
            e.synthetic = v[..n as usize].to_vec();
            if n > 0 {
                e.extents.push(Extent::synthetic(0, n));
            }
            e.notes.push("stored inside its MFT record".into());
            if encrypted {
                e.notes.push("encrypted (EFS)".into());
                e.set_unknown("encrypted (EFS): not decrypted");
            }
            return;
        }
        if encrypted {
            e.notes.push("encrypted (EFS)".into());
            e.set_unknown("encrypted (EFS): not decrypted");
            return;
        }
        let mut extra: Vec<ByteRange> = Vec::new();
        let compressed = s.flags & record::ATTR_COMPRESSED != 0 && s.comp_unit != 0;
        if compressed {
            e.notes.push("compressed (NTFS LZNT1)".into());
            if s.size > MAX_SYNTH_FILE || self.synth_total.saturating_add(s.size) > MAX_SYNTH_TOTAL
            {
                e.set_unknown(format!(
                    "compressed file larger than the in-memory decompression limit ({} MiB per file, {} MiB per volume)",
                    MAX_SYNTH_FILE >> 20,
                    MAX_SYNTH_TOTAL >> 20
                ));
                return;
            }
            self.compressed(e, s, &mut extra);
        } else {
            if s.flags & record::ATTR_SPARSE != 0 {
                e.notes.push("sparse".into());
            }
            let init = s.init.min(s.size);
            for (so, len, w) in map_bytes(&s.runs, self.b.cluster, 0, init) {
                match w {
                    Piece::Disk(d) => e.extents.push(Extent::data(so, d, len)),
                    Piece::Sparse => e.extents.push(Extent::sparse(so, len)),
                    Piece::Unmapped => {
                        e.extents.push(Extent::sparse(so, len));
                        extra.push(ByteRange::new(so, so + len));
                    }
                }
            }
            if init < s.size {
                e.extents.push(Extent::sparse(init, s.size - init));
            }
        }
        if s.gaps || !extra.is_empty() {
            e.notes.push("part of the run list is missing".into());
        }
        let mut bad = file_damage(&e.extents, &*self.img);
        bad.extend(extra);
        let bad = BadRanges::from_ranges(bad).ranges().to_vec();
        e.status = if bad.is_empty() {
            Status::Intact
        } else {
            Status::Damaged {
                bad_bytes: bad.iter().map(ByteRange::len).sum(),
                bad_byte_ranges: bad,
            }
        };
    }

    /// A compressed stream: compression units stored whole are data extents,
    /// empty units sparse, compressed units decompressed into
    /// [`Entry::synthetic`]. Units that cannot be read or decompressed go to
    /// `bad`.
    fn compressed(&mut self, e: &mut Entry, s: &Stream, bad: &mut Vec<ByteRange>) {
        let cl = self.b.cluster;
        let uc = 1u64 << s.comp_unit.min(16);
        let ub = uc * cl;
        let units = s.size.div_ceil(ub);
        let mut synth: Vec<u8> = Vec::new();
        let mut failed = 0u64;
        for u in 0..units {
            let f0 = u * ub;
            let flen = ub.min(s.size - f0);
            let pieces = map_bytes(&s.runs, cl, f0, ub);
            let disk: u64 = pieces
                .iter()
                .filter(|p| matches!(p.2, Piece::Disk(_)))
                .map(|p| p.1)
                .sum();
            if pieces.iter().any(|p| p.2 == Piece::Unmapped) {
                e.extents.push(Extent::sparse(f0, flen));
                bad.push(ByteRange::new(f0, f0 + flen));
            } else if disk == ub {
                // Stored uncompressed.
                for (so, len, w) in pieces {
                    if let Piece::Disk(d) = w {
                        let len = len.min((f0 + flen).saturating_sub(so));
                        if len > 0 {
                            e.extents.push(Extent::data(so, d, len));
                        }
                    }
                }
            } else if disk == 0 {
                e.extents.push(Extent::sparse(f0, flen));
            } else {
                let mut raw = Vec::with_capacity(disk as usize);
                let mut ok = true;
                for (_, len, w) in &pieces {
                    if let Piece::Disk(d) = *w {
                        if !self.img.bad_in(d, d + len).is_empty() {
                            ok = false;
                            break;
                        }
                        let mut b = vec![0u8; *len as usize];
                        if self.img.read_raw(d, &mut b).is_err() {
                            ok = false;
                            break;
                        }
                        raw.extend_from_slice(&b);
                    }
                }
                let data = if ok {
                    match lznt1::decompress(&raw, ub as usize) {
                        Ok(d) => Some(d),
                        Err(err) => {
                            failed += 1;
                            if failed == 1 {
                                e.notes
                                    .push(format!("compression unit at file byte {f0}: {err}"));
                            }
                            None
                        }
                    }
                } else {
                    None
                };
                match data {
                    Some(d) => {
                        synth.resize((f0 + flen) as usize, 0);
                        let n = d.len().min(flen as usize);
                        synth[f0 as usize..f0 as usize + n].copy_from_slice(&d[..n]);
                        e.extents.push(Extent::synthetic(f0, flen));
                    }
                    None => {
                        e.extents.push(Extent::sparse(f0, flen));
                        bad.push(ByteRange::new(f0, f0 + flen));
                    }
                }
            }
        }
        if failed > 1 {
            e.notes.push(format!(
                "{failed} compression units could not be decompressed"
            ));
        }
        self.synth_total += synth.len() as u64;
        e.synthetic = synth;
    }

    fn report(mut self, from: BootFrom) -> FsReport {
        let b = self.b;
        let lost = self.lost_slots();
        let d = &mut self.details;
        d.insert("cluster_size".into(), b.cluster.to_string());
        d.insert("sector_size".into(), b.sector.to_string());
        d.insert("mft_record_size".into(), b.record.to_string());
        d.insert("index_record_size".into(), b.index.to_string());
        d.insert("mft_records".into(), self.slots.len().to_string());
        d.insert("mft_cluster".into(), b.mft_lcn.to_string());
        d.insert("mftmirr_cluster".into(), b.mirr_lcn.to_string());
        d.insert("serial".into(), format!("{:016X}", b.serial));
        d.insert(
            "boot_sector".into(),
            match from {
                BootFrom::Primary => "primary".into(),
                BootFrom::Backup(p) => format!("backup at byte {p}"),
            },
        );
        if let Some((ma, mi)) = self.version {
            d.insert("ntfs_version".into(), format!("{ma}.{mi}"));
        }
        d.insert("metafiles".into(), self.metafiles.to_string());
        if self.opts.deleted {
            d.insert("deleted_entries".into(), self.deleted.len().to_string());
        }
        if lost > 0 {
            d.insert("unreadable_mft_records".into(), lost.to_string());
        }
        self.issues.sort_by_key(|i| std::cmp::Reverse(i.severity));
        let serial = format!(
            "{:04X}-{:04X}",
            (b.serial >> 16) & 0xFFFF,
            b.serial & 0xFFFF
        );
        FsReport {
            kind: FsKind::Ntfs,
            label: self.label.filter(|l| !l.is_empty()),
            id: Some(serial),
            size_bytes: b.size(),
            cluster_bytes: b.cluster,
            details: self.details,
            summary: Summary::of(&self.entries),
            entries: self.entries,
            deleted: self.deleted,
            issues: self.issues,
        }
    }
}

/// An Interix special file: `Ok(target)` for a symbolic link (`IntxLNK\x01`
/// then the UTF-16LE target), `Err(kind)` for a device node; `None` for
/// ordinary data. Observed in files ntfs-3g writes (black box) and described
/// in ntfs-3g's public documentation of special files.
fn interix(v: &[u8]) -> Option<Result<String, &'static str>> {
    match v.get(..8)? {
        b"IntxLNK\x01" => Some(Ok(util::utf16(v, 8, (v.len() - 8) / 2)?)),
        b"IntxCHR\0" => Some(Err("character device (Interix)")),
        b"IntxBLK\0" => Some(Err("block device (Interix)")),
        _ => None,
    }
}

/// The entries of a record's resident $ATTRIBUTE_LIST. Non-resident lists
/// are rare (a file with very many extension records); their completeness
/// is not checked.
fn attribute_list(r: &Record) -> Option<Vec<(u32, u64, u64, String)>> {
    let a = r.attrs.iter().find(|a| a.ty == ty::ATTRIBUTE_LIST)?;
    match &a.body {
        Body::Resident { value, .. } => Some(record::attr_list(value)),
        Body::NonResident(_) => None,
    }
}

/// Parse one record buffer into a slot.
fn parse_slot(buf: &[u8], clusters: u64) -> Slot {
    if buf.get(0..4) != Some(b"FILE") {
        return Slot::Empty;
    }
    let mut b = buf.to_vec();
    match record::parse(&mut b, clusters) {
        Ok(r) => Slot::Rec(Box::new(r)),
        Err(_) => Slot::Empty,
    }
}

/// Join the fragments of one non-resident attribute (sorted by starting VCN):
/// the runs, and whether some VCNs are missing between fragments.
fn merge_runs(frags: &[record::NonResident]) -> (Vec<Run>, bool) {
    let mut f: Vec<&record::NonResident> = frags.iter().collect();
    f.sort_by_key(|x| x.start_vcn);
    f.dedup_by_key(|x| x.start_vcn);
    let mut runs: Vec<Run> = Vec::new();
    let mut gaps = false;
    let mut next = 0u64;
    for x in f {
        if x.start_vcn != next || !x.runs_ok {
            gaps = true;
        }
        for r in &x.runs {
            if r.vcn >= next || runs.is_empty() {
                runs.push(*r);
            }
        }
        next = x.last_vcn.saturating_add(1).max(next);
    }
    runs.sort_by_key(|r| r.vcn);
    (runs, gaps)
}

/// Build a node from a base record and its extension records.
fn make_node(num: u64, parts: &[&Record], scanned: bool) -> Node {
    let base = parts[0];
    let mut n = Node {
        num,
        seq: base.seq,
        in_use: base.in_use(),
        dir: base.is_dir(),
        damaged_record: parts.iter().any(|p| p.torn || p.truncated),
        reconstructed: scanned,
        ..Node::default()
    };
    // Non-resident fragments by (type, name).
    let mut frags: BTreeMap<(u32, String), Vec<(record::NonResident, u16)>> = BTreeMap::new();
    for p in parts {
        for a in &p.attrs {
            match (a.ty, &a.body) {
                (ty::FILE_NAME, Body::Resident { value, .. }) => {
                    if let Some(f) = record::file_name(value) {
                        if !n.names.contains(&f) {
                            n.names.push(f);
                        }
                    }
                }
                (ty::STANDARD_INFORMATION, Body::Resident { value, .. }) => {
                    n.si = record::std_info(value);
                }
                (ty::REPARSE_POINT, Body::Resident { value, .. }) => {
                    n.reparse = record::reparse(value)
                }
                (ty::INDEX_ROOT, Body::Resident { value, .. }) if a.name == "$I30" => {
                    n.index_root = Some(value.clone());
                }
                (ty::BITMAP, Body::Resident { value, .. }) if a.name == "$I30" => {
                    n.index_bitmap = Some(value.clone());
                }
                (
                    ty::DATA | ty::VOLUME_NAME | ty::VOLUME_INFORMATION,
                    Body::Resident { value, len, .. },
                ) => {
                    if !n.streams.iter().any(|s| s.ty == a.ty && s.name == a.name) {
                        n.streams.push(Stream {
                            ty: a.ty,
                            name: a.name.clone(),
                            flags: a.flags,
                            resident: Some(value.clone()),
                            size: *len,
                            init: *len,
                            ..Stream::default()
                        });
                    }
                }
                (ty::DATA | ty::INDEX_ALLOCATION, Body::NonResident(nr)) => {
                    frags
                        .entry((a.ty, a.name.clone()))
                        .or_default()
                        .push((nr.clone(), a.flags));
                }
                _ => {}
            }
        }
    }
    for ((t, name), fr) in frags {
        if n.streams.iter().any(|s| s.ty == t && s.name == name) {
            continue;
        }
        let nrs: Vec<record::NonResident> = fr.iter().map(|x| x.0.clone()).collect();
        let (runs, mut gaps) = merge_runs(&nrs);
        let head = fr.iter().find(|x| x.0.start_vcn == 0);
        let (size, init, comp, flags) = match head {
            Some((h, f)) => (h.size, h.init, h.comp_unit, *f),
            None => {
                gaps = true;
                (0, 0, 0, 0)
            }
        };
        n.streams.push(Stream {
            ty: t,
            name,
            flags,
            resident: None,
            comp_unit: comp,
            size,
            init,
            runs,
            gaps,
        });
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapping() {
        let runs = [
            Run {
                vcn: 0,
                len: 2,
                lcn: Some(10),
            },
            Run {
                vcn: 2,
                len: 2,
                lcn: Some(12),
            },
            Run {
                vcn: 4,
                len: 1,
                lcn: None,
            },
            Run {
                vcn: 6,
                len: 1,
                lcn: Some(3),
            },
        ];
        let m = map_bytes(&runs, 100, 50, 700);
        assert_eq!(
            m,
            vec![
                (50, 350, Piece::Disk(1050)),
                (400, 100, Piece::Sparse),
                (500, 100, Piece::Unmapped),
                (600, 100, Piece::Disk(300)),
                (700, 50, Piece::Unmapped),
            ]
        );
    }
}
