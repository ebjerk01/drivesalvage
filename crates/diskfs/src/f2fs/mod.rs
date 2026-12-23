// SPDX-License-Identifier: GPL-3.0-or-later
//! F2FS (Flash-Friendly File System, Android userdata on many devices): a
//! read-only, damage-aware reader.
//!
//! [`analyze`] reads the superblock (the first copy, else the second),
//! picks the newer valid checkpoint pack, resolves node ids through the
//! NAT (the valid copy of each NAT block per the checkpoint's version
//! bitmap, with the NAT journal in the current hot-data summary taking
//! precedence), and walks the tree from the root inode: inline data and
//! inline dentries, dentry blocks, direct / indirect / double-indirect
//! node blocks. File-based encryption is detected per inode and reported
//! (contents and names stay unread); compressed files are listed as
//! unknown.
//!
//! Provenance: written from the Linux kernel documentation
//! `Documentation/filesystems/f2fs.rst` (on-disk layout: superblock,
//! checkpoint, SIT, NAT, SSA and main areas, the two checkpoint packs,
//! node and data blocks, the multi-level directory hash table, inline
//! data and dentries, the inode's direct pointers followed by two direct,
//! two indirect and one double-indirect node ids), the FAST '15 paper
//! "F2FS: A New File System for Flash Storage" (Lee et al.: NAT
//! indirection, node footers, checkpoint selection by version), and
//! black-box observation of images made by `mkfs.f2fs` (f2fs-tools 1.16)
//! and written by the Linux 7.0 kernel, compared with `dump.f2fs` and the
//! files copied in. No F2FS implementation (fs/f2fs, f2fs-tools) was read.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};

use drivesalvage_discfs::report::{assess, join_path};
use drivesalvage_discfs::{DiscImage, Entry, EntryKind, Extent, Issue, Severity, Source, Summary};

use crate::ext::util::iso_time;
use crate::{empty_report, FsKind, FsOptions, FsReport};

/// Superblock magic.
pub const MAGIC: u32 = 0xF2F5_2010;
const BLK: u64 = 4096;
const NAT_PER_BLOCK: u32 = 455;
const ADDRS_PER_BLOCK: usize = 1018;
const NIDS_PER_BLOCK: usize = 1018;
const ADDRS_PER_INODE: usize = 923;
const NULL_ADDR: u32 = 0;
const NEW_ADDR: u32 = 0xFFFF_FFFF;
const COMPRESS_ADDR: u32 = 0xFFFF_FFFE;
/// Most entries listed.
const MAX_ENTRIES: usize = 2_000_000;
/// Largest directory read.
const MAX_DIR_BLOCKS: u64 = 1 << 18;

const FEATURE_NAMES: &[(u32, &str)] = &[
    (0x1, "encrypt"),
    (0x2, "blkzoned"),
    (0x4, "atomic_write"),
    (0x8, "extra_attr"),
    (0x10, "project_quota"),
    (0x20, "inode_checksum"),
    (0x40, "flexible_inline_xattr"),
    (0x80, "quota_ino"),
    (0x100, "inode_crtime"),
    (0x200, "lost_found"),
    (0x400, "verity"),
    (0x800, "sb_checksum"),
    (0x1000, "casefold"),
    (0x2000, "compression"),
    (0x4000, "readonly"),
];
const FEAT_ENCRYPT: u32 = 0x1;
const FEAT_FLEX_XATTR: u32 = 0x40;

// i_inline flags.
const INLINE_XATTR: u8 = 0x01;
const INLINE_DATA: u8 = 0x02;
const INLINE_DENTRY: u8 = 0x04;
const EXTRA_ATTR: u8 = 0x20;
// i_advise: file-based encryption.
const FADVISE_ENCRYPT: u8 = 0x04;
// i_flags: compressed file.
const COMPR_FL: u32 = 0x04;

fn le16(b: &[u8], o: usize) -> u16 {
    b.get(o..o + 2)
        .map_or(0, |s| u16::from_le_bytes([s[0], s[1]]))
}

fn le32(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4)
        .map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn le64(b: &[u8], o: usize) -> u64 {
    b.get(o..o + 8).map_or(0, |s| {
        let mut a = [0u8; 8];
        a.copy_from_slice(s);
        u64::from_le_bytes(a)
    })
}

/// CRC-32 (IEEE, reflected) continued from `seed`, no final inversion:
/// F2FS seeds it with the superblock magic.
fn crc32_raw(seed: u32, data: &[u8]) -> u32 {
    let mut c = seed;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            };
        }
    }
    c
}

#[derive(Debug, Clone)]
struct Sb {
    log_blocks_per_seg: u32,
    block_count: u64,
    segment_count_nat: u32,
    cp_blkaddr: u32,
    nat_blkaddr: u32,
    root_ino: u32,
    uuid: [u8; 16],
    name: String,
    cp_payload: u32,
    feature: u32,
    version: String,
    copy: u32,
}

fn sb_at<R: Read + Seek>(img: &mut DiscImage<R>, copy: u32) -> Result<Sb, String> {
    let b = img
        .read_meta(copy as u64 * BLK + 1024, 3072)
        .map_err(|e| e.to_string())?;
    if le32(&b, 0) != MAGIC {
        return Err("no F2FS magic".into());
    }
    if le32(&b, 16) != 12 {
        return Err(format!(
            "block size 2^{} (only 4096 is supported)",
            le32(&b, 16)
        ));
    }
    let lbps = le32(&b, 20);
    if !(1..=12).contains(&lbps) {
        return Err(format!("implausible 2^{lbps} blocks per segment"));
    }
    let units: Vec<u16> = (0..512)
        .map(|i| le16(&b, 124 + 2 * i))
        .take_while(|&u| u != 0)
        .collect();
    let mut uuid = [0u8; 16];
    uuid.copy_from_slice(&b[108..124]);
    let vend = b[1668..1924].iter().position(|&c| c == 0).unwrap_or(256);
    Ok(Sb {
        log_blocks_per_seg: lbps,
        block_count: le64(&b, 36),
        segment_count_nat: le32(&b, 60),
        cp_blkaddr: le32(&b, 76),
        nat_blkaddr: le32(&b, 84),
        root_ino: le32(&b, 96),
        uuid,
        name: String::from_utf16_lossy(&units),
        cp_payload: le32(&b, 1664),
        feature: le32(&b, 2180),
        version: String::from_utf8_lossy(&b[1668..1668 + vend])
            .trim()
            .to_string(),
        copy,
    })
}

fn sb<R: Read + Seek>(img: &mut DiscImage<R>) -> Result<Sb, String> {
    match sb_at(img, 0) {
        Ok(s) => Ok(s),
        Err(e0) => sb_at(img, 1).map_err(|e1| format!("superblock 1: {e0}; superblock 2: {e1}")),
    }
}

/// Whether byte 0 of `img` starts an F2FS volume.
pub fn probe<R: Read + Seek>(img: &mut DiscImage<R>) -> bool {
    sb(img).is_ok()
}

#[derive(Debug, Clone)]
struct Cp {
    addr: u64,
    version: u64,
    flags: u32,
    block: Vec<u8>,
    /// The NAT version bitmap.
    nat_bitmap: Vec<u8>,
    /// NAT journal: nid -> block address.
    journal: HashMap<u32, u32>,
    crc_ok: bool,
    pack: u32,
}

const CP_UMOUNT: u32 = 0x1;
const CP_COMPACT_SUM: u32 = 0x4;
const CP_ERROR: u32 = 0x8;
const CP_FSCK: u32 = 0x10;
const CP_LARGE_NAT_BITMAP: u32 = 0x400;

fn cp_at<R: Read + Seek>(img: &mut DiscImage<R>, sb: &Sb, pack: u32) -> Result<Cp, String> {
    let addr = sb.cp_blkaddr as u64 + ((pack as u64) << sb.log_blocks_per_seg);
    let b = img.read_meta(addr * BLK, BLK).map_err(|e| e.to_string())?;
    let version = le64(&b, 0);
    let crc_off = le32(&b, 164) as usize;
    let crc_ok =
        (4..=4092).contains(&crc_off) && crc32_raw(MAGIC, &b[..crc_off]) == le32(&b, crc_off);
    let total = le32(&b, 136) as u64;
    if total == 0 || total > (1 << sb.log_blocks_per_seg) {
        return Err(format!("pack of {total} blocks"));
    }
    let last = img
        .read_meta((addr + total - 1) * BLK, BLK)
        .map_err(|e| format!("last block: {e}"))?;
    if le64(&last, 0) != version {
        return Err("the pack's first and last blocks differ (torn checkpoint)".into());
    }
    let flags = le32(&b, 132);
    let sit_bytes = le32(&b, 156) as usize;
    let nat_bytes = le32(&b, 160) as usize;
    let nat_off = if flags & CP_LARGE_NAT_BITMAP != 0 {
        192 + 4
    } else if sb.cp_payload > 0 {
        192
    } else {
        192 + sit_bytes
    };
    let nat_bitmap = b
        .get(nat_off..nat_off + nat_bytes)
        .ok_or("NAT bitmap outside the checkpoint block")?
        .to_vec();
    let mut cp = Cp {
        addr,
        version,
        flags,
        block: b.clone(),
        nat_bitmap,
        journal: HashMap::new(),
        crc_ok,
        pack,
    };
    // The NAT journal of the hot-data summary.
    let start_sum = le32(&b, 140) as u64;
    if let Ok(s) = img.read_meta((addr + start_sum) * BLK, BLK) {
        let j = if flags & CP_COMPACT_SUM != 0 { 0 } else { 3584 };
        let n = (le16(&s, j) as usize).min(38);
        for i in 0..n {
            let o = j + 2 + i * 13;
            cp.journal.insert(le32(&s, o), le32(&s, o + 4 + 5));
        }
    }
    Ok(cp)
}

fn checkpoint<R: Read + Seek>(
    img: &mut DiscImage<R>,
    sb: &Sb,
    issues: &mut Vec<Issue>,
) -> Option<Cp> {
    let mut packs = Vec::new();
    for p in 0..2 {
        match cp_at(img, sb, p) {
            Ok(c) => packs.push(c),
            Err(e) => issues.push(Issue::new(
                Severity::Info,
                "f2fs",
                None,
                format!("checkpoint pack {}: {e}", p + 1),
            )),
        }
    }
    // Prefer packs whose CRC matches, then the newer.
    packs.sort_by_key(|c| (c.crc_ok, c.version));
    let c = packs.pop()?;
    if !c.crc_ok {
        issues.push(Issue::new(
            Severity::Warning,
            "f2fs",
            None,
            "no checkpoint has a matching checksum; using the newest",
        ));
    }
    Some(c)
}

struct Vol<'a, R> {
    img: &'a mut DiscImage<R>,
    sb: Sb,
    cp: Cp,
    nat_cache: HashMap<u64, Vec<u8>>,
}

impl<R: Read + Seek> Vol<'_, R> {
    fn bit(map: &[u8], n: u32) -> bool {
        map.get((n >> 3) as usize)
            .is_some_and(|b| b & (0x80 >> (n & 7)) != 0)
    }

    /// The block address of node `nid`.
    fn node_addr(&mut self, nid: u32) -> Result<u32, String> {
        if let Some(&a) = self.cp.journal.get(&nid) {
            return Ok(a);
        }
        let block_off = nid / NAT_PER_BLOCK;
        let bps = 1u32 << self.sb.log_blocks_per_seg;
        let seg_off = block_off >> self.sb.log_blocks_per_seg;
        if seg_off as u64 * 2 >= self.sb.segment_count_nat as u64 {
            return Err(format!("node {nid} lies beyond the NAT"));
        }
        let mut a = self.sb.nat_blkaddr as u64
            + ((seg_off as u64) << self.sb.log_blocks_per_seg << 1)
            + (block_off & (bps - 1)) as u64;
        if Self::bit(&self.cp.nat_bitmap, block_off) {
            a += bps as u64;
        }
        if !self.nat_cache.contains_key(&a) {
            let b = self
                .img
                .read_meta(a * BLK, BLK)
                .map_err(|e| format!("NAT block for node {nid}: {e}"))?;
            if self.nat_cache.len() > 4096 {
                self.nat_cache.clear();
            }
            self.nat_cache.insert(a, b);
        }
        let b = &self.nat_cache[&a];
        let o = (nid % NAT_PER_BLOCK) as usize * 9;
        Ok(le32(b, o + 5))
    }

    /// Node block `nid` (checking its footer).
    fn node(&mut self, nid: u32) -> Result<Vec<u8>, String> {
        let a = self.node_addr(nid)?;
        if a == NULL_ADDR || a == NEW_ADDR || a as u64 >= self.sb.block_count {
            return Err(format!("node {nid} has no block (address {a:#x})"));
        }
        let b = self
            .img
            .read_meta(a as u64 * BLK, BLK)
            .map_err(|e| format!("node {nid} at block {a}: {e}"))?;
        if le32(&b, 4072) != nid {
            return Err(format!(
                "node {nid} at block {a}: the footer names node {}",
                le32(&b, 4072)
            ));
        }
        Ok(b)
    }
}

/// An inode, decoded.
struct Ino {
    ino: u32,
    b: Vec<u8>,
    mode: u16,
    advise: u8,
    inline: u8,
    size: u64,
    flags: u32,
    /// First data address slot in i_addr, and how many there are.
    addr0: usize,
    naddrs: usize,
}

impl Ino {
    fn new(ino: u32, b: Vec<u8>, sb: &Sb) -> Ino {
        let inline = b[3];
        let extra = if inline & EXTRA_ATTR != 0 {
            (le16(&b, 360) as usize / 4).min(200)
        } else {
            0
        };
        let xattr = if inline & INLINE_XATTR != 0 {
            if sb.feature & FEAT_FLEX_XATTR != 0 && inline & EXTRA_ATTR != 0 {
                (le16(&b, 362) as usize).min(400)
            } else {
                50
            }
        } else {
            0
        };
        Ino {
            ino,
            mode: le16(&b, 0),
            advise: b[2],
            inline,
            size: le64(&b, 16),
            flags: le32(&b, 80),
            addr0: extra,
            naddrs: ADDRS_PER_INODE.saturating_sub(extra + xattr),
            b,
        }
    }

    fn addr(&self, i: usize) -> u32 {
        le32(&self.b, 360 + 4 * (self.addr0 + i))
    }

    fn nid(&self, i: usize) -> u32 {
        le32(&self.b, 4052 + 4 * i)
    }

    /// Inline data / dentry area: (offset in the block, bytes).
    fn inline_area(&self) -> (usize, usize) {
        let off = 360 + 4 * (self.addr0 + 1);
        (off, 4 * self.naddrs.saturating_sub(1))
    }

    fn mtime(&self) -> String {
        let s = le64(&self.b, 48);
        iso_time(s.min(i64::MAX as u64) as i64, le32(&self.b, 64))
    }

    fn encrypted(&self) -> bool {
        self.advise & FADVISE_ENCRYPT != 0
    }
}

/// The data block addresses of an inode, in file order, up to `blocks`
/// (0 entries for holes); errors in node blocks become `Err` runs.
fn block_map<R: Read + Seek>(
    v: &mut Vol<'_, R>,
    i: &Ino,
    blocks: u64,
    errors: &mut Vec<String>,
) -> Vec<u32> {
    let mut out: Vec<u32> = Vec::new();
    let want = blocks as usize;
    for k in 0..i.naddrs {
        if out.len() >= want {
            return out;
        }
        out.push(i.addr(k));
    }
    let direct = |v: &mut Vol<'_, R>, nid: u32, out: &mut Vec<u32>, errors: &mut Vec<String>| {
        let n = (want - out.len()).min(ADDRS_PER_BLOCK);
        if nid == 0 {
            out.extend(std::iter::repeat_n(NULL_ADDR, n));
            return;
        }
        match v.node(nid) {
            Ok(b) => out.extend((0..n).map(|k| le32(&b, 4 * k))),
            Err(e) => {
                errors.push(e);
                out.extend(std::iter::repeat_n(u32::MAX - 2, n));
            }
        }
    };
    for d in 0..2 {
        if out.len() >= want {
            return out;
        }
        direct(v, i.nid(d), &mut out, errors);
    }
    for d in 2..4 {
        if out.len() >= want {
            return out;
        }
        let nid = i.nid(d);
        let ind = if nid == 0 {
            None
        } else {
            v.node(nid).map_err(|e| errors.push(e)).ok()
        };
        for k in 0..NIDS_PER_BLOCK {
            if out.len() >= want {
                return out;
            }
            let child = ind.as_ref().map_or(0, |b| le32(b, 4 * k));
            if ind.is_none() && nid != 0 {
                let n = (want - out.len()).min(ADDRS_PER_BLOCK);
                out.extend(std::iter::repeat_n(u32::MAX - 2, n));
            } else {
                direct(v, child, &mut out, errors);
            }
        }
    }
    if out.len() < want {
        let nid = i.nid(4);
        let dind = if nid == 0 {
            None
        } else {
            v.node(nid).map_err(|e| errors.push(e)).ok()
        };
        for k in 0..NIDS_PER_BLOCK {
            if out.len() >= want {
                break;
            }
            let mid = dind.as_ref().map_or(0, |b| le32(b, 4 * k));
            let ind = if mid == 0 {
                None
            } else {
                v.node(mid).map_err(|e| errors.push(e)).ok()
            };
            for j in 0..NIDS_PER_BLOCK {
                if out.len() >= want {
                    break;
                }
                let child = ind.as_ref().map_or(0, |b| le32(b, 4 * j));
                direct(v, child, &mut out, errors);
            }
        }
    }
    out.truncate(want);
    out
}

/// Marker in block maps for addresses lost with an unreadable node block.
const LOST: u32 = u32::MAX - 2;

fn kind_of(mode: u16) -> EntryKind {
    match mode & 0o170000 {
        0o100000 => EntryKind::File,
        0o040000 => EntryKind::Directory,
        0o120000 => EntryKind::Symlink,
        _ => EntryKind::Other,
    }
}

/// Dentries of one area: (bitmap, dentry array, names) with `n` slots.
fn dentries(bitmap: &[u8], dents: &[u8], names: &[u8], n: usize) -> Vec<(Vec<u8>, u32, u8)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < n {
        let used = bitmap.get(i / 8).is_some_and(|b| b & (1 << (i % 8)) != 0);
        if !used {
            i += 1;
            continue;
        }
        let o = i * 11;
        let ino = le32(dents, o + 4);
        let len = le16(dents, o + 8) as usize;
        let ft = dents.get(o + 10).copied().unwrap_or(0);
        let slots = len.div_ceil(8).max(1);
        if len == 0 || len > 255 || i + slots > n {
            i += 1;
            continue;
        }
        if let Some(name) = names.get(i * 8..i * 8 + len) {
            out.push((name.to_vec(), ino, ft));
        }
        i += slots;
    }
    out
}

fn block_dentries(b: &[u8]) -> Vec<(Vec<u8>, u32, u8)> {
    // 214 slots: 27-byte bitmap, 3 reserved, 214 * 11 dentries, 214 * 8 names.
    dentries(&b[0..27], &b[30..30 + 2354], &b[2384..2384 + 1712], 214)
}

fn inline_dentries(area: &[u8]) -> Vec<(Vec<u8>, u32, u8)> {
    let max = area.len();
    let n = max * 8 / ((11 + 8) * 8 + 1);
    let bm = n.div_ceil(8);
    let reserved = max.saturating_sub(n * 19 + bm);
    let d0 = bm + reserved;
    let n0 = d0 + n * 11;
    if n0 + n * 8 > max {
        return Vec::new();
    }
    dentries(&area[..bm], &area[d0..n0], &area[n0..n0 + n * 8], n)
}

struct Walk<'a, 'b, R> {
    v: &'a mut Vol<'b, R>,
    entries: Vec<Entry>,
    issues: Vec<Issue>,
    seen: HashSet<u32>,
    encrypted_files: u64,
    encrypted_dirs: u64,
}

impl<R: Read + Seek> Walk<'_, '_, R> {
    fn issue(&mut self, sev: Severity, msg: String) {
        if self.issues.len() < 10_000 {
            self.issues.push(Issue::new(sev, "f2fs", None, msg));
        }
    }

    fn file_extents(&mut self, e: &mut Entry, i: &Ino) {
        if i.inline & INLINE_DATA != 0 {
            let (off, max) = i.inline_area();
            let n = i.size.min(max as u64);
            let a = self.v.node_addr(i.ino).unwrap_or(0) as u64;
            if n > 0 {
                e.extents.push(Extent::embedded(0, a * BLK + off as u64, n));
            }
            assess(e, self.v.img);
            e.notes.push("inline data".into());
            return;
        }
        let blocks = i.size.div_ceil(BLK);
        if blocks > self.v.sb.block_count.saturating_mul(4).max(1 << 20) {
            e.set_unknown(format!(
                "recorded size {} is implausible for this volume",
                i.size
            ));
            return;
        }
        let mut errs = Vec::new();
        let map = block_map(self.v, i, blocks, &mut errs);
        let mut lost = false;
        let mut run: Option<(u64, u64, u64)> = None; // (file off, disc off, len)
        let push = |e: &mut Entry, r: Option<(u64, u64, u64)>| {
            if let Some((f, d, l)) = r {
                e.extents.push(Extent::data(f, d, l));
            }
        };
        for (k, &a) in map.iter().enumerate() {
            let fo = k as u64 * BLK;
            let len = BLK.min(i.size - fo);
            if a == LOST
                || a == COMPRESS_ADDR
                || (a != NULL_ADDR && a != NEW_ADDR && a as u64 >= self.v.sb.block_count)
            {
                lost = true;
                push(e, run.take());
                continue;
            }
            if a == NULL_ADDR || a == NEW_ADDR {
                push(e, run.take());
                e.extents.push(Extent::sparse(fo, len));
                continue;
            }
            let d = a as u64 * BLK;
            run = match run {
                Some((f, dd, l)) if dd + l == d && f + l == fo => Some((f, dd, l + len)),
                r => {
                    push(e, r);
                    Some((fo, d, len))
                }
            };
        }
        push(e, run.take());
        if lost {
            let msg = errs
                .first()
                .cloned()
                .unwrap_or_else(|| "block addresses unreadable".into());
            e.set_unknown(format!("part of the block map is lost: {msg}"));
        } else {
            assess(e, self.v.img);
        }
    }

    fn read_small(&mut self, i: &Ino, max: u64) -> Result<Vec<u8>, String> {
        if i.inline & INLINE_DATA != 0 {
            let (off, n) = i.inline_area();
            return Ok(i.b[off..off + (i.size as usize).min(n)].to_vec());
        }
        if i.size > max {
            return Err(format!("{} bytes", i.size));
        }
        let mut errs = Vec::new();
        let map = block_map(self.v, i, i.size.div_ceil(BLK), &mut errs);
        let mut out = Vec::new();
        for a in map {
            if a == NULL_ADDR || a == NEW_ADDR {
                out.extend_from_slice(&[0; BLK as usize]);
            } else {
                out.extend(
                    self.v
                        .img
                        .read_meta(a as u64 * BLK, BLK)
                        .map_err(|e| e.to_string())?,
                );
            }
        }
        out.truncate(i.size as usize);
        Ok(out)
    }

    fn dir(&mut self, comps: &[String], i: &Ino, depth: u32) {
        if depth > 256 {
            self.issue(
                Severity::Error,
                format!("{}: nested too deep", join_path(comps)),
            );
            return;
        }
        let enc = i.encrypted();
        let mut list = Vec::new();
        if i.inline & INLINE_DENTRY != 0 {
            let (off, n) = i.inline_area();
            list = inline_dentries(&i.b[off..off + n]);
        } else {
            let blocks = i.size.div_ceil(BLK).min(MAX_DIR_BLOCKS);
            let mut errs = Vec::new();
            let map = block_map(self.v, i, blocks, &mut errs);
            for e in errs {
                self.entries
                    .push(Entry::lost(comps, "directory node".into(), e, Source::F2fs));
            }
            for a in map {
                if a == NULL_ADDR || a == NEW_ADDR {
                    continue;
                }
                if a == LOST || a as u64 >= self.v.sb.block_count {
                    continue;
                }
                match self.v.img.read_meta(a as u64 * BLK, BLK) {
                    Ok(b) => list.extend(block_dentries(&b)),
                    Err(err) => self.entries.push(Entry::lost(
                        comps,
                        format!("dentry block {a}"),
                        err.to_string(),
                        Source::F2fs,
                    )),
                }
            }
        }
        for (name, ino, _ft) in list {
            if name == b"." || name == b".." || ino == 0 {
                continue;
            }
            if self.entries.len() >= MAX_ENTRIES {
                self.issue(
                    Severity::Warning,
                    format!("listing stopped at {MAX_ENTRIES} entries"),
                );
                return;
            }
            let mut c = comps.to_vec();
            if enc {
                c.push(format!("#{ino}"));
            } else {
                c.push(String::from_utf8_lossy(&name).into_owned());
            }
            let node = match self.v.node(ino) {
                Ok(b) => b,
                Err(err) => {
                    let mut e = Entry::new(c, EntryKind::File, Source::F2fs);
                    e.set_unknown(format!("inode unreadable: {err}"));
                    self.entries.push(e);
                    continue;
                }
            };
            let child = Ino::new(ino, node, &self.v.sb);
            let kind = kind_of(child.mode);
            let mut e = Entry::new(c.clone(), kind, Source::F2fs);
            e.size = Some(child.size);
            e.mode = Some(child.mode as u32);
            e.mtime = Some(child.mtime());
            if enc {
                e.notes
                    .push("name encrypted (fscrypt): shown as #inode".into());
            }
            match kind {
                EntryKind::File => {
                    if child.encrypted() {
                        self.encrypted_files += 1;
                        e.set_unknown("encrypted (fscrypt); drivesalvage does not decrypt");
                    } else if child.flags & COMPR_FL != 0 {
                        e.set_unknown("F2FS-compressed file; not supported");
                    } else {
                        self.file_extents(&mut e, &child);
                    }
                }
                EntryKind::Symlink => {
                    if child.encrypted() {
                        e.notes.push("symlink target encrypted".into());
                    } else {
                        match self.read_small(&child, 1 << 16) {
                            Ok(t) => e
                                .notes
                                .push(format!("symlink to {}", String::from_utf8_lossy(&t))),
                            Err(err) => e.notes.push(format!("symlink target unreadable: {err}")),
                        }
                    }
                }
                EntryKind::Directory if child.encrypted() => {
                    self.encrypted_dirs += 1;
                    e.notes
                        .push("encrypted directory (fscrypt): its names are not readable".into());
                }
                _ => {}
            }
            self.entries.push(e);
            if kind == EntryKind::Directory {
                if !self.seen.insert(ino) {
                    self.issue(
                        Severity::Error,
                        format!("{}: directory loop", join_path(&c)),
                    );
                    continue;
                }
                self.dir(&c, &child, depth + 1);
            }
        }
    }
}

/// Read the volume.
pub fn analyze<R: Read + Seek>(img: &mut DiscImage<R>, _opts: FsOptions) -> FsReport {
    let sb = match sb(img) {
        Ok(s) => s,
        Err(e) => {
            return empty_report(
                FsKind::F2fs,
                vec![Issue::new(Severity::Error, "f2fs", None, e)],
            )
        }
    };
    let mut rep = empty_report(FsKind::F2fs, Vec::new());
    rep.label = (!sb.name.is_empty()).then(|| sb.name.clone());
    let u: String = sb.uuid.iter().map(|b| format!("{b:02x}")).collect();
    rep.id = Some(format!(
        "{}-{}-{}-{}-{}",
        &u[0..8],
        &u[8..12],
        &u[12..16],
        &u[16..20],
        &u[20..32]
    ));
    rep.size_bytes = sb.block_count.saturating_mul(BLK);
    rep.cluster_bytes = BLK;
    let feats: Vec<&str> = FEATURE_NAMES
        .iter()
        .filter(|(b, _)| sb.feature & b != 0)
        .map(|(_, n)| *n)
        .collect();
    rep.details.insert("features".into(), feats.join(" "));
    rep.details
        .insert("blocks".into(), sb.block_count.to_string());
    if !sb.version.is_empty() {
        rep.details.insert("made_by".into(), sb.version.clone());
    }
    if sb.copy == 1 {
        rep.issues.push(Issue::new(
            Severity::Warning,
            "f2fs",
            Some(0),
            "the first superblock is unreadable; the second copy is used",
        ));
    }
    if sb.feature & FEAT_ENCRYPT != 0 {
        rep.details.insert("encryption".into(), "fbe".into());
    }
    let mut issues = Vec::new();
    let Some(cp) = checkpoint(img, &sb, &mut issues) else {
        rep.issues.extend(issues);
        rep.issues.push(Issue::new(
            Severity::Error,
            "f2fs",
            None,
            "no usable checkpoint pack: the node address table cannot be used",
        ));
        return rep;
    };
    rep.issues.extend(issues);
    rep.details.insert(
        "checkpoint".into(),
        format!("pack {} version {}", cp.pack + 1, cp.version),
    );
    let mut state = Vec::new();
    if cp.flags & CP_UMOUNT != 0 {
        state.push("cleanly unmounted");
    } else {
        state.push("not cleanly unmounted (data written after the checkpoint is not seen)");
    }
    if cp.flags & CP_ERROR != 0 {
        state.push("error flag set");
    }
    if cp.flags & CP_FSCK != 0 {
        state.push("fsck requested");
    }
    rep.details.insert("state".into(), state.join(", "));
    let _ = (cp.addr, cp.block.len());
    let root_ino = sb.root_ino;
    let mut v = Vol {
        img,
        sb,
        cp,
        nat_cache: HashMap::new(),
    };
    let root = match v.node(root_ino) {
        Ok(b) => Ino::new(root_ino, b, &v.sb),
        Err(e) => {
            rep.issues.push(Issue::new(
                Severity::Error,
                "f2fs",
                None,
                format!("root: {e}"),
            ));
            return rep;
        }
    };
    let mut w = Walk {
        v: &mut v,
        entries: Vec::new(),
        issues: Vec::new(),
        seen: HashSet::from([root_ino]),
        encrypted_files: 0,
        encrypted_dirs: 0,
    };
    w.dir(&[], &root, 0);
    if w.encrypted_files + w.encrypted_dirs > 0 {
        rep.details.insert(
            "encrypted".into(),
            format!(
                "{} files, {} directories (fscrypt)",
                w.encrypted_files, w.encrypted_dirs
            ),
        );
    }
    rep.entries = w.entries;
    rep.issues.extend(w.issues);
    rep.issues.sort_by_key(|i| std::cmp::Reverse(i.severity));
    rep.summary = Summary::of(&rep.entries);
    rep
}

#[cfg(test)]
mod tests;
