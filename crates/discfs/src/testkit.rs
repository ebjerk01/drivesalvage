// SPDX-License-Identifier: GPL-3.0-or-later
//! Builders for small synthetic disc images, used by this crate's tests and the
//! CLI's tests (the repository holds no binary image fixtures).
//!
//! Provenance: original code, written from the same public standards as the
//! readers (ECMA-119, Joliet, SUSP / RRIP, ECMA-167, OSTA UDF). The images are
//! minimal but follow the field layouts; the interoperability test checks the
//! readers against images made by genisoimage / xorriso as well.
//!
//! Layout: ISO 9660 descriptors from sector 16, then the UDF volume recognition
//! sequence; the UDF main volume descriptor sequence at 32, the reserve at 48;
//! the anchor at 256 (and in the last sector, except with a VAT); everything
//! else (file data, directories, file entries) from sector 257, which is also the
//! start of the UDF partition.

use std::collections::BTreeMap;

use crate::image::SECTOR;
use crate::udf::desc::{crc16, tag_checksum};

const S: usize = SECTOR as usize;
/// First sector of the UDF partition and of the allocation area.
pub const PARTITION_START: u64 = 257;
/// Main and reserve UDF volume descriptor sequences.
pub const VDS_MAIN: u64 = 32;
/// Reserve volume descriptor sequence.
pub const VDS_RESERVE: u64 = 48;
/// The recorded modification time of every file, as the readers report it.
pub const MTIME: &str = "2024-05-06T07:08:09+01:00";

/// How a file's data is placed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Layout {
    /// One run of sectors.
    Contiguous,
    /// Pieces of `piece` bytes (a multiple of 2048) with `gap` free sectors
    /// between them: ISO 9660 multi-extent, one UDF extent per piece.
    Split {
        /// Bytes per piece.
        piece: u64,
        /// Sectors skipped between pieces.
        gap: u64,
    },
    /// ISO 9660 interleaving: units of `unit` sectors, `gap` sectors apart.
    Interleave {
        /// File unit size in sectors.
        unit: u8,
        /// Interleave gap in sectors.
        gap: u8,
    },
}

/// A file to put on the disc.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestFile {
    /// Path, `/`-separated, without a leading `/`.
    pub path: String,
    /// Contents.
    pub data: Vec<u8>,
    /// Placement.
    pub layout: Layout,
    /// UDF: embed the data in the file entry (ISO 9660 still gets sectors).
    pub embed: bool,
}

impl TestFile {
    /// A contiguous file.
    pub fn new(path: &str, data: Vec<u8>) -> Self {
        TestFile {
            path: path.to_string(),
            data,
            layout: Layout::Contiguous,
            embed: false,
        }
    }

    /// Split into pieces of `piece` bytes, `gap` sectors apart.
    pub fn split(mut self, piece: u64, gap: u64) -> Self {
        self.layout = Layout::Split { piece, gap };
        self
    }

    /// Interleaved in units of `unit` sectors, `gap` sectors apart.
    pub fn interleave(mut self, unit: u8, gap: u8) -> Self {
        self.layout = Layout::Interleave { unit, gap };
        self
    }

    /// Data embedded in the UDF file entry.
    pub fn embedded(mut self) -> Self {
        self.embed = true;
        self
    }
}

/// UDF variant to build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Udf {
    /// UDF 1.02, one physical partition, file entries, short_ads.
    V102,
    /// UDF 2.01 with a virtual partition and a VAT in the last sector.
    V201Vat,
    /// UDF 2.50 with a metadata partition (and mirror), extended file entries.
    V250Metadata,
}

/// What to build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    /// Files.
    pub files: Vec<TestFile>,
    /// Extra (empty) directories, `/`-separated.
    pub dirs: Vec<String>,
    /// ISO 9660 primary volume descriptor and tree.
    pub iso: bool,
    /// Joliet tree (needs `iso`).
    pub joliet: bool,
    /// Rock Ridge on the primary tree (needs `iso`).
    pub rock_ridge: bool,
    /// UDF variant.
    pub udf: Option<Udf>,
    /// Volume identifier.
    pub volume_id: String,
}

impl Default for Spec {
    fn default() -> Self {
        Spec {
            files: Vec::new(),
            dirs: Vec::new(),
            iso: true,
            joliet: false,
            rock_ridge: false,
            udf: None,
            volume_id: "TESTDISC".into(),
        }
    }
}

/// The image and where things were put.
#[derive(Debug, Clone, Default)]
pub struct Built {
    /// The image.
    pub image: Vec<u8>,
    /// File path (`/a/b`) -> data pieces `(first sector, bytes)`.
    pub data: BTreeMap<String, Vec<(u64, u64)>>,
    /// Directory path (`/` for the root) -> first sector, primary ISO tree.
    pub iso_dirs: BTreeMap<String, u64>,
    /// Directory path -> first sector, Joliet tree.
    pub joliet_dirs: BTreeMap<String, u64>,
    /// File path -> disc byte position of its (first) primary directory record.
    pub iso_records: BTreeMap<String, u64>,
    /// Path -> sector of its UDF file entry (main metadata copy).
    pub udf_entries: BTreeMap<String, u64>,
    /// Directory path -> sectors of its UDF directory stream (main copy).
    pub udf_dirs: BTreeMap<String, Vec<u64>>,
    /// Metadata file content: first sector and count (main, mirror).
    pub metadata: Option<((u64, u64), (u64, u64))>,
    /// Sector of the UDF file set descriptor (main copy).
    pub fsd: Option<u64>,
    /// Sectors of Rock Ridge continuation areas.
    pub rr_continuations: Vec<u64>,
}

// ---------------------------------------------------------------- encoding

fn both16(v: u16) -> [u8; 4] {
    let (l, b) = (v.to_le_bytes(), v.to_be_bytes());
    [l[0], l[1], b[0], b[1]]
}

fn both32(v: u32) -> [u8; 8] {
    let (l, b) = (v.to_le_bytes(), v.to_be_bytes());
    [l[0], l[1], l[2], l[3], b[0], b[1], b[2], b[3]]
}

fn put(d: &mut [u8], off: usize, b: &[u8]) {
    d[off..off + b.len()].copy_from_slice(b);
}

fn ucs2(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_be_bytes).collect()
}

/// OSTA CS0 bytes with the compression ID.
fn cs0(s: &str) -> Vec<u8> {
    if s.chars().all(|c| (c as u32) < 256) {
        let mut v = vec![8u8];
        v.extend(s.chars().map(|c| c as u32 as u8));
        v
    } else {
        let mut v = vec![16u8];
        v.extend(ucs2(s));
        v
    }
}

fn dstring(s: &str, len: usize) -> Vec<u8> {
    let mut d = vec![0u8; len];
    let c = cs0(s);
    let n = c.len().min(len - 1);
    d[..n].copy_from_slice(&c[..n]);
    d[len - 1] = n as u8;
    d
}

fn regid(ident: &str, suffix: &[u8]) -> [u8; 32] {
    let mut r = [0u8; 32];
    put(&mut r, 1, &ident.as_bytes()[..ident.len().min(23)]);
    put(&mut r, 24, &suffix[..suffix.len().min(8)]);
    r
}

fn udf_time() -> [u8; 12] {
    let mut t = [0u8; 12];
    put(&mut t, 0, &(0x1000u16 | 60).to_le_bytes());
    put(&mut t, 2, &2024u16.to_le_bytes());
    put(&mut t, 4, &[5, 6, 7, 8, 9]);
    t
}

const ISO_DATE: [u8; 7] = [124, 5, 6, 7, 8, 9, 4];

/// Fill in a descriptor tag over the whole of `d`.
fn tag(d: &mut [u8], id: u16, version: u16, location: u32) {
    put(d, 0, &id.to_le_bytes());
    put(d, 2, &version.to_le_bytes());
    put(d, 6, &1u16.to_le_bytes());
    let crc = crc16(&d[16..]);
    put(d, 8, &crc.to_le_bytes());
    put(d, 10, &((d.len() - 16) as u16).to_le_bytes());
    put(d, 12, &location.to_le_bytes());
    d[4] = tag_checksum(d);
}

fn perms(mode: u32) -> u32 {
    ((mode >> 6) & 7) << 10 | ((mode >> 3) & 7) << 5 | (mode & 7)
}

/// A file entry (4/14.9) or extended file entry (4/14.17).
#[allow(clippy::too_many_arguments)]
fn file_entry(
    efe: bool,
    version: u16,
    location: u32,
    file_type: u8,
    ad_type: u8,
    info_len: u64,
    ads: &[u8],
    mode: u32,
) -> Vec<u8> {
    let base = if efe { 216 } else { 176 };
    let mut d = vec![0u8; base + ads.len()];
    put(&mut d, 20, &4u16.to_le_bytes());
    put(&mut d, 24, &1u16.to_le_bytes());
    d[27] = file_type;
    put(&mut d, 34, &u16::from(ad_type).to_le_bytes());
    put(&mut d, 36, &u32::MAX.to_le_bytes());
    put(&mut d, 40, &u32::MAX.to_le_bytes());
    put(&mut d, 44, &perms(mode).to_le_bytes());
    put(&mut d, 48, &1u16.to_le_bytes());
    put(&mut d, 56, &info_len.to_le_bytes());
    let blocks = info_len.div_ceil(SECTOR);
    if efe {
        put(&mut d, 64, &info_len.to_le_bytes());
        put(&mut d, 72, &blocks.to_le_bytes());
        for o in [80, 92, 104, 116] {
            put(&mut d, o, &udf_time());
        }
        put(&mut d, 128, &1u32.to_le_bytes());
        put(&mut d, 168, &regid("*drivesalvage test", &[]));
        put(&mut d, 212, &(ads.len() as u32).to_le_bytes());
    } else {
        put(&mut d, 64, &blocks.to_le_bytes());
        for o in [72, 84, 96] {
            put(&mut d, o, &udf_time());
        }
        put(&mut d, 108, &1u32.to_le_bytes());
        put(&mut d, 128, &regid("*drivesalvage test", &[]));
        put(&mut d, 172, &(ads.len() as u32).to_le_bytes());
    }
    put(&mut d, base, ads);
    tag(&mut d, if efe { 266 } else { 261 }, version, location);
    d
}

/// A file identifier descriptor (4/14.4).
fn fid(version: u16, location: u32, chars: u8, name: &str, icb: (u16, u32)) -> Vec<u8> {
    let n = if name.is_empty() {
        Vec::new()
    } else {
        cs0(name)
    };
    let total = (38 + n.len()).div_ceil(4) * 4;
    let mut d = vec![0u8; total];
    put(&mut d, 16, &1u16.to_le_bytes());
    d[18] = chars;
    d[19] = n.len() as u8;
    put(&mut d, 20, &(SECTOR as u32).to_le_bytes());
    put(&mut d, 24, &icb.1.to_le_bytes());
    put(&mut d, 28, &icb.0.to_le_bytes());
    put(&mut d, 38, &n);
    tag(&mut d, 257, version, location);
    d
}

fn short_ad(len: u64, lbn: u32) -> Vec<u8> {
    let mut v = (len as u32).to_le_bytes().to_vec();
    v.extend(lbn.to_le_bytes());
    v
}

fn long_ad(len: u64, lbn: u32, pref: u16) -> Vec<u8> {
    let mut v = short_ad(len, lbn);
    v.extend(pref.to_le_bytes());
    v.extend([0u8; 6]);
    v
}

/// An ISO 9660 directory record (9.1).
#[allow(clippy::too_many_arguments)]
fn record(name: &[u8], loc: u32, len: u32, flags: u8, unit: u8, gap: u8, su: &[u8]) -> Vec<u8> {
    let pad = usize::from(name.len().is_multiple_of(2));
    let total = 33 + name.len() + pad + su.len();
    let mut r = vec![0u8; total + total % 2];
    r[0] = r.len() as u8;
    put(&mut r, 2, &both32(loc));
    put(&mut r, 10, &both32(len));
    put(&mut r, 18, &ISO_DATE);
    r[25] = flags;
    r[26] = unit;
    r[27] = gap;
    put(&mut r, 28, &both16(1));
    r[32] = name.len() as u8;
    put(&mut r, 33, name);
    put(&mut r, 33 + name.len() + pad, su);
    r
}

fn su_entry(sig: &[u8; 2], data: &[u8]) -> Vec<u8> {
    let mut v = vec![sig[0], sig[1], (4 + data.len()) as u8, 1];
    v.extend_from_slice(data);
    v
}

// ---------------------------------------------------------------- tree

#[derive(Debug, Clone)]
struct Node {
    name: String,
    path: String,
    children: Vec<usize>,
    file: Option<usize>,
    parent: usize,
}

fn tree(spec: &Spec) -> Vec<Node> {
    let mut nodes = vec![Node {
        name: String::new(),
        path: "/".into(),
        children: Vec::new(),
        file: None,
        parent: 0,
    }];
    let add = |nodes: &mut Vec<Node>, comps: &[&str], file: Option<usize>| {
        let mut cur = 0;
        for (i, c) in comps.iter().enumerate() {
            let last = i + 1 == comps.len();
            let found = nodes[cur]
                .children
                .iter()
                .copied()
                .find(|&k| nodes[k].name == *c && nodes[k].file.is_none());
            cur = match found {
                Some(k) if !(last && file.is_some()) => k,
                _ => {
                    let path = if cur == 0 {
                        format!("/{c}")
                    } else {
                        format!("{}/{c}", nodes[cur].path)
                    };
                    nodes.push(Node {
                        name: c.to_string(),
                        path,
                        children: Vec::new(),
                        file: if last { file } else { None },
                        parent: cur,
                    });
                    let k = nodes.len() - 1;
                    nodes[cur].children.push(k);
                    k
                }
            };
        }
    };
    for d in &spec.dirs {
        let c: Vec<&str> = d.split('/').filter(|s| !s.is_empty()).collect();
        add(&mut nodes, &c, None);
    }
    for (i, f) in spec.files.iter().enumerate() {
        let c: Vec<&str> = f.path.split('/').filter(|s| !s.is_empty()).collect();
        add(&mut nodes, &c, Some(i));
    }
    for i in 0..nodes.len() {
        let mut ch = nodes[i].children.clone();
        ch.sort_by(|&a, &b| nodes[a].name.cmp(&nodes[b].name));
        nodes[i].children = ch;
    }
    nodes
}

/// Depth-first order of the directories (root first).
fn dirs_dfs(nodes: &[Node]) -> Vec<usize> {
    let mut out = Vec::new();
    let mut st = vec![0usize];
    while let Some(n) = st.pop() {
        out.push(n);
        for &c in nodes[n].children.iter().rev() {
            if nodes[c].file.is_none() {
                st.push(c);
            }
        }
    }
    out
}

// ---------------------------------------------------------------- builder

struct B<'a> {
    spec: &'a Spec,
    nodes: Vec<Node>,
    img: Vec<u8>,
    next: u64,
    built: Built,
    /// File index -> pieces.
    pieces: Vec<Vec<(u64, u64)>>,
    // UDF state.
    meta: Vec<u8>,
    meta_next: u32,
    vat: Vec<u32>,
    fsd_lbn: u32,
    /// Physical block of the metadata file entry (the mirror's follows).
    meta_fe: u32,
}

impl B<'_> {
    fn put(&mut self, pos: u64, b: &[u8]) {
        let end = pos as usize + b.len();
        if self.img.len() < end {
            self.img.resize(end, 0);
        }
        self.img[pos as usize..end].copy_from_slice(b);
    }

    fn alloc(&mut self, n: u64) -> u64 {
        let s = self.next;
        self.next += n;
        s
    }

    fn place_data(&mut self) {
        for f in &self.spec.files {
            let len = f.data.len() as u64;
            let mut pieces = Vec::new();
            match f.layout {
                Layout::Contiguous => {
                    if len > 0 {
                        pieces.push((self.alloc(len.div_ceil(SECTOR)), len));
                    }
                }
                Layout::Split { piece, gap } => {
                    let mut done = 0;
                    while done < len {
                        let n = piece.min(len - done);
                        pieces.push((self.alloc(n.div_ceil(SECTOR)), n));
                        self.alloc(gap);
                        done += n;
                    }
                }
                Layout::Interleave { unit, gap } => {
                    let u = u64::from(unit) * SECTOR;
                    let mut done = 0;
                    while done < len {
                        let n = u.min(len - done);
                        pieces.push((self.alloc(u64::from(unit)), n));
                        self.alloc(u64::from(gap));
                        done += n;
                    }
                }
            }
            let mut off = 0usize;
            for &(s, n) in &pieces {
                let chunk = f.data[off..off + n as usize].to_vec();
                self.put(s * SECTOR, &chunk);
                off += n as usize;
            }
            self.built
                .data
                .insert(format!("/{}", f.path.trim_matches('/')), pieces.clone());
            self.pieces.push(pieces);
        }
    }

    // ------------------------------------------------------------ UDF

    fn udf_alloc(&mut self, v: Udf, n: u32) -> u32 {
        match v {
            Udf::V102 => (self.alloc(u64::from(n)) - PARTITION_START) as u32,
            Udf::V250Metadata => {
                let l = self.meta_next;
                self.meta_next += n;
                l
            }
            Udf::V201Vat => {
                let first = self.vat.len() as u32;
                for _ in 0..n {
                    let s = self.alloc(1);
                    self.vat.push((s - PARTITION_START) as u32);
                }
                first
            }
        }
    }

    fn udf_write(&mut self, v: Udf, lbn: u32, b: &[u8]) {
        match v {
            Udf::V102 => self.put((PARTITION_START + u64::from(lbn)) * SECTOR, b),
            Udf::V250Metadata => {
                let end = lbn as usize * S + b.len();
                if self.meta.len() < end {
                    self.meta.resize(end, 0);
                }
                self.meta[lbn as usize * S..end].copy_from_slice(b);
            }
            Udf::V201Vat => {
                // Consecutive virtual blocks were allocated consecutively.
                let p = self.vat[lbn as usize];
                self.put((PARTITION_START + u64::from(p)) * SECTOR, b);
            }
        }
    }

    fn udf(&mut self, v: Udf) {
        let ver: u16 = if v == Udf::V102 { 2 } else { 3 };
        let efe = v == Udf::V250Metadata;
        let pref: u16 = if v == Udf::V102 { 0 } else { 1 };
        let fsd = self.udf_alloc(v, 1);
        let n = self.nodes.len();
        self.fsd_lbn = fsd;
        let fe: Vec<u32> = (0..n).map(|_| self.udf_alloc(v, 1)).collect();
        // Directory streams.
        let dirs = dirs_dfs(&self.nodes);
        let mut streams: BTreeMap<usize, (u32, Vec<u8>)> = BTreeMap::new();
        for &d in &dirs {
            let mut size = (38usize).div_ceil(4) * 4;
            for &c in &self.nodes[d].children {
                size += (38 + cs0(&self.nodes[c].name).len()).div_ceil(4) * 4;
            }
            let blocks = (size as u64).div_ceil(SECTOR) as u32;
            let lbn = self.udf_alloc(v, blocks);
            let mut s = Vec::with_capacity(size);
            let at = |s: &[u8]| lbn + (s.len() / S) as u32;
            let parent = self.nodes[d].parent;
            let f = fid(ver, at(&s), 0x0A, "", (pref, fe[parent]));
            s.extend(f);
            for &c in &self.nodes[d].children {
                let is_dir = self.nodes[c].file.is_none();
                let f = fid(
                    ver,
                    at(&s),
                    if is_dir { 0x02 } else { 0 },
                    &self.nodes[c].name,
                    (pref, fe[c]),
                );
                s.extend(f);
            }
            streams.insert(d, (lbn, s));
        }
        // File entries.
        for i in 0..n {
            let node = self.nodes[i].clone();
            let e = match node.file {
                None => {
                    let (lbn, s) = streams[&i].clone();
                    for (k, chunk) in s.chunks(S).enumerate() {
                        self.udf_write(v, lbn + k as u32, chunk);
                    }
                    file_entry(
                        efe,
                        ver,
                        fe[i],
                        4,
                        0,
                        s.len() as u64,
                        &short_ad(s.len() as u64, lbn),
                        0o755,
                    )
                }
                Some(fi) => {
                    let f = &self.spec.files[fi];
                    let len = f.data.len() as u64;
                    if f.embed {
                        file_entry(efe, ver, fe[i], 5, 3, len, &f.data, 0o644)
                    } else {
                        let mut ads = Vec::new();
                        for &(s, n) in &self.pieces[fi] {
                            let lbn = (s - PARTITION_START) as u32;
                            if v == Udf::V102 {
                                ads.extend(short_ad(n, lbn));
                            } else {
                                ads.extend(long_ad(n, lbn, 0));
                            }
                        }
                        let t = if v == Udf::V102 { 0 } else { 1 };
                        file_entry(efe, ver, fe[i], 5, t, len, &ads, 0o644)
                    }
                }
            };
            self.udf_write(v, fe[i], &e);
        }
        // File set descriptor (4/14.1).
        let mut d = vec![0u8; 512];
        put(&mut d, 16, &udf_time());
        put(&mut d, 28, &3u16.to_le_bytes());
        put(&mut d, 30, &3u16.to_le_bytes());
        put(&mut d, 32, &1u32.to_le_bytes());
        put(&mut d, 36, &1u32.to_le_bytes());
        put(&mut d, 112, &dstring(&self.spec.volume_id, 128));
        put(&mut d, 304, &dstring("FILESET", 32));
        put(&mut d, 400, &long_ad(SECTOR, fe[0], pref));
        put(&mut d, 416, &regid("*OSTA UDF Compliant", &[]));
        tag(&mut d, 256, ver, fsd);
        self.udf_write(v, fsd, &d);

        // Where everything ended up.
        let sector_of = |b: &B, lbn: u32| -> u64 {
            match v {
                Udf::V102 => PARTITION_START + u64::from(lbn),
                Udf::V201Vat => PARTITION_START + u64::from(b.vat[lbn as usize]),
                Udf::V250Metadata => u64::from(lbn), // fixed up below
            }
        };
        let mut meta_base = 0;
        if v == Udf::V250Metadata {
            let k = u64::from(self.meta_next.max(1));
            self.meta.resize(k as usize * S, 0);
            let main = self.alloc(k);
            let mirror = self.alloc(k);
            let meta = self.meta.clone();
            self.put(main * SECTOR, &meta);
            self.put(mirror * SECTOR, &meta);
            for (ty, at) in [(250u8, main), (251u8, mirror)] {
                let s = self.alloc(1);
                if ty == 250 {
                    self.meta_fe = (s - PARTITION_START) as u32;
                }
                let e = file_entry(
                    true,
                    ver,
                    (s - PARTITION_START) as u32,
                    ty,
                    0,
                    k * SECTOR,
                    &short_ad(k * SECTOR, (at - PARTITION_START) as u32),
                    0o600,
                );
                self.put(s * SECTOR, &e);
            }
            self.built.metadata = Some(((main, k), (mirror, k)));
            meta_base = main;
        }
        let fix = |s: u64| {
            if v == Udf::V250Metadata {
                meta_base + s
            } else {
                s
            }
        };
        self.built.fsd = Some(fix(sector_of(self, fsd)));
        for i in 0..n {
            let p = self.nodes[i].path.clone();
            if i != 0 {
                let s = fix(sector_of(self, fe[i]));
                self.built.udf_entries.insert(p.clone(), s);
            }
            if let Some((lbn, s)) = streams.get(&i) {
                let k = (s.len() as u64).div_ceil(SECTOR) as u32;
                let secs: Vec<u64> = (0..k).map(|j| fix(sector_of(self, lbn + j))).collect();
                self.built.udf_dirs.insert(p, secs);
            }
        }
    }

    // ------------------------------------------------------------ ISO 9660

    fn iso_name(&self, i: usize, joliet: bool) -> Vec<u8> {
        let n = &self.nodes[i];
        // Joliet allows 64 characters; keep plain names short (level 2: 31).
        let mut s: String = if joliet {
            n.name.chars().take(60).collect()
        } else {
            n.name.to_uppercase().chars().take(28).collect()
        };
        if n.file.is_some() {
            s.push_str(";1");
        }
        if joliet {
            ucs2(&s)
        } else {
            s.into_bytes()
        }
    }

    fn rr_su(&mut self, i: usize, alloc_ce: bool) -> Vec<u8> {
        let n = self.nodes[i].clone();
        let mode: u32 = if n.file.is_some() { 0o100644 } else { 0o040755 };
        let mut su = Vec::new();
        if n.name.len() > 100 {
            // Put the name in a continuation area (SUSP 5.1).
            let ce = if alloc_ce { self.alloc(1) } else { 0 };
            let nm = su_entry(b"NM", &[&[0u8][..], n.name.as_bytes()].concat());
            if alloc_ce {
                self.put(ce * SECTOR, &nm);
                self.built.rr_continuations.push(ce);
            }
            let mut d = Vec::new();
            d.extend(both32(ce as u32));
            d.extend(both32(0));
            d.extend(both32(nm.len() as u32));
            su.extend(su_entry(b"CE", &d));
        } else {
            su.extend(su_entry(b"NM", &[&[0u8][..], n.name.as_bytes()].concat()));
        }
        let mut px = Vec::new();
        for v in [mode, 1, 0, 0] {
            px.extend(both32(v));
        }
        su.extend(su_entry(b"PX", &px));
        su.extend(su_entry(b"TF", &[&[0x02u8][..], &ISO_DATE].concat()));
        su
    }

    /// Records of directory `d`, given child locations.
    fn dir_records(
        &mut self,
        d: usize,
        joliet: bool,
        loc: &BTreeMap<usize, (u32, u32)>,
        alloc_ce: bool,
    ) -> Vec<(Option<usize>, Vec<u8>)> {
        let rr = self.spec.rock_ridge && !joliet;
        let (dl, ds) = loc.get(&d).copied().unwrap_or((0, 0));
        let parent = self.nodes[d].parent;
        let (pl, ps) = loc.get(&parent).copied().unwrap_or((0, 0));
        let mut dot_su = Vec::new();
        if rr && d == 0 {
            dot_su.extend(su_entry(b"SP", &[0xBE, 0xEF, 0]));
            let id = b"RRIP_1991A";
            let mut er = vec![id.len() as u8, 0, 0, 1];
            er.extend_from_slice(id);
            dot_su.extend(su_entry(b"ER", &er));
        }
        let mut out = vec![
            (None, record(&[0], dl, ds, 2, 0, 0, &dot_su)),
            (None, record(&[1], pl, ps, 2, 0, 0, &[])),
        ];
        for c in self.nodes[d].children.clone() {
            let name = self.iso_name(c, joliet);
            let su = if rr {
                self.rr_su(c, alloc_ce)
            } else {
                Vec::new()
            };
            match self.nodes[c].file {
                None => {
                    let (l, s) = loc.get(&c).copied().unwrap_or((0, 0));
                    out.push((Some(c), record(&name, l, s, 2, 0, 0, &su)));
                }
                Some(fi) => {
                    let pieces = self.pieces[fi].clone();
                    let layout = self.spec.files[fi].layout.clone();
                    let len = self.spec.files[fi].data.len() as u32;
                    match layout {
                        Layout::Interleave { unit, gap } => {
                            let l = pieces.first().map_or(0, |p| p.0 as u32);
                            out.push((Some(c), record(&name, l, len, 0, unit, gap, &su)));
                        }
                        _ if pieces.len() <= 1 => {
                            let l = pieces.first().map_or(0, |p| p.0 as u32);
                            out.push((Some(c), record(&name, l, len, 0, 0, 0, &su)));
                        }
                        _ => {
                            for (k, &(s, n)) in pieces.iter().enumerate() {
                                let flags = if k + 1 < pieces.len() { 0x80 } else { 0 };
                                out.push((
                                    Some(c),
                                    record(&name, s as u32, n as u32, flags, 0, 0, &su),
                                ));
                            }
                        }
                    }
                }
            }
        }
        out
    }

    /// Pack records into sectors (9.1: a record does not cross a sector).
    fn pack(recs: &[(Option<usize>, Vec<u8>)]) -> (Vec<u8>, Vec<(Option<usize>, usize)>) {
        let mut d = Vec::new();
        let mut at = Vec::new();
        for (who, r) in recs {
            if d.len() % S + r.len() > S {
                d.resize(d.len().div_ceil(S) * S, 0);
            }
            at.push((*who, d.len()));
            d.extend_from_slice(r);
        }
        (d, at)
    }

    fn iso_tree(&mut self, joliet: bool) -> (u32, u32) {
        let dirs = dirs_dfs(&self.nodes);
        // Sizes first (they do not depend on locations), then locations.
        let mut loc: BTreeMap<usize, (u32, u32)> = BTreeMap::new();
        for &d in &dirs {
            let recs = self.dir_records(d, joliet, &loc, false);
            let (data, _) = Self::pack(&recs);
            let size = data.len().div_ceil(S) * S;
            let at = self.alloc(size as u64 / SECTOR);
            loc.insert(d, (at as u32, size as u32));
        }
        for &d in &dirs {
            let recs = self.dir_records(d, joliet, &loc, true);
            let (data, at) = Self::pack(&recs);
            let base = u64::from(loc[&d].0) * SECTOR;
            self.put(base, &data);
            let path = self.nodes[d].path.clone();
            if joliet {
                self.built.joliet_dirs.insert(path, base / SECTOR);
            } else {
                self.built.iso_dirs.insert(path, base / SECTOR);
                for (who, off) in at {
                    if let Some(c) = who {
                        let p = self.nodes[c].path.clone();
                        self.built.iso_records.entry(p).or_insert(base + off as u64);
                    }
                }
            }
        }
        loc[&0]
    }

    fn volume_descriptor(&mut self, sector: u64, joliet: bool, root: (u32, u32), total: u32) {
        let mut d = vec![0u8; S];
        d[0] = if joliet { 2 } else { 1 };
        put(&mut d, 1, b"CD001");
        d[6] = 1;
        if joliet {
            let mut sys = ucs2(&" ".repeat(16));
            sys.truncate(32);
            put(&mut d, 8, &sys);
            let mut v = ucs2(&format!("{:<16}", self.spec.volume_id));
            v.truncate(32);
            put(&mut d, 40, &v);
            put(&mut d, 88, &[0x25, 0x2F, 0x45]);
        } else {
            put(&mut d, 8, &[b' '; 32]);
            let v = format!("{:<32}", self.spec.volume_id.to_uppercase());
            put(&mut d, 40, &v.as_bytes()[..32]);
        }
        put(&mut d, 80, &both32(total));
        put(&mut d, 120, &both16(1));
        put(&mut d, 124, &both16(1));
        put(&mut d, 128, &both16(SECTOR as u16));
        put(&mut d, 156, &record(&[0], root.0, root.1, 2, 0, 0, &[]));
        for o in [190usize, 318, 446, 574] {
            put(&mut d, o, &[b' '; 128]);
        }
        put(&mut d, 813, b"2024050607080900");
        d[829] = 4;
        d[881] = 1;
        self.put(sector * SECTOR, &d);
    }

    fn udf_descriptors(&mut self, v: Udf, total: u64, part_len: u64) {
        let ver: u16 = if v == Udf::V102 { 2 } else { 3 };
        let rev: u16 = match v {
            Udf::V102 => 0x0102,
            Udf::V201Vat => 0x0201,
            Udf::V250Metadata => 0x0250,
        };
        for base in [VDS_MAIN, VDS_RESERVE] {
            // PVD (3/10.1).
            let mut p = vec![0u8; 512];
            put(&mut p, 24, &dstring(&self.spec.volume_id, 32));
            put(&mut p, 56, &1u16.to_le_bytes());
            put(&mut p, 58, &1u16.to_le_bytes());
            put(&mut p, 60, &2u16.to_le_bytes());
            put(&mut p, 62, &2u16.to_le_bytes());
            put(&mut p, 72, &dstring("SET", 128));
            tag(&mut p, 1, ver, base as u32);
            self.put(base * SECTOR, &p);
            // PD (3/10.5).
            let mut p = vec![0u8; 512];
            put(&mut p, 16, &1u32.to_le_bytes());
            put(&mut p, 20, &1u16.to_le_bytes());
            put(&mut p, 22, &0u16.to_le_bytes());
            put(
                &mut p,
                24,
                &regid(if v == Udf::V102 { "+NSR02" } else { "+NSR03" }, &[]),
            );
            put(&mut p, 184, &1u32.to_le_bytes());
            put(&mut p, 188, &(PARTITION_START as u32).to_le_bytes());
            put(&mut p, 192, &(part_len as u32).to_le_bytes());
            tag(&mut p, 5, ver, base as u32 + 1);
            self.put((base + 1) * SECTOR, &p);
            // LVD (3/10.6) with its partition maps.
            let mut maps = vec![1u8, 6, 1, 0, 0, 0];
            let mut suffix = rev.to_le_bytes().to_vec();
            suffix.push(0);
            match v {
                Udf::V102 => {}
                Udf::V201Vat => {
                    let mut m = vec![0u8; 64];
                    m[0] = 2;
                    m[1] = 64;
                    put(&mut m, 4, &regid("*UDF Virtual Partition", &suffix));
                    put(&mut m, 36, &1u16.to_le_bytes());
                    maps.extend(m);
                }
                Udf::V250Metadata => {
                    let fe_main = self.meta_fe;
                    let mut m = vec![0u8; 64];
                    m[0] = 2;
                    m[1] = 64;
                    put(&mut m, 4, &regid("*UDF Metadata Partition", &suffix));
                    put(&mut m, 36, &1u16.to_le_bytes());
                    put(&mut m, 40, &fe_main.to_le_bytes());
                    put(&mut m, 44, &(fe_main + 1).to_le_bytes());
                    put(&mut m, 48, &u32::MAX.to_le_bytes());
                    put(&mut m, 52, &32u32.to_le_bytes());
                    put(&mut m, 56, &1u16.to_le_bytes());
                    m[58] = 1;
                    maps.extend(m);
                }
            }
            let nmaps: u32 = if v == Udf::V102 { 1 } else { 2 };
            let mut l = vec![0u8; 440 + maps.len()];
            put(&mut l, 16, &2u32.to_le_bytes());
            put(&mut l, 21, b"OSTA Compressed Unicode");
            put(&mut l, 84, &dstring(&self.spec.volume_id, 128));
            put(&mut l, 212, &(SECTOR as u32).to_le_bytes());
            put(&mut l, 216, &regid("*OSTA UDF Compliant", &suffix));
            let fsd_pref: u16 = if v == Udf::V102 { 0 } else { 1 };
            put(&mut l, 248, &long_ad(SECTOR, self.fsd_lbn, fsd_pref)[..16]);
            put(&mut l, 264, &(maps.len() as u32).to_le_bytes());
            put(&mut l, 268, &nmaps.to_le_bytes());
            put(&mut l, 440, &maps);
            tag(&mut l, 6, ver, base as u32 + 2);
            self.put((base + 2) * SECTOR, &l);
            // TD (3/10.9).
            let mut t = vec![0u8; 512];
            tag(&mut t, 8, ver, base as u32 + 3);
            self.put((base + 3) * SECTOR, &t);
        }
        let mut anchors = vec![256u64];
        if v != Udf::V201Vat {
            anchors.push(total - 1);
        }
        for at in anchors {
            let mut a = vec![0u8; 512];
            put(&mut a, 16, &((16 * SECTOR) as u32).to_le_bytes());
            put(&mut a, 20, &(VDS_MAIN as u32).to_le_bytes());
            put(&mut a, 24, &((16 * SECTOR) as u32).to_le_bytes());
            put(&mut a, 28, &(VDS_RESERVE as u32).to_le_bytes());
            tag(&mut a, 2, ver, at as u32);
            self.put(at * SECTOR, &a);
        }
    }
}

/// Build an image.
pub fn build(spec: &Spec) -> Built {
    let mut b = B {
        spec,
        nodes: tree(spec),
        img: Vec::new(),
        next: PARTITION_START,
        built: Built::default(),
        pieces: Vec::new(),
        meta: Vec::new(),
        meta_next: 0,
        vat: Vec::new(),
        fsd_lbn: 0,
        meta_fe: 0,
    };
    b.place_data();
    if let Some(v) = spec.udf {
        b.udf(v);
    }
    let mut roots = (None, None);
    if spec.iso {
        roots.0 = Some(b.iso_tree(false));
        if spec.joliet {
            roots.1 = Some(b.iso_tree(true));
        }
    }
    if spec.udf == Some(Udf::V201Vat) {
        // The VAT (UDF 2.2.11, 2.00 form) in the last sector, embedded.
        let s = b.alloc(1);
        let mut vat = vec![0u8; 152];
        put(&mut vat, 0, &152u16.to_le_bytes());
        put(&mut vat, 4, &dstring(&spec.volume_id, 128));
        put(&mut vat, 132, &u32::MAX.to_le_bytes());
        for e in b.vat.clone() {
            vat.extend(e.to_le_bytes());
        }
        let e = file_entry(
            false,
            3,
            (s - PARTITION_START) as u32,
            248,
            3,
            vat.len() as u64,
            &vat,
            0o600,
        );
        b.put(s * SECTOR, &e);
    }
    let anchor_at_end = matches!(spec.udf, Some(Udf::V102 | Udf::V250Metadata));
    let total = b.next + u64::from(anchor_at_end);
    // Volume descriptors from sector 16.
    let mut s = 16;
    if spec.iso {
        if let Some(r) = roots.0 {
            b.volume_descriptor(s, false, r, total as u32);
            s += 1;
        }
        if let Some(r) = roots.1 {
            b.volume_descriptor(s, true, r, total as u32);
            s += 1;
        }
        let mut t = vec![0u8; S];
        t[0] = 255;
        put(&mut t, 1, b"CD001");
        t[6] = 1;
        b.put(s * SECTOR, &t);
        s += 1;
    }
    if let Some(v) = spec.udf {
        let nsr: &[u8; 5] = if v == Udf::V102 { b"NSR02" } else { b"NSR03" };
        for id in [b"BEA01", nsr, b"TEA01"] {
            let mut d = vec![0u8; S];
            put(&mut d, 1, id);
            d[6] = 1;
            b.put(s * SECTOR, &d);
            s += 1;
        }
        let part_len = total - PARTITION_START - u64::from(anchor_at_end);
        b.udf_descriptors(v, total, part_len);
    }
    b.img.resize(total as usize * S, 0);
    b.built.image = b.img;
    b.built
}

/// Deterministic pseudo-random bytes (xorshift), for file contents and fuzzing.
pub fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}
