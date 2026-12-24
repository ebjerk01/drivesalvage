// SPDX-License-Identifier: GPL-3.0-or-later
//! HFS and HFS Plus reader: whole-volume images, volumes in an Apple partition
//! map, the HFS side of hybrid ISO 9660 / HFS discs, and HFS+ volumes embedded
//! in an HFS wrapper.
//!
//! # Provenance
//!
//! Written from public documentation only: Apple Technical Note TN1150 "HFS
//! Plus Volume Format" (2004); Inside Macintosh: Files (Apple, 1992), chapter 2
//! "File Manager" (HFS master directory block, catalog and extents B*-trees);
//! Inside Macintosh: Devices (Apple, 1994), chapter 3 (Apple partition map:
//! Driver Descriptor Record, partition map entries); the AppleSingle /
//! AppleDouble version 2 specification (Apple, 1990) and RFC 1740; and the
//! WHATWG Encoding Standard's `macintosh` index for Mac OS Roman. Each
//! submodule names what it uses. No implementation source code was read
//! (hfsprogs, hfsutils, xorriso, Linux hfs / hfsplus, libhfs, ... were used
//! only as black-box oracles to make test volumes).
//!
//! # What is read
//!
//! The volume header (primary copy, else the alternate one at the end of the
//! volume), the extents overflow B-tree and the catalog B-tree. Every leaf is
//! found by index descent and along the leaf chain; unreadable nodes become
//! [`EntryKind::Lost`](crate::report::EntryKind::Lost) areas in the folders
//! whose records they may have held. When the catalog's header node is
//! unreadable (or both volume header copies are), the catalog is rebuilt by
//! scanning for leaf nodes ([`scan`]); such entries are marked
//! `reconstructed`. Folders become directories, files regular files with their
//! data fork; a resource fork becomes an AppleDouble `._name` file beside its
//! file. HFS+ symlinks and hard links are resolved; the HFS+ private metadata
//! folders and the journal files are hidden (named in [`HfsInfo::hidden`]).
//!
//! All extents are disc byte positions; damage is assessed by the caller with
//! [`report::assess`](crate::report::assess).

mod apm;
pub mod appledouble;
mod btree;
mod catalog;
mod macroman;
mod scan;
pub mod testkit;
mod volume;

use std::io::{Read, Seek};

use serde::Serialize;

use crate::bytes::slice;
use crate::image::{DiscImage, SECTOR};
use crate::report::{Entry, Issue, Severity, Source};

pub use apm::ApmEntry;

use btree::Fork;
use catalog::{Builder, Origin, Overflow, Records, CATALOG_FILE};
use volume::{Fmt, Vol};

const AREA: &str = "hfs";

/// What the HFS / HFS+ structures say.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct HfsInfo {
    /// `hfs`, `hfs_plus`, `hfsx` or `hfs_wrapper_plus` (an HFS+ volume embedded
    /// in an HFS wrapper); `apm` when an Apple partition map holds no readable
    /// HFS volume.
    pub kind: String,
    /// Volume name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume_name: Option<String>,
    /// Allocation block size in bytes (0: unknown).
    pub block_size: u64,
    /// Disc byte position of the partition holding the volume (0 for a
    /// whole-volume image).
    pub partition_offset: u64,
    /// Disc byte position of the volume read (differs from the partition for
    /// an HFS+ volume embedded in an HFS wrapper).
    pub volume_offset: u64,
    /// Allocation blocks, from the volume header.
    pub total_blocks: u64,
    /// Free allocation blocks, from the volume header.
    pub free_blocks: u64,
    /// Files, from the volume header.
    pub file_count: u64,
    /// Folders, from the volume header.
    pub folder_count: u64,
    /// Catalog B-tree node size.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog_node_size: Option<u32>,
    /// Which volume header copy was used: `primary`, `alternate` or `none`.
    pub header: String,
    /// Disc byte position of the volume header copy used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub header_offset: Option<u64>,
    /// HFS+ journaled volume.
    pub journaled: bool,
    /// HFSX with binary (case-sensitive) name comparison.
    pub case_sensitive: bool,
    /// Volume creation date (local time).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<String>,
    /// Volume modification date.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified: Option<String>,
    /// Apple partition map block size, when there is a map.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub apm_block_size: Option<u64>,
    /// Apple partition map entries.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub partitions: Vec<ApmEntry>,
    /// An ISO 9660 volume is present too (a hybrid disc).
    pub hybrid: bool,
    /// The catalog was rebuilt by scanning for leaf nodes.
    pub reconstructed: bool,
    /// Items hidden from the listing (HFS+ private folders, journal files).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hidden: Vec<String>,
}

/// The HFS side of a disc.
#[derive(Debug, Clone, Default)]
pub struct HfsVolume {
    /// Summary.
    pub info: HfsInfo,
    /// The file tree, when the catalog could be read (or rebuilt).
    pub tree: Option<Vec<Entry>>,
    /// Problems found.
    pub issues: Vec<Issue>,
    /// HFS+ (else HFS).
    pub plus: bool,
}

impl HfsVolume {
    /// The view the tree belongs to.
    pub fn source(&self) -> Source {
        if self.plus {
            Source::HfsPlus
        } else {
            Source::Hfs
        }
    }
}

pub(crate) fn be16(b: &[u8], off: usize) -> Option<u16> {
    let s = slice(b, off, 2)?;
    Some(u16::from_be_bytes([s[0], s[1]]))
}

pub(crate) fn be64(b: &[u8], off: usize) -> Option<u64> {
    let s = slice(b, off, 8)?;
    let mut a = [0u8; 8];
    a.copy_from_slice(s);
    Some(u64::from_be_bytes(a))
}

/// Seconds from 1904-01-01 (the Mac epoch) to 1970-01-01.
pub const MAC_EPOCH_OFFSET: i64 = 2_082_844_800;

/// A Mac date (seconds since 1904-01-01) as ISO 8601; `utc` adds `Z` (HFS+
/// dates are UTC, HFS dates local time of an unknown zone). 0 means unset.
pub fn mac_time(secs: u32, utc: bool) -> Option<String> {
    if secs == 0 {
        return None;
    }
    let t = i64::from(secs) - MAC_EPOCH_OFFSET;
    let (days, rem) = (t.div_euclid(86_400), t.rem_euclid(86_400));
    let (y, m, d) = civil_from_days(days);
    Some(format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}{}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        if utc { "Z" } else { "" }
    ))
}

/// Proleptic Gregorian date of a day count from 1970-01-01 (the public-domain
/// "civil_from_days" algorithm by Howard Hinnant).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

/// Whether the alternate volume header place (1024 bytes before the end of
/// the image) holds a valid HFS or HFS+ header.
fn alternate_signature<R: Read + Seek>(img: &mut DiscImage<R>) -> bool {
    let size = img.size();
    size >= 3 * 1024
        && img
            .read_meta(size - 1024, 512)
            .is_ok_and(|b| volume::signature(&b))
}

/// Read the HFS side. `None` when there is no sign of HFS: only the Driver
/// Descriptor Record (byte 0) and the volume header position (byte 1024) are
/// looked at, plus the alternate header at the end of the image when one of
/// those is unreadable or holds no header.
pub fn read<R: Read + Seek>(img: &mut DiscImage<R>) -> Option<HfsVolume> {
    let mut issues = Vec::new();
    let mut info = HfsInfo::default();
    let b0 = img.read_meta(0, 512);
    let b1 = img.read_meta(1024, 512);

    // (partition offset, length)
    let mut region: Option<(u64, Option<u64>)> = None;
    if let Ok(b) = &b0 {
        if let Some(mut map) = apm::read(img, b, &mut issues) {
            region = Some(pick_partition(img, &mut map, &mut issues)?);
            info.apm_block_size = Some(map.unit);
            info.partitions = map.entries;
            if region.is_some_and(|r| r.1 == Some(0)) {
                info.kind = "apm".into();
                info.header = "none".into();
                info.hybrid = volume::iso_present(img);
                issues.push(Issue::new(
                    Severity::Info,
                    AREA,
                    None,
                    "the Apple partition map lists no HFS or HFS+ volume",
                ));
                return Some(HfsVolume {
                    info,
                    tree: None,
                    issues,
                    plus: false,
                });
            }
        }
    }
    let mut pre: Option<volume::Opened> = None;
    if region.is_none() {
        if b1.as_ref().is_ok_and(|b| volume::signature(b)) {
            region = Some((0, Some(img.size())));
        } else if volume::is_bad(&b0) || volume::is_bad(&b1) || alternate_signature(img) {
            // A signature place unreadable, or the primary header overwritten
            // (readable, but no signature) while the alternate header at the
            // end holds one: an HFS volume whose alternate header survives is
            // still found.
            let mut tmp = Vec::new();
            pre = volume::open(img, 0, Some(img.size()), &mut tmp);
            pre.as_ref()?;
            issues.extend(tmp);
            region = Some((0, Some(img.size())));
        } else {
            return None;
        }
    }
    let (off, len) = region?;
    info.partition_offset = off;
    info.hybrid = volume::iso_present(img);
    let opened = match pre {
        Some(p) => Some(p),
        None => volume::open(img, off, len, &mut issues),
    };
    let (tree, plus) = match opened {
        Some(op) => read_volume(img, &op, &mut info, &mut issues),
        None => headerless(img, off, len, &mut info, &mut issues),
    };
    Some(HfsVolume {
        info,
        tree,
        issues,
        plus,
    })
}

/// Choose the HFS partition of an Apple partition map: the first `Apple_HFS`
/// entry whose volume header is where the map says (trying 512- and
/// 2048-byte units). Length `Some(0)`: no HFS partition at all.
fn pick_partition<R: Read + Seek>(
    img: &mut DiscImage<R>,
    map: &mut apm::Apm,
    issues: &mut Vec<Issue>,
) -> Option<(u64, Option<u64>)> {
    let hfs: Vec<usize> = (0..map.entries.len())
        .filter(|&i| map.entries[i].is_hfs())
        .collect();
    if hfs.is_empty() {
        return Some((0, Some(0)));
    }
    let valid = |img: &mut DiscImage<R>, map: &apm::Apm| -> Vec<usize> {
        hfs.iter()
            .copied()
            .filter(|&i| {
                map.entries[i]
                    .offset
                    .checked_add(1024)
                    .and_then(|p| img.read_meta(p, 512).ok())
                    .is_some_and(|b| volume::signature(&b))
            })
            .collect()
    };
    let mut ok = valid(img, map);
    if ok.is_empty() {
        let unit = map.unit;
        map.set_unit(if unit == 512 { SECTOR } else { 512 });
        ok = valid(img, map);
        if ok.is_empty() {
            map.set_unit(unit);
        }
    }
    let first = ok.first().copied().unwrap_or(hfs[0]);
    for &i in ok.iter().filter(|&&i| i != first) {
        let e = &map.entries[i];
        issues.push(Issue::new(
            Severity::Info,
            AREA,
            Some(e.offset / SECTOR),
            format!(
                "partition {} ('{}', {}) holds another HFS volume; only partition {} is listed",
                e.index, e.name, e.part_type, map.entries[first].index
            ),
        ));
    }
    let e = &map.entries[first];
    Some((e.offset, Some(e.length)))
}

fn kind_of(vol: &Vol, wrapped: bool) -> &'static str {
    match (wrapped, vol.fmt, vol.hfsx) {
        (true, _, _) => "hfs_wrapper_plus",
        (_, Fmt::Hfs, _) => "hfs",
        (_, Fmt::Plus, false) => "hfs_plus",
        (_, Fmt::Plus, true) => "hfsx",
    }
}

/// The extents overflow records of a volume.
fn read_overflow<R: Read + Seek>(
    img: &mut DiscImage<R>,
    vol: &Vol,
    issues: &mut Vec<Issue>,
) -> Overflow {
    let mut ov = Overflow::none();
    let f = &vol.extents_file;
    if f.logical == 0 {
        return ov;
    }
    let fork = Fork::new(vol, &f.extents, f.logical);
    let what = match vol.fmt {
        Fmt::Hfs => "files with more than 3 extents",
        Fmt::Plus => "files with more than 8 extents",
    };
    match btree::open(img, &fork, vol.fmt == Fmt::Hfs) {
        Ok(t) => {
            let fmt = vol.fmt;
            let w = btree::walk(img, &fork, &t, &mut |_, b, v, _| ov.add_leaf(fmt, b, v));
            for b in &w.bad {
                issues.push(Issue::new(
                    Severity::Error,
                    AREA,
                    b.err.sector,
                    format!(
                        "extents overflow node {}: {}; {what} may not be located completely",
                        b.node, b.err.msg
                    ),
                ));
            }
            ov.complete = w.bad.is_empty() && w.chain_ok;
            ov.finish();
        }
        Err(e) => {
            issues.push(Issue::new(
                Severity::Error,
                AREA,
                e.sector,
                format!(
                    "extents overflow file: {}; {what} cannot be located completely",
                    e.msg
                ),
            ));
            ov.complete = false;
        }
    }
    ov
}

fn source_of(fmt: Fmt) -> Source {
    match fmt {
        Fmt::Plus => Source::HfsPlus,
        Fmt::Hfs => Source::Hfs,
    }
}

/// Read the catalog of an opened volume.
fn read_volume<R: Read + Seek>(
    img: &mut DiscImage<R>,
    op: &volume::Opened,
    info: &mut HfsInfo,
    issues: &mut Vec<Issue>,
) -> (Option<Vec<Entry>>, bool) {
    let vol = &op.vol;
    let fmt = vol.fmt;
    let plus = fmt == Fmt::Plus;
    info.kind = kind_of(vol, op.wrapper.is_some()).into();
    info.volume_offset = vol.vol_off;
    info.block_size = vol.block_size;
    info.total_blocks = vol.total_blocks;
    info.free_blocks = vol.free_blocks;
    info.file_count = vol.file_count;
    info.folder_count = vol.folder_count;
    info.header = if vol.alternate {
        "alternate"
    } else {
        "primary"
    }
    .into();
    info.header_offset = Some(vol.header_pos);
    info.journaled = vol.journaled();
    info.created = mac_time(vol.created, false);
    info.modified = mac_time(vol.modified, plus);
    info.volume_name = vol.name.clone();

    let ov = read_overflow(img, vol, issues);
    let (cat, why) = catalog::fork_of(vol, &ov, CATALOG_FILE, 0, &vol.catalog_file);
    if let Some(w) = why {
        issues.push(Issue::new(
            Severity::Error,
            AREA,
            None,
            format!("catalog file: {w}"),
        ));
    }
    let mut recs = Records::default();
    let mut bad = Vec::new();
    let mut chain_ok = true;
    let mut rebuild = false;
    match btree::open(img, &cat, fmt == Fmt::Hfs) {
        Ok(t) => {
            info.catalog_node_size = Some(t.hdr.node_size);
            info.case_sensitive = vol.hfsx && t.hdr.compare == 0xBC;
            let w = btree::walk(img, &cat, &t, &mut |_, b, v, scanned| {
                recs.add_leaf(fmt, b, v, Origin { scanned }, scanned);
            });
            for n in w.notes.iter().take(10) {
                issues.push(Issue::new(
                    Severity::Warning,
                    AREA,
                    None,
                    format!("catalog B-tree: {n}"),
                ));
            }
            if w.scanned > 0 {
                issues.push(Issue::new(
                    Severity::Warning,
                    AREA,
                    None,
                    format!(
                        "{} catalog leaf node(s) reached neither through the index nor through \
                         the leaf chain were found by reading the catalog file's in-use nodes",
                        w.scanned
                    ),
                ));
            }
            if w.truncated {
                issues.push(Issue::new(
                    Severity::Warning,
                    AREA,
                    None,
                    format!("catalog B-tree: stopped after {} nodes", btree::MAX_NODES),
                ));
            }
            if recs.unparsed > 0 {
                issues.push(Issue::new(
                    Severity::Warning,
                    AREA,
                    None,
                    format!("{} catalog record(s) could not be parsed", recs.unparsed),
                ));
            }
            bad = w.bad;
            chain_ok = w.chain_ok;
            if recs.is_empty() && t.hdr.leaf_records > 0 {
                rebuild = true;
                issues.push(Issue::new(
                    Severity::Error,
                    AREA,
                    None,
                    "no catalog record could be read through the catalog B-tree; rebuilding \
                     the catalog by scanning the catalog file",
                ));
            }
        }
        Err(e) => {
            rebuild = true;
            issues.push(Issue::new(
                Severity::Error,
                AREA,
                e.sector,
                format!(
                    "catalog header node: {}; rebuilding the catalog by scanning the catalog \
                     file",
                    e.msg
                ),
            ));
        }
    }
    if rebuild {
        bad.clear();
        let runs = if cat.size > 0 {
            cat.disc_runs()
        } else {
            vec![(vol.vol_off, vol.vol_len)]
        };
        let st = scan::scan(img, &runs, fmt, &scan::node_sizes(fmt), &mut recs);
        info.reconstructed = true;
        issues.push(Issue::new(
            Severity::Warning,
            AREA,
            None,
            format!(
                "catalog rebuilt from {} leaf node(s) found by scanning{}",
                st.leaves,
                if st.truncated {
                    " (scan stopped at its time or size limit)"
                } else {
                    ""
                }
            ),
        ));
    }
    if recs.truncated {
        issues.push(Issue::new(
            Severity::Warning,
            AREA,
            None,
            format!("catalog: stopped after {} records", catalog::MAX_RECORDS),
        ));
    }
    if recs.is_empty() && rebuild {
        issues.push(Issue::new(
            Severity::Error,
            AREA,
            None,
            "no catalog records found; the file tree is lost",
        ));
        return (None, plus);
    }
    let mut b = Builder::new(vol, &recs, &ov);
    b.rebuilt = rebuild;
    let mut tree = b.build(img, &bad, chain_ok, issues);
    if rebuild {
        // Without the B-tree, the unreadable parts of the catalog file are
        // where lost names may have been.
        let holes: Vec<crate::image::ByteRange> = cat
            .disc_runs()
            .iter()
            .flat_map(|&(d, l)| img.bad_in(d, d.saturating_add(l)))
            .collect();
        if let Some(first) = holes.first() {
            let n: u64 = holes.iter().map(|h| h.len()).sum();
            let msg = format!(
                "{n} byte(s) of the catalog file are unreadable; the names recorded there are lost"
            );
            issues.push(Issue::new(
                Severity::Error,
                AREA,
                Some(first.start / SECTOR),
                msg.clone(),
            ));
            tree.entries.push(Entry::lost(
                &[],
                "unreadable catalog area".into(),
                msg,
                source_of(fmt),
            ));
        }
    }
    if info.volume_name.is_none() {
        info.volume_name = tree.root_name.clone();
    }
    finish(info, &tree, issues);
    (Some(tree.entries), plus)
}

fn finish(info: &mut HfsInfo, tree: &catalog::Tree, issues: &mut Vec<Issue>) {
    info.hidden = tree.hidden.clone();
    if tree.orphans > 0 {
        issues.push(Issue::new(
            Severity::Warning,
            AREA,
            None,
            format!(
                "{} item(s) whose parent folder is unknown were placed under /{}",
                tree.orphans,
                catalog::LOST_FOUND
            ),
        ));
    }
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

/// No readable volume header: rebuild the catalog by scanning the partition.
fn headerless<R: Read + Seek>(
    img: &mut DiscImage<R>,
    off: u64,
    len: Option<u64>,
    info: &mut HfsInfo,
    issues: &mut Vec<Issue>,
) -> (Option<Vec<Entry>>, bool) {
    info.kind = "hfs_plus".into();
    info.header = "none".into();
    info.volume_offset = off;
    let len = len.unwrap_or(0).min(img.size().saturating_sub(off));
    if len == 0 {
        return (None, true);
    }
    let mut found = None;
    for fmt in [Fmt::Plus, Fmt::Hfs] {
        let mut recs = Records::default();
        let st = scan::scan(img, &[(off, len)], fmt, &scan::node_sizes(fmt), &mut recs);
        if !recs.is_empty() {
            found = Some((fmt, recs, st));
            break;
        }
    }
    let Some((fmt, recs, st)) = found else {
        issues.push(Issue::new(
            Severity::Error,
            AREA,
            Some(off / SECTOR),
            "no readable volume header and no catalog leaf node found in the partition",
        ));
        return (None, true);
    };
    let plus = fmt == Fmt::Plus;
    info.kind = if plus { "hfs_plus" } else { "hfs" }.into();
    info.reconstructed = true;
    // HFS+ allocation block 0 is the start of the volume; its size is guessed
    // from the highest block any file uses. HFS also needs drAlBlSt: unknown.
    let max_block = recs
        .files
        .values()
        .flat_map(|(f, _)| f.data.extents.iter().chain(&f.rsrc.extents))
        .map(|&(s, c)| u64::from(s) + u64::from(c))
        .max()
        .unwrap_or(0);
    // B-tree files start on allocation block boundaries: the block size is
    // at most the largest power of two dividing every header node's offset
    // in the volume, and every file must fit in the partition.
    let align = st.headers.iter().fold(0u64, |g, &p| gcd(g, p - off));
    let mut guess = (align != 0).then(|| (align & align.wrapping_neg()).clamp(512, 65536));
    while let Some(bs) = guess {
        if max_block.saturating_mul(bs) <= len {
            break;
        }
        guess = (bs > 512).then_some(bs / 2);
    }
    let bs = guess.filter(|_| plus);
    info.block_size = bs.unwrap_or(0);
    let vol = Vol {
        fmt,
        hfsx: false,
        vol_off: off,
        vol_len: len,
        alloc_base: off,
        block_size: bs.unwrap_or(512),
        total_blocks: 0,
        free_blocks: 0,
        file_count: 0,
        folder_count: 0,
        name: None,
        created: 0,
        modified: 0,
        // The journal files exist only on journaled volumes: hide them.
        attributes: if recs
            .files
            .values()
            .any(|(f, _)| f.parent == catalog::ROOT && f.name == ".journal_info_block")
        {
            1 << 13
        } else {
            0
        },
        extents_file: Default::default(),
        catalog_file: Default::default(),
        header_pos: 0,
        alternate: false,
        embedded: None,
    };
    issues.push(Issue::new(
        Severity::Warning,
        AREA,
        None,
        format!(
            "catalog rebuilt from {} leaf node(s) found by scanning the whole partition{}",
            st.leaves,
            if st.truncated {
                " (scan stopped at its time or size limit)"
            } else {
                ""
            }
        ),
    ));
    let guessed = bs.map(|bs| {
        format!(
            "both volume header copies are unreadable: the extents assume a guessed allocation \
             block size of {bs} bytes (from the alignment of the B-tree files) and may be wrong"
        )
    });
    if let Some(g) = &guessed {
        issues.push(Issue::new(Severity::Warning, AREA, None, g.clone()));
    }
    // The extents overflow file is unknown: forks past their first extents
    // cannot be located.
    let ov = Overflow::default();
    let mut b = Builder::new(&vol, &recs, &ov);
    b.rebuilt = true;
    b.blocks_known = bs.is_some();
    b.guessed = guessed;
    let tree = b.build(img, &[], true, issues);
    info.volume_name = tree.root_name.clone();
    finish(info, &tree, issues);
    (Some(tree.entries), plus)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_dates() {
        assert_eq!(mac_time(0, true), None);
        assert_eq!(mac_time(1, false).as_deref(), Some("1904-01-01T00:00:01"));
        // 2001-01-01T00:00:00Z is 3_061_152_000 seconds after the Mac epoch.
        assert_eq!(
            mac_time(3_061_152_000, true).as_deref(),
            Some("2001-01-01T00:00:00Z")
        );
        assert_eq!(
            mac_time(u32::MAX, true).as_deref(),
            Some("2040-02-06T06:28:15Z")
        );
    }
}
