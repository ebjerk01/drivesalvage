// SPDX-License-Identifier: GPL-3.0-or-later
//! UDF writer: volume recognition, volume descriptor sequences, integrity,
//! anchors, file set, file entries and directories, with an optional metadata
//! partition and mirror.
//!
//! # Provenance
//!
//! Written from ECMA-167 3rd edition (June 1997) and OSTA "Universal Disk Format
//! Specification" revisions 1.02, 2.01, 2.50 and 2.60 (free PDFs):
//! - ECMA-167 2/9.1-9.3 volume recognition sequence (`BEA01`, `NSR02` / `NSR03`,
//!   `TEA01`), after the ISO 9660 descriptors from sector 16;
//! - 3/7.1 extent_ad, 3/7.2 descriptor tag (checksum of bytes 0-3 and 5-15, CRC
//!   over the bytes after the tag, tag location), 1/7.4 regid, 1/7.2.12 dstring,
//!   1/7.2.1 charspec (CS0, "OSTA Compressed Unicode", UDF 2.1.2);
//! - 3/8.4.2.1 anchors at sector 256 and N-256 and N (UDF 2.2.3: at least two),
//!   3/10.2 AVDP; 3/10.1 PVD, 3/10.4 IUVD (UDF 2.2.7 "*UDF LV Info"), 3/10.5 PD
//!   (access type 1, read-only), 3/10.6 LVD with 3/10.7.2 Type 1 and UDF 2.2.10
//!   metadata partition maps, 3/10.8 USD, 3/10.9 TD, 3/10.10 LVID (UDF 2.2.6:
//!   implementation use with file and directory counts and revisions; logical
//!   volume header with the next unique ID, UDF 3.2.1);
//! - 4/14.1 FSD, 4/14.4 FID (UDF 2.3.4: unique ID in the ICB implementation use
//!   for 2.00+), 4/14.6 ICB tag (strategy 4, file types 4 directory, 5 file,
//!   6/7 devices, 9 FIFO, 10 socket, 12 symbolic link, 250/251 metadata file and
//!   mirror), 4/14.9 FE and 4/14.17 EFE, 4/14.9.5 permissions, 4/14.14.1 short_ad
//!   and 4/14.14.2 long_ad (extent length below 2^30), allocation type 3 for data
//!   embedded in the entry, 4/14.16.1 path components of a symbolic link (type 2
//!   root, 3 parent, 4 current, 5 named);
//! - UDF 2.2.13 metadata file and metadata mirror file (2.50+), with the
//!   duplicate flag set and a separate copy.
//!
//! No UDF implementation's source code was read. Original code.

use crate::bytes::{crc_itu, fnv64, put, put16, put32, put64, sectors, u32_of, SECTOR};
use crate::error::MasterError;
use crate::flat::{posix_mode, FKind, Flat};
use crate::names::{cs0, UdfNamer};
use crate::plan::{UdfRevision, VolumeIds};
use crate::time::Time;
use crate::tree::{Source, SpecialKind};

const TAG_PVD: u16 = 1;
const TAG_AVDP: u16 = 2;
const TAG_IUVD: u16 = 4;
const TAG_PD: u16 = 5;
const TAG_LVD: u16 = 6;
const TAG_USD: u16 = 7;
const TAG_TD: u16 = 8;
const TAG_LVID: u16 = 9;
const TAG_FSD: u16 = 256;
const TAG_FID: u16 = 257;
const TAG_FE: u16 = 261;
const TAG_EFE: u16 = 266;

/// First sector of the main volume descriptor sequence.
pub(crate) const MAIN_VDS: u64 = 32;
/// First sector of the reserve volume descriptor sequence.
pub(crate) const RESERVE_VDS: u64 = 48;
/// Sectors reserved for each sequence (UDF 2.2.3: at least 16).
pub(crate) const VDS_LEN: u64 = 16;
/// Logical volume integrity sequence (LVID and TD).
pub(crate) const LVIS: u64 = 64;
/// Fixed anchor.
pub(crate) const ANCHOR: u64 = 256;
/// Metadata allocation and alignment unit in blocks (UDF 2.2.10: an ECC block
/// multiple; 32 blocks suits DVD and BD).
pub(crate) const META_UNIT: u64 = 32;
/// Largest extent length in one allocation descriptor that is a whole number of
/// blocks (ECMA-167 4/14.14.1.1: 30-bit length).
const AD_MAX: u64 = 0x3FFF_F800;
/// Allocation descriptors that fit in one (extended) file entry block.
const MAX_ADS: u64 = (SECTOR - 216) / 16;
/// Largest file this writer records in UDF (one entry block of long_ads).
pub(crate) const MAX_FILE: u64 = AD_MAX * MAX_ADS;

const IMPL_ID: &str = "*drivesalvage";

impl UdfRevision {
    pub(crate) fn efe(self) -> bool {
        matches!(self, UdfRevision::V250 | UdfRevision::V260)
    }

    pub(crate) fn metadata(self) -> bool {
        matches!(self, UdfRevision::V250 | UdfRevision::V260)
    }

    fn dver(self) -> u16 {
        if self == UdfRevision::V102 {
            2
        } else {
            3
        }
    }

    fn nsr(self) -> &'static [u8; 5] {
        if self == UdfRevision::V102 {
            b"NSR02"
        } else {
            b"NSR03"
        }
    }

    fn min_read(self) -> u16 {
        match self {
            UdfRevision::V260 => 0x0250,
            r => r.code(),
        }
    }
}

/// Fill the descriptor tag of `b` (the whole descriptor, exact length).
fn tag(b: &mut [u8], id: u16, ver: u16, loc: u32) {
    put16(b, 0, id);
    put16(b, 2, ver);
    b[5] = 0;
    put16(b, 6, 0);
    let crc_len = b.len() - 16;
    put16(b, 10, crc_len as u16);
    let crc = crc_itu(&b[16..]);
    put16(b, 8, crc);
    put32(b, 12, loc);
    b[4] = b[..16]
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != 4)
        .fold(0u8, |a, (_, &x)| a.wrapping_add(x));
}

fn regid(ident: &str, suffix: [u8; 8]) -> [u8; 32] {
    let mut r = [0u8; 32];
    let id = ident.as_bytes();
    r[1..1 + id.len().min(23)].copy_from_slice(&id[..id.len().min(23)]);
    r[24..].copy_from_slice(&suffix);
    r
}

/// UDF 2.1.5.3 suffixes.
fn domain_suffix(rev: UdfRevision) -> [u8; 8] {
    let c = rev.code().to_le_bytes();
    [c[0], c[1], 0, 0, 0, 0, 0, 0]
}

fn udf_suffix(rev: UdfRevision) -> [u8; 8] {
    domain_suffix(rev)
}

fn impl_regid() -> [u8; 32] {
    regid(IMPL_ID, [0; 8])
}

fn charspec() -> [u8; 64] {
    let mut c = [0u8; 64];
    let s = b"OSTA Compressed Unicode";
    c[1..1 + s.len()].copy_from_slice(s);
    c
}

/// A dstring field of `len` bytes (length in the last byte).
fn dstring(s: &str, len: usize) -> Vec<u8> {
    let mut v = vec![0u8; len];
    if s.is_empty() {
        return v;
    }
    let (b, _) = cs0(s, len - 1);
    v[..b.len()].copy_from_slice(&b);
    v[len - 1] = b.len() as u8;
    v
}

fn long_ad(len: u64, lbn: u32, pref: u16, uid: Option<u64>) -> [u8; 16] {
    let mut a = [0u8; 16];
    put32(&mut a, 0, len as u32);
    put32(&mut a, 4, lbn);
    put16(&mut a, 8, pref);
    if let Some(u) = uid {
        put32(&mut a, 12, u as u32);
    }
    a
}

fn short_ad(len: u64, pos: u32) -> [u8; 8] {
    let mut a = [0u8; 8];
    put32(&mut a, 0, len as u32);
    put32(&mut a, 4, pos);
    a
}

/// ECMA-167 4/14.9.5 permissions from POSIX bits; delete and change-attribute
/// follow write.
fn permissions(mode: u32) -> u32 {
    let class = |rwx: u32| -> u32 {
        let (r, w, x) = (rwx & 4 != 0, rwx & 2 != 0, rwx & 1 != 0);
        u32::from(x) | u32::from(w) << 1 | u32::from(r) << 2 | u32::from(w) << 3 | u32::from(w) << 4
    };
    class(mode & 7) | class((mode >> 3) & 7) << 5 | class((mode >> 6) & 7) << 10
}

/// Whether every component of a symbolic link target fits one ECMA-167
/// 4/14.16.1 path component (its identifier length is one byte, so at most 255
/// CS0 bytes). A link that does not fit cannot be recorded faithfully.
pub(crate) fn link_fits(target: &str) -> bool {
    target
        .split('/')
        .filter(|c| !c.is_empty() && *c != "." && *c != "..")
        .all(|c| !cs0(c, 255).1)
}

/// ECMA-167 4/14.16.1 path components of a symbolic link target. Components
/// longer than 255 CS0 bytes are cut: callers check [`link_fits`] first.
pub(crate) fn path_components(target: &str) -> Vec<u8> {
    let mut v = Vec::new();
    if target.starts_with('/') {
        v.extend_from_slice(&[2, 0, 0, 0]);
    }
    for c in target.split('/').filter(|c| !c.is_empty()) {
        match c {
            "." => v.extend_from_slice(&[4, 0, 0, 0]),
            ".." => v.extend_from_slice(&[3, 0, 0, 0]),
            _ => {
                let (id, _) = cs0(c, 255);
                v.extend_from_slice(&[5, id.len() as u8, 0, 0]);
                v.extend_from_slice(&id);
            }
        }
    }
    v
}

#[derive(Debug, Clone)]
pub(crate) struct UdfEntry {
    pub node: usize,
    pub parent: usize,
    /// File entry block (in the partition that holds the metadata).
    pub fe: u32,
    pub uid: u64,
    /// Children: (entry, CS0 identifier).
    pub kids: Vec<(usize, Vec<u8>)>,
    /// Directory stream: first block and length.
    pub stream: (u32, u64),
    /// Data recorded inside the entry.
    pub embed: Option<Vec<u8>>,
    /// Data of a symbolic link too long to embed.
    pub link_data: Option<(usize, u64)>,
}

#[derive(Debug, Clone)]
pub(crate) struct UdfTree {
    pub rev: UdfRevision,
    pub entries: Vec<UdfEntry>,
    /// Blocks of the metadata area: FSD, TD, entries, directory streams.
    pub meta_blocks: u64,
    pub files: u32,
    pub dirs: u32,
    pub next_uid: u64,
    pub renamed: u64,
    pub embedded: u64,
}

impl UdfTree {
    fn header(rev: UdfRevision) -> usize {
        if rev.efe() {
            216
        } else {
            176
        }
    }

    pub(crate) fn build(
        fl: &mut Flat,
        rev: UdfRevision,
        embed: bool,
    ) -> Result<UdfTree, MasterError> {
        let cap = SECTOR as usize - Self::header(rev);
        let mut entries: Vec<UdfEntry> = Vec::new();
        let mut of_node: Vec<Option<usize>> = vec![None; fl.nodes.len()];
        for i in 0..fl.nodes.len() {
            if !fl.nodes[i].udf {
                continue;
            }
            let parent = of_node[fl.nodes[i].parent].unwrap_or(0);
            of_node[i] = Some(entries.len());
            let uid = if i == 0 { 0 } else { 15 + entries.len() as u64 };
            entries.push(UdfEntry {
                node: i,
                parent,
                fe: 0,
                uid,
                kids: Vec::new(),
                stream: (0, 0),
                embed: None,
                link_data: None,
            });
        }
        let mut t = UdfTree {
            rev,
            next_uid: 16 + entries.len() as u64,
            entries,
            meta_blocks: 0,
            files: 0,
            dirs: 0,
            renamed: 0,
            embedded: 0,
        };
        for e in 0..t.entries.len() {
            let n = t.entries[e].node;
            match fl.nodes[n].kind.clone() {
                FKind::Dir => {
                    t.dirs += 1;
                    let mut namer = UdfNamer::new();
                    for &c in &fl.nodes[n].children {
                        if let Some(ce) = of_node[c] {
                            let (v, ch) = namer.name(&fl.nodes[c].name);
                            t.renamed += u64::from(ch);
                            t.entries[e].kids.push((ce, v));
                        }
                    }
                }
                FKind::File { data, size } => {
                    t.files += 1;
                    if let Some(d) = data {
                        if embed && size as usize <= cap {
                            t.entries[e].embed =
                                Some(fl.data[d].source.read_all(size, cap as u64)?);
                            t.embedded += 1;
                        } else {
                            fl.data[d].used = true;
                        }
                    }
                }
                FKind::Symlink(target) => {
                    t.files += 1;
                    let b = path_components(&target);
                    if b.len() <= cap {
                        t.entries[e].embed = Some(b);
                    } else {
                        let len = b.len() as u64;
                        let d = fl.add_data(Source::bytes(b), len, fl.path(n), 0);
                        t.entries[e].link_data = Some((d, len));
                    }
                }
                FKind::Special(_) => t.files += 1,
            }
        }
        // Blocks: 0 FSD, 1 TD, then one per entry, then directory streams.
        let mut cur = 2 + t.entries.len() as u64;
        for e in 0..t.entries.len() {
            t.entries[e].fe = u32_of(2 + e as u64);
            if matches!(fl.nodes[t.entries[e].node].kind, FKind::Dir) {
                let len: u64 = 40
                    + t.entries[e]
                        .kids
                        .iter()
                        .map(|(_, name)| (38 + name.len() as u64).div_ceil(4) * 4)
                        .sum::<u64>();
                t.entries[e].stream = (u32_of(cur), len);
                cur += sectors(len);
            }
        }
        t.meta_blocks = cur;
        Ok(t)
    }

    /// The metadata area: FSD, TD, entries and directory streams, in blocks
    /// from 0. `meta_pref` is the partition reference they are addressed through;
    /// file data lies in partition reference 0 from `part_start`.
    pub(crate) fn meta_area(&self, fl: &Flat, c: &Ctx) -> Vec<u8> {
        let s = SECTOR as usize;
        let mut area = vec![0u8; self.meta_blocks as usize * s];
        put(&mut area, 0, &self.fsd(c));
        put(&mut area, s, &td(self.rev, 1));
        for e in 0..self.entries.len() {
            let fe = self.file_entry(fl, c, e);
            put(&mut area, self.entries[e].fe as usize * s, &fe);
            if matches!(fl.nodes[self.entries[e].node].kind, FKind::Dir) {
                let st = self.stream(c, e);
                put(&mut area, self.entries[e].stream.0 as usize * s, &st);
            }
        }
        area
    }

    fn fsd(&self, c: &Ctx) -> Vec<u8> {
        let mut b = vec![0u8; 512];
        put(&mut b, 16, &c.vt.udf());
        put16(&mut b, 28, 3);
        put16(&mut b, 30, 3);
        put32(&mut b, 32, 1);
        put32(&mut b, 36, 1);
        put(&mut b, 48, &charspec());
        put(&mut b, 112, &dstring(&c.ids.volume, 128));
        put(&mut b, 240, &charspec());
        put(&mut b, 304, &dstring(&c.ids.volume, 32));
        put(
            &mut b,
            400,
            &long_ad(SECTOR, self.entries[0].fe, c.meta_pref, None),
        );
        put(
            &mut b,
            416,
            &regid("*OSTA UDF Compliant", domain_suffix(self.rev)),
        );
        tag(&mut b, TAG_FSD, self.rev.dver(), 0);
        b
    }

    fn file_entry(&self, fl: &Flat, c: &Ctx, e: usize) -> Vec<u8> {
        let ent = &self.entries[e];
        let node = &fl.nodes[ent.node];
        let efe = self.rev.efe();
        let base = Self::header(self.rev);
        let data_ads = |sector: u64, size: u64| -> Vec<u8> {
            let mut v = Vec::new();
            let mut off = 0;
            while off < size {
                let len = AD_MAX.min(size - off);
                let lbn = u32_of(sector - c.part_start + off / SECTOR);
                v.extend_from_slice(&long_ad(len, lbn, 0, None));
                off += len;
            }
            v
        };
        let (ftype, ad_type, ads, info, blocks): (u8, u16, Vec<u8>, u64, u64) = match &node.kind {
            FKind::Dir => (
                4,
                1,
                long_ad(ent.stream.1, ent.stream.0, c.meta_pref, None).to_vec(),
                ent.stream.1,
                sectors(ent.stream.1),
            ),
            FKind::File { data, size } => match (&ent.embed, data) {
                (Some(b), _) => (5, 3, b.clone(), *size, 0),
                (None, Some(d)) => (
                    5,
                    1,
                    data_ads(fl.data[*d].sector, *size),
                    *size,
                    sectors(*size),
                ),
                (None, None) => (5, 1, Vec::new(), 0, 0),
            },
            FKind::Symlink(_) => match (&ent.embed, ent.link_data) {
                (Some(b), _) => (12, 3, b.clone(), b.len() as u64, 0),
                (None, Some((d, len))) => {
                    (12, 1, data_ads(fl.data[d].sector, len), len, sectors(len))
                }
                (None, None) => (12, 1, Vec::new(), 0, 0),
            },
            FKind::Special(k) => (
                match k {
                    SpecialKind::Block { .. } => 6,
                    SpecialKind::Char { .. } => 7,
                    SpecialKind::Fifo => 9,
                    SpecialKind::Socket => 10,
                },
                1,
                Vec::new(),
                0,
                0,
            ),
        };
        let mode = posix_mode(node);
        // ICB flags: allocation type; setuid, setgid, sticky (4/14.6.8 bits 6-8).
        let mut flags = ad_type;
        if mode & 0o4000 != 0 {
            flags |= 1 << 6;
        }
        if mode & 0o2000 != 0 {
            flags |= 1 << 7;
        }
        if mode & 0o1000 != 0 {
            flags |= 1 << 8;
        }
        let links = match node.kind {
            FKind::Dir => {
                1 + ent
                    .kids
                    .iter()
                    .filter(|(k, _)| matches!(fl.nodes[self.entries[*k].node].kind, FKind::Dir))
                    .count() as u16
            }
            _ => 1,
        };
        let mut b = vec![0u8; base + ads.len()];
        // ICB tag (4/14.6).
        put16(&mut b, 20, 4);
        put16(&mut b, 24, 1);
        b[27] = ftype;
        put16(&mut b, 34, flags);
        put32(&mut b, 36, node.meta.uid);
        put32(&mut b, 40, node.meta.gid);
        put32(&mut b, 44, permissions(mode));
        put16(&mut b, 48, links);
        put64(&mut b, 56, info);
        let t = node.meta.mtime.udf();
        if efe {
            put64(&mut b, 64, info);
            put64(&mut b, 72, blocks);
            put(&mut b, 80, &t);
            put(&mut b, 92, &t);
            put(&mut b, 104, &t);
            put(&mut b, 116, &t);
            put32(&mut b, 128, 1);
            put(&mut b, 168, &impl_regid());
            put64(&mut b, 200, ent.uid);
            put32(&mut b, 212, ads.len() as u32);
        } else {
            put64(&mut b, 64, blocks);
            put(&mut b, 72, &t);
            put(&mut b, 84, &t);
            put(&mut b, 96, &t);
            put32(&mut b, 108, 1);
            put(&mut b, 128, &impl_regid());
            put64(&mut b, 160, ent.uid);
            put32(&mut b, 172, ads.len() as u32);
        }
        put(&mut b, base, &ads);
        tag(
            &mut b,
            if efe { TAG_EFE } else { TAG_FE },
            self.rev.dver(),
            ent.fe,
        );
        b
    }

    fn fid(&self, c: &Ctx, chars: u8, target: usize, name: &[u8], loc: u32) -> Vec<u8> {
        let kid = &self.entries[target];
        let len = (38 + name.len()).div_ceil(4) * 4;
        let mut b = vec![0u8; len];
        put16(&mut b, 16, 1);
        b[18] = chars;
        b[19] = name.len() as u8;
        let uid = (self.rev != UdfRevision::V102).then_some(kid.uid);
        put(&mut b, 20, &long_ad(SECTOR, kid.fe, c.meta_pref, uid));
        put(&mut b, 38, name);
        tag(&mut b, TAG_FID, self.rev.dver(), loc);
        b
    }

    fn stream(&self, c: &Ctx, e: usize) -> Vec<u8> {
        let ent = &self.entries[e];
        let (lbn, len) = ent.stream;
        let at = |off: usize| lbn + (off as u64 / SECTOR) as u32;
        let mut s = self.fid(c, 0x0A, ent.parent, &[], at(0));
        for (k, name) in &ent.kids {
            let dir = !self.entries[*k].kids.is_empty() || self.entries[*k].stream.1 > 0;
            let chars = if dir { 0x02 } else { 0 };
            let f = self.fid(c, chars, *k, name, at(s.len()));
            s.extend_from_slice(&f);
        }
        debug_assert_eq!(s.len() as u64, len);
        s
    }
}

/// Addresses and identity the UDF structures need.
pub(crate) struct Ctx<'a> {
    pub ids: &'a VolumeIds,
    pub vt: Time,
    /// First sector of the physical partition.
    pub part_start: u64,
    /// Partition reference of the FSD, entries and directories (1 with a
    /// metadata partition).
    pub meta_pref: u16,
}

/// The metadata partition's files (UDF 2.2.13), in physical partition blocks.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MetaFiles {
    pub main_fe: u32,
    pub mirror_fe: u32,
    pub main_start: u32,
    pub mirror_start: u32,
    pub blocks: u64,
}

/// What the volume structures need.
pub(crate) struct Volume<'a> {
    pub rev: UdfRevision,
    pub ids: &'a VolumeIds,
    pub vt: Time,
    pub part_start: u64,
    pub part_len: u64,
    pub meta: Option<MetaFiles>,
    pub files: u32,
    pub dirs: u32,
    pub next_uid: u64,
}

fn td(rev: UdfRevision, loc: u32) -> Vec<u8> {
    let mut b = vec![0u8; 512];
    tag(&mut b, TAG_TD, rev.dver(), loc);
    b
}

fn sector_of(mut b: Vec<u8>) -> Vec<u8> {
    b.resize(SECTOR as usize, 0);
    b
}

impl Volume<'_> {
    /// Volume recognition sequence: BEA01, NSR0x, TEA01 (three sectors).
    pub(crate) fn vrs(&self) -> Vec<u8> {
        let mut v = vec![0u8; 3 * SECTOR as usize];
        for (i, id) in [b"BEA01", self.rev.nsr(), b"TEA01"].iter().enumerate() {
            let o = i * SECTOR as usize;
            put(&mut v, o + 1, *id);
            v[o + 6] = 1;
        }
        v
    }

    fn volume_set_id(&self) -> String {
        let h = fnv64(self.vt.secs as u64, self.ids.volume.as_bytes());
        format!(
            "{:08X}{:08X}{}",
            self.vt.secs as u32, h as u32, self.ids.volume
        )
    }

    /// A volume descriptor sequence starting at `start` (6 sectors).
    pub(crate) fn vds(&self, start: u64) -> Vec<u8> {
        let ver = self.rev.dver();
        let loc = |k: u64| u32_of(start + k);
        let mut out = Vec::new();
        // PVD.
        let mut b = vec![0u8; 512];
        put32(&mut b, 16, 0);
        put(&mut b, 24, &dstring(&self.ids.volume, 32));
        put16(&mut b, 56, 1);
        put16(&mut b, 58, 1);
        put16(&mut b, 60, 2);
        put16(&mut b, 62, 3);
        put32(&mut b, 64, 1);
        put32(&mut b, 68, 1);
        put(&mut b, 72, &dstring(&self.volume_set_id(), 128));
        put(&mut b, 200, &charspec());
        put(&mut b, 264, &charspec());
        put(&mut b, 344, &impl_regid());
        put(&mut b, 376, &self.vt.udf());
        put(&mut b, 388, &impl_regid());
        tag(&mut b, TAG_PVD, ver, loc(0));
        out.extend(sector_of(b));
        // IUVD.
        let mut b = vec![0u8; 512];
        put32(&mut b, 16, 1);
        put(&mut b, 20, &regid("*UDF LV Info", udf_suffix(self.rev)));
        put(&mut b, 52, &charspec());
        put(&mut b, 116, &dstring(&self.ids.volume, 128));
        put(&mut b, 352, &impl_regid());
        tag(&mut b, TAG_IUVD, ver, loc(1));
        out.extend(sector_of(b));
        // PD.
        let mut b = vec![0u8; 512];
        put32(&mut b, 16, 2);
        put16(&mut b, 20, 1);
        put16(&mut b, 22, 0);
        let nsr = if self.rev == UdfRevision::V102 {
            "+NSR02"
        } else {
            "+NSR03"
        };
        put(&mut b, 24, &regid(nsr, [0; 8]));
        put32(&mut b, 184, 1);
        put32(&mut b, 188, u32_of(self.part_start));
        put32(&mut b, 192, u32_of(self.part_len));
        put(&mut b, 196, &impl_regid());
        tag(&mut b, TAG_PD, ver, loc(2));
        out.extend(sector_of(b));
        // LVD.
        let mut maps = vec![1u8, 6];
        maps.extend_from_slice(&1u16.to_le_bytes());
        maps.extend_from_slice(&0u16.to_le_bytes());
        if let Some(m) = &self.meta {
            let mut t2 = [0u8; 64];
            t2[0] = 2;
            t2[1] = 64;
            put(
                &mut t2,
                4,
                &regid("*UDF Metadata Partition", udf_suffix(self.rev)),
            );
            put16(&mut t2, 36, 1);
            put16(&mut t2, 38, 0);
            put32(&mut t2, 40, m.main_fe);
            put32(&mut t2, 44, m.mirror_fe);
            put32(&mut t2, 48, u32::MAX);
            put32(&mut t2, 52, META_UNIT as u32);
            put16(&mut t2, 56, META_UNIT as u16);
            t2[58] = 1;
            maps.extend_from_slice(&t2);
        }
        let nmaps: u32 = if self.meta.is_some() { 2 } else { 1 };
        let mut b = vec![0u8; 440 + maps.len()];
        put32(&mut b, 16, 3);
        put(&mut b, 20, &charspec());
        put(&mut b, 84, &dstring(&self.ids.volume, 128));
        put32(&mut b, 212, SECTOR as u32);
        put(
            &mut b,
            216,
            &regid("*OSTA UDF Compliant", domain_suffix(self.rev)),
        );
        let meta_pref = u16::from(self.meta.is_some());
        put(&mut b, 248, &long_ad(SECTOR, 0, meta_pref, None));
        put32(&mut b, 264, maps.len() as u32);
        put32(&mut b, 268, nmaps);
        put(&mut b, 272, &impl_regid());
        put32(&mut b, 432, 2 * SECTOR as u32);
        put32(&mut b, 436, LVIS as u32);
        put(&mut b, 440, &maps);
        tag(&mut b, TAG_LVD, ver, loc(3));
        out.extend(sector_of(b));
        // USD (no free space: the partition is read-only and full).
        let mut b = vec![0u8; 24];
        put32(&mut b, 16, 4);
        tag(&mut b, TAG_USD, ver, loc(4));
        out.extend(sector_of(b));
        out.extend(sector_of(td(self.rev, loc(5))));
        out
    }

    /// Logical volume integrity descriptor and TD (two sectors at [`LVIS`]).
    pub(crate) fn lvid(&self) -> Vec<u8> {
        let n: usize = if self.meta.is_some() { 2 } else { 1 };
        let l_iu = 46usize;
        let mut b = vec![0u8; 80 + 8 * n + l_iu];
        put(&mut b, 16, &self.vt.udf());
        put32(&mut b, 28, 1);
        put64(&mut b, 40, self.next_uid);
        put32(&mut b, 72, n as u32);
        put32(&mut b, 76, l_iu as u32);
        // Free space table: zeros. Size table.
        put32(&mut b, 80 + 4 * n, u32_of(self.part_len));
        if let Some(m) = &self.meta {
            put32(&mut b, 84 + 4 * n, u32_of(m.blocks));
        }
        let iu = 80 + 8 * n;
        put(&mut b, iu, &impl_regid());
        put32(&mut b, iu + 32, self.files);
        put32(&mut b, iu + 36, self.dirs);
        put16(&mut b, iu + 40, self.rev.min_read());
        put16(&mut b, iu + 42, self.rev.code());
        put16(&mut b, iu + 44, self.rev.code());
        tag(&mut b, TAG_LVID, self.rev.dver(), LVIS as u32);
        let mut out = sector_of(b);
        out.extend(sector_of(td(self.rev, LVIS as u32 + 1)));
        out
    }

    /// An anchor volume descriptor pointer at `loc`.
    pub(crate) fn avdp(&self, loc: u64) -> Vec<u8> {
        let mut b = vec![0u8; 512];
        put32(&mut b, 16, (VDS_LEN * SECTOR) as u32);
        put32(&mut b, 20, MAIN_VDS as u32);
        put32(&mut b, 24, (VDS_LEN * SECTOR) as u32);
        put32(&mut b, 28, RESERVE_VDS as u32);
        tag(&mut b, TAG_AVDP, self.rev.dver(), u32_of(loc));
        sector_of(b)
    }

    /// The metadata file (`mirror` false) or its mirror's extended file entry.
    pub(crate) fn metadata_fe(&self, mirror: bool) -> Vec<u8> {
        let m = self.meta.expect("metadata partition");
        let (own, start, ftype) = if mirror {
            (m.mirror_fe, m.mirror_start, 251)
        } else {
            (m.main_fe, m.main_start, 250)
        };
        let size = m.blocks * SECTOR;
        let mut ads = Vec::new();
        let mut off = 0;
        while off < size {
            let len = AD_MAX.min(size - off);
            ads.extend_from_slice(&short_ad(len, start + (off / SECTOR) as u32));
            off += len;
        }
        let mut b = vec![0u8; 216 + ads.len()];
        put16(&mut b, 20, 4);
        put16(&mut b, 24, 1);
        b[27] = ftype;
        put16(&mut b, 34, 0);
        put32(&mut b, 36, u32::MAX);
        put32(&mut b, 40, u32::MAX);
        put16(&mut b, 48, 1);
        put64(&mut b, 56, size);
        put64(&mut b, 64, size);
        put64(&mut b, 72, m.blocks);
        let t = self.vt.udf();
        for o in [80, 92, 104, 116] {
            put(&mut b, o, &t);
        }
        put32(&mut b, 128, 1);
        put(&mut b, 168, &impl_regid());
        put32(&mut b, 212, ads.len() as u32);
        put(&mut b, 216, &ads);
        tag(&mut b, TAG_EFE, self.rev.dver(), own);
        sector_of(b)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers() {
        assert_eq!(permissions(0o755), 0b11111_00101_00101);
        assert_eq!(permissions(0o200), 0b11010 << 10);
        assert_eq!(
            path_components("/a/../."),
            vec![2, 0, 0, 0, 5, 2, 0, 0, 8, b'a', 3, 0, 0, 0, 4, 0, 0, 0]
        );
        let d = dstring("DISC", 32);
        assert_eq!(&d[..5], b"\x08DISC");
        assert_eq!(d[31], 5);
        let mut b = vec![0u8; 64];
        tag(&mut b, 2, 3, 256);
        let sum = b[..16]
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != 4)
            .fold(0u8, |a, (_, &x)| a.wrapping_add(x));
        assert_eq!(b[4], sum);
        assert_eq!(u16::from_le_bytes([b[10], b[11]]), 48);
        assert_eq!(u32::from_le_bytes([b[12], b[13], b[14], b[15]]), 256);
    }
}
