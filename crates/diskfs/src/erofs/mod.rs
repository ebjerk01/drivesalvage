// SPDX-License-Identifier: GPL-3.0-or-later
//! EROFS (Enhanced Read-Only File System, Android's system/vendor/product
//! images since Android 13 on many devices): a read-only, damage-aware
//! reader.
//!
//! [`analyze`] reads the superblock at byte 1024, walks the tree from the
//! root inode and lists every file with its extents (uncompressed layouts:
//! flat plain, flat inline with the tail packed after the inode, and
//! chunk-based with block maps or chunk indexes). Compressed files (LZ4,
//! MicroLZMA, DEFLATE; full and compact cluster indexes, big physical
//! clusters) are listed with the damage of their compressed clusters and
//! decompressed only when extracted ([`crate::prepare_entry`]).
//!
//! Provenance: written from the Linux kernel documentation
//! `Documentation/filesystems/erofs.rst` (on-disk layout overview: the
//! superblock at 1024, metadata and inode addressing by nid in 32-byte
//! slots, compact and extended inodes, the data layouts, inline tail
//! packing, directories as dirent arrays with name offsets, chunk-based
//! files, compression with logical and physical clusters), the EROFS
//! documentation site erofs.docs.kernel.org ("On-disk format" and
//! "Compression" pages), and black-box observation of images made by
//! `mkfs.erofs` (erofs-utils 1.9) and checked with `dump.erofs` and
//! `fsck.erofs --extract`. Decompression through `lz4_flex`, `lzma-rs` and
//! `flate2`. No EROFS implementation (fs/erofs, erofs-utils) was read.

mod zmap;

use std::collections::HashSet;
use std::io::{Read, Seek};

use drivesalvage_discfs::report::{assess, join_path};
use drivesalvage_discfs::{
    ByteRange, DiscImage, Entry, EntryKind, Extent, Issue, Severity, Source, Status, Summary,
};

use crate::ext::util::{crc32c, iso_time};
use crate::{empty_report, FsKind, FsOptions, FsReport};

/// Superblock magic.
pub const MAGIC: u32 = 0xE0F5_E1E2;
const SB_OFF: u64 = 1024;
/// Most entries listed.
const MAX_ENTRIES: usize = 2_000_000;
/// Largest directory or symlink read into memory.
const MAX_META_FILE: u64 = 64 << 20;
/// Note prefix that marks a compressed file for [`materialize`].
const NID_NOTE: &str = "erofs-nid ";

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

/// The superblock.
#[derive(Debug, Clone)]
pub(crate) struct Sb {
    pub(crate) blkbits: u32,
    pub(crate) root_nid: u64,
    pub(crate) inos: u64,
    pub(crate) build_time: u64,
    pub(crate) build_nsec: u32,
    pub(crate) blocks: u32,
    pub(crate) meta_blkaddr: u32,
    pub(crate) uuid: [u8; 16],
    pub(crate) name: String,
    pub(crate) compat: u32,
    pub(crate) incompat: u32,
    pub(crate) extra_devices: u16,
    pub(crate) csum_ok: Option<bool>,
}

impl Sb {
    pub(crate) fn bs(&self) -> u64 {
        1 << self.blkbits
    }

    /// LZ4 data is right-aligned in its physical cluster (leading zeros).
    pub(crate) fn zero_padding(&self) -> bool {
        self.incompat & 0x1 != 0
    }
}

const INCOMPAT_NAMES: &[(u32, &str)] = &[
    (0x1, "zero_padding"),
    (0x2, "compr_cfgs/big_pcluster"),
    (0x4, "chunked_file"),
    (0x8, "device_table/compr_head2"),
    (0x10, "ztailpacking"),
    (0x20, "fragments/dedupe"),
    (0x40, "xattr_prefixes"),
    (0x80, "48bit"),
    (0x100, "metabox"),
];

fn sb<R: Read + Seek>(img: &mut DiscImage<R>) -> Result<Sb, String> {
    let b = img
        .read_meta(SB_OFF, 128)
        .map_err(|e| format!("superblock: {e}"))?;
    if le32(&b, 0) != MAGIC {
        return Err("no EROFS magic at byte 1024".into());
    }
    let blkbits = b[12] as u32;
    if !(9..=16).contains(&blkbits) {
        return Err(format!("implausible block size 2^{blkbits}"));
    }
    let compat = le32(&b, 8);
    let mut uuid = [0u8; 16];
    uuid.copy_from_slice(&b[48..64]);
    let end = b[64..80].iter().position(|&c| c == 0).unwrap_or(16);
    let csum_ok = if compat & 1 != 0 {
        let bs = 1u64 << blkbits;
        // From byte 1024 to the end of its block; with 1 KiB blocks the
        // superblock has a block of its own (checked against mkfs.erofs -b1024).
        let len = if bs > SB_OFF { bs - SB_OFF } else { bs };
        img.read_meta(SB_OFF, len).ok().map(|mut blk| {
            let want = le32(&blk, 4);
            blk[4..8].fill(0);
            let c = crc32c(!0, &blk);
            c == want || !c == want
        })
    } else {
        None
    };
    Ok(Sb {
        blkbits,
        root_nid: le16(&b, 14) as u64,
        inos: le64(&b, 16),
        build_time: le64(&b, 24),
        build_nsec: le32(&b, 32),
        blocks: le32(&b, 36),
        meta_blkaddr: le32(&b, 40),
        uuid,
        name: String::from_utf8_lossy(&b[64..64 + end]).into_owned(),
        compat,
        incompat: le32(&b, 80),
        extra_devices: le16(&b, 86),
        csum_ok,
    })
}

/// Whether byte 0 of `img` starts an EROFS volume.
pub fn probe<R: Read + Seek>(img: &mut DiscImage<R>) -> bool {
    sb(img).is_ok()
}

/// Data layouts (i_format bits 1-3).
pub(crate) const FLAT_PLAIN: u16 = 0;
pub(crate) const COMPRESSED_FULL: u16 = 1;
pub(crate) const FLAT_INLINE: u16 = 2;
pub(crate) const COMPRESSED_COMPACT: u16 = 3;
pub(crate) const CHUNK_BASED: u16 = 4;

/// An inode.
#[derive(Debug, Clone)]
pub(crate) struct Inode {
    pub(crate) nid: u64,
    /// Byte address of the inode.
    pub(crate) addr: u64,
    /// Inode bytes (32 compact, 64 extended).
    pub(crate) isize: u64,
    /// Inline xattr bytes after the inode.
    pub(crate) xattr: u64,
    pub(crate) layout: u16,
    pub(crate) mode: u16,
    pub(crate) size: u64,
    /// `i_u`: raw block address, chunk format, compressed block count.
    pub(crate) raw: u32,
    pub(crate) mtime: Option<(u64, u32)>,
}

impl Inode {
    /// Byte position just after the inode and its inline xattrs.
    pub(crate) fn end(&self) -> u64 {
        self.addr + self.isize + self.xattr
    }
}

fn inode<R: Read + Seek>(img: &mut DiscImage<R>, sb: &Sb, nid: u64) -> Result<Inode, String> {
    let addr = (sb.meta_blkaddr as u64)
        .checked_mul(sb.bs())
        .and_then(|a| a.checked_add(nid.checked_mul(32)?))
        .ok_or("inode address overflows")?;
    let b = img
        .read_meta(addr, 32)
        .map_err(|e| format!("inode {nid}: {e}"))?;
    let fmt = le16(&b, 0);
    let extended = fmt & 1 != 0;
    let layout = (fmt >> 1) & 7;
    let icount = le16(&b, 2) as u64;
    let xattr = if icount == 0 {
        0
    } else {
        12 + (icount - 1) * 4
    };
    let (isize, size, mtime, b) = if extended {
        let e = img
            .read_meta(addr, 64)
            .map_err(|e| format!("inode {nid}: {e}"))?;
        (64, le64(&e, 8), Some((le64(&e, 32), le32(&e, 40))), e)
    } else {
        (32, le32(&b, 8) as u64, None, b)
    };
    if layout > CHUNK_BASED {
        return Err(format!("inode {nid}: unknown data layout {layout}"));
    }
    Ok(Inode {
        nid,
        addr,
        isize,
        xattr,
        layout,
        mode: le16(&b, 4),
        size,
        raw: le32(&b, 16),
        mtime,
    })
}

/// The extents of an uncompressed inode (holes as sparse extents).
fn data_extents<R: Read + Seek>(
    img: &mut DiscImage<R>,
    sb: &Sb,
    ino: &Inode,
) -> Result<Vec<Extent>, String> {
    let bs = sb.bs();
    let size = ino.size;
    let mut out = Vec::new();
    match ino.layout {
        FLAT_PLAIN | FLAT_INLINE => {
            let full = if ino.layout == FLAT_INLINE {
                size / bs * bs
            } else {
                size
            };
            if full > 0 {
                let at = (ino.raw as u64)
                    .checked_mul(bs)
                    .ok_or("block address overflows")?;
                out.push(Extent::data(0, at, full));
            }
            if ino.layout == FLAT_INLINE && size > full {
                let tail = size - full;
                // The tail must not cross a block boundary.
                let at = ino.end();
                if at % bs + tail > bs {
                    return Err(format!(
                        "inode {}: inline tail of {tail} bytes crosses a block",
                        ino.nid
                    ));
                }
                out.push(Extent::embedded(full, at, tail));
            }
        }
        CHUNK_BASED => {
            let fmt = ino.raw as u16;
            let chunkbits = sb.blkbits + (fmt & 0x1F) as u32;
            if chunkbits > 40 {
                return Err(format!("inode {}: chunk size 2^{chunkbits}", ino.nid));
            }
            let cs = 1u64 << chunkbits;
            let n = size.div_ceil(cs);
            let indexes = fmt & 0x20 != 0;
            let (base, esz) = if indexes {
                (ino.end().div_ceil(8) * 8, 8u64)
            } else {
                (ino.end(), 4u64)
            };
            if n.saturating_mul(esz) > MAX_META_FILE {
                return Err(format!("inode {}: {n} chunks", ino.nid));
            }
            let tab = img
                .read_meta(base, n * esz)
                .map_err(|e| format!("inode {} chunk table: {e}", ino.nid))?;
            for i in 0..n {
                let (dev, blk) = if indexes {
                    let o = (i * 8) as usize;
                    (le16(&tab, o + 2), le32(&tab, o + 4))
                } else {
                    (0, le32(&tab, (i * 4) as usize))
                };
                let off = i * cs;
                let len = cs.min(size - off);
                if blk == u32::MAX {
                    out.push(Extent::sparse(off, len));
                } else if dev != 0 {
                    return Err(format!(
                        "inode {}: data on extra device {dev} (multi-device images are not read)",
                        ino.nid
                    ));
                } else {
                    out.push(Extent::data(off, blk as u64 * bs, len));
                }
            }
        }
        _ => return Err("compressed".into()),
    }
    Ok(out)
}

/// The bytes of an uncompressed inode (directories, symlinks).
fn read_all<R: Read + Seek>(
    img: &mut DiscImage<R>,
    sb: &Sb,
    ino: &Inode,
) -> Result<Vec<u8>, String> {
    if ino.size > MAX_META_FILE {
        return Err(format!("{} bytes is too large", ino.size));
    }
    if matches!(ino.layout, COMPRESSED_FULL | COMPRESSED_COMPACT) {
        return zmap::read_compressed(img, sb, ino);
    }
    let mut v = vec![0u8; ino.size as usize];
    for x in data_extents(img, sb, ino)? {
        if let Some(d) = x.disc_offset {
            let b = img.read_meta(d, x.length).map_err(|e| e.to_string())?;
            v[x.file_offset as usize..x.file_end() as usize].copy_from_slice(&b);
        }
    }
    Ok(v)
}

fn kind_of(mode: u16) -> EntryKind {
    match mode & 0o170000 {
        0o100000 => EntryKind::File,
        0o040000 => EntryKind::Directory,
        0o120000 => EntryKind::Symlink,
        _ => EntryKind::Other,
    }
}

/// Parse a directory's bytes into (name, nid, file type).
fn dirents(data: &[u8], bs: usize) -> Result<Vec<(Vec<u8>, u64, u8)>, String> {
    let mut out = Vec::new();
    let mut p = 0usize;
    while p < data.len() {
        let blk = &data[p..(p + bs).min(data.len())];
        let first = le16(blk, 8) as usize;
        if first < 12 || !first.is_multiple_of(12) || first > blk.len() {
            return Err(format!("directory block at {p} is damaged"));
        }
        let n = first / 12;
        for i in 0..n {
            let o = i * 12;
            let nid = le64(blk, o);
            let off = le16(blk, o + 8) as usize;
            let ft = blk[o + 10];
            let end = if i + 1 < n {
                le16(blk, o + 20) as usize
            } else {
                blk.len()
            };
            if off < first || end > blk.len() || off > end {
                return Err(format!("directory block at {p}: bad name offsets"));
            }
            let mut name = &blk[off..end];
            if i + 1 == n {
                let z = name.iter().position(|&c| c == 0).unwrap_or(name.len());
                name = &name[..z];
            }
            out.push((name.to_vec(), nid, ft));
        }
        p += bs;
    }
    Ok(out)
}

struct Walk<'a, R> {
    img: &'a mut DiscImage<R>,
    sb: Sb,
    entries: Vec<Entry>,
    issues: Vec<Issue>,
    seen: HashSet<u64>,
    compressed: u64,
}

impl<R: Read + Seek> Walk<'_, R> {
    fn time(&self, ino: &Inode) -> String {
        let (s, ns) = ino
            .mtime
            .unwrap_or((self.sb.build_time, self.sb.build_nsec));
        iso_time(s.min(i64::MAX as u64) as i64, ns)
    }

    fn entry(&mut self, comps: Vec<String>, ino: &Inode) -> Entry {
        let kind = kind_of(ino.mode);
        let mut e = Entry::new(comps, kind, Source::Erofs);
        e.size = Some(ino.size);
        e.mode = Some(ino.mode as u32);
        e.mtime = Some(self.time(ino));
        if kind == EntryKind::File {
            if matches!(ino.layout, COMPRESSED_FULL | COMPRESSED_COMPACT) {
                self.compressed += 1;
                match zmap::extents(self.img, &self.sb, ino) {
                    Ok(z) => {
                        let mut bad = Vec::new();
                        for x in &z {
                            let (s, n) = x.physical(&self.sb);
                            if !self.img.bad_in(s, s + n).is_empty() {
                                bad.push(ByteRange::new(x.lstart, x.lstart + x.llen));
                            }
                        }
                        if ino.size > 0 {
                            e.extents.push(Extent::synthetic(0, ino.size));
                        }
                        e.notes.push(format!(
                            "compressed ({}); decompressed when extracted",
                            zmap::algorithms(&z)
                        ));
                        e.notes.push(format!("{NID_NOTE}{}", ino.nid));
                        if !bad.is_empty() {
                            let bad = drivesalvage_discfs::BadRanges::from_ranges(bad)
                                .ranges()
                                .to_vec();
                            e.status = Status::Damaged {
                                bad_bytes: bad.iter().map(ByteRange::len).sum(),
                                bad_byte_ranges: bad,
                            };
                        }
                    }
                    Err(err) => e.set_unknown(format!("compressed file: {err}")),
                }
                return e;
            }
            match data_extents(self.img, &self.sb, ino) {
                Ok(x) => {
                    e.extents = x;
                    assess(&mut e, self.img);
                }
                Err(err) => e.set_unknown(err),
            }
        } else if kind == EntryKind::Symlink {
            match read_all(self.img, &self.sb, ino) {
                Ok(t) => e
                    .notes
                    .push(format!("symlink to {}", String::from_utf8_lossy(&t))),
                Err(err) => e.notes.push(format!("symlink target unreadable: {err}")),
            }
        }
        e
    }

    fn dir(&mut self, comps: &[String], ino: &Inode, depth: u32) {
        if depth > 256 {
            self.issues.push(Issue::new(
                Severity::Error,
                "erofs",
                None,
                format!("{}: directories nested too deep", join_path(comps)),
            ));
            return;
        }
        let data = match read_all(self.img, &self.sb, ino) {
            Ok(d) => d,
            Err(err) => {
                self.entries.push(Entry::lost(
                    comps,
                    format!("directory nid {}", ino.nid),
                    err.clone(),
                    Source::Erofs,
                ));
                self.issues.push(Issue::new(
                    Severity::Error,
                    "erofs",
                    None,
                    format!("{}: directory unreadable: {err}", join_path(comps)),
                ));
                return;
            }
        };
        let list = match dirents(&data, self.sb.bs() as usize) {
            Ok(l) => l,
            Err(err) => {
                self.issues.push(Issue::new(
                    Severity::Error,
                    "erofs",
                    None,
                    format!("{}: {err}", join_path(comps)),
                ));
                Vec::new()
            }
        };
        for (name, nid, _ft) in list {
            if name == b"." || name == b".." {
                continue;
            }
            if self.entries.len() >= MAX_ENTRIES {
                self.issues.push(Issue::new(
                    Severity::Warning,
                    "erofs",
                    None,
                    format!("listing stopped at {MAX_ENTRIES} entries"),
                ));
                return;
            }
            let mut c = comps.to_vec();
            c.push(String::from_utf8_lossy(&name).into_owned());
            let child = match inode(self.img, &self.sb, nid) {
                Ok(i) => i,
                Err(err) => {
                    let mut e = Entry::new(c, EntryKind::File, Source::Erofs);
                    e.set_unknown(err);
                    self.entries.push(e);
                    continue;
                }
            };
            let e = self.entry(c.clone(), &child);
            let is_dir = e.kind == EntryKind::Directory;
            self.entries.push(e);
            if is_dir {
                if !self.seen.insert(nid) {
                    self.issues.push(Issue::new(
                        Severity::Error,
                        "erofs",
                        None,
                        format!("{}: directory loop", join_path(&c)),
                    ));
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
                FsKind::Erofs,
                vec![Issue::new(Severity::Error, "erofs", None, e)],
            )
        }
    };
    let mut rep = empty_report(FsKind::Erofs, Vec::new());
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
    rep.size_bytes = sb.blocks as u64 * sb.bs();
    rep.cluster_bytes = sb.bs();
    let d = &mut rep.details;
    d.insert("block_size".into(), sb.bs().to_string());
    d.insert("inodes".into(), sb.inos.to_string());
    d.insert("root_nid".into(), sb.root_nid.to_string());
    d.insert(
        "build_time".into(),
        iso_time(sb.build_time.min(i64::MAX as u64) as i64, 0),
    );
    let feats: Vec<&str> = INCOMPAT_NAMES
        .iter()
        .filter(|(b, _)| sb.incompat & b != 0)
        .map(|(_, n)| *n)
        .collect();
    d.insert("features".into(), feats.join(" "));
    d.insert("compat_features".into(), format!("{:#x}", sb.compat));
    if let Some(ok) = sb.csum_ok {
        d.insert(
            "superblock_checksum".into(),
            if ok { "ok" } else { "MISMATCH" }.into(),
        );
        if !ok {
            rep.issues.push(Issue::new(
                Severity::Warning,
                "erofs",
                Some(0),
                "the superblock checksum does not match",
            ));
        }
    }
    if sb.extra_devices > 0 {
        rep.issues.push(Issue::new(
            Severity::Warning,
            "erofs",
            None,
            format!(
                "the image uses {} extra device(s); data stored there is not read",
                sb.extra_devices
            ),
        ));
    }
    let root = match inode(img, &sb, sb.root_nid) {
        Ok(r) => r,
        Err(e) => {
            rep.issues.push(Issue::new(
                Severity::Error,
                "erofs",
                None,
                format!("root: {e}"),
            ));
            return rep;
        }
    };
    let mut w = Walk {
        img,
        sb: sb.clone(),
        entries: Vec::new(),
        issues: Vec::new(),
        seen: HashSet::from([sb.root_nid]),
        compressed: 0,
    };
    w.dir(&[], &root, 0);
    if w.compressed > 0 {
        rep.details
            .insert("compressed_files".into(), w.compressed.to_string());
    }
    rep.entries = w.entries;
    rep.issues.extend(w.issues);
    rep.issues.sort_by_key(|i| std::cmp::Reverse(i.severity));
    rep.summary = Summary::of(&rep.entries);
    rep
}

/// For a compressed file listed by [`analyze`]: decompress it into
/// [`Entry::synthetic`] (damaged clusters as zeros) so the generic
/// extraction can write it. Other entries are left alone.
pub fn materialize<R: Read + Seek>(img: &mut DiscImage<R>, e: &mut Entry) -> Result<(), String> {
    let Some(nid) = e
        .notes
        .iter()
        .find_map(|n| n.strip_prefix(NID_NOTE)?.parse::<u64>().ok())
    else {
        return Ok(());
    };
    if !e.synthetic.is_empty() || e.size == Some(0) {
        return Ok(());
    }
    let sb = sb(img)?;
    let ino = inode(img, &sb, nid)?;
    e.synthetic = zmap::read_compressed_lossy(img, &sb, &ino)?;
    Ok(())
}

#[cfg(test)]
mod tests;
