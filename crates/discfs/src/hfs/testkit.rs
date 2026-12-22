// SPDX-License-Identifier: GPL-3.0-or-later
//! Builders for small synthetic HFS and HFS+ volumes, used by the tests (the
//! repository holds no binary images).
//!
//! Provenance: original code, written from the same public documents as the
//! reader: Apple TN1150 "HFS Plus Volume Format", Inside Macintosh: Files
//! chapter 2 (HFS master directory block, B*-trees, catalog and extents
//! records) and Inside Macintosh: Devices chapter 3 (Apple partition map). No
//! implementation source code was read. The interoperability tests check the
//! reader against volumes made by hfsutils, hfsprogs and xorriso as well.
//!
//! Layout of an HFS+ volume: boot blocks and the volume header in the first
//! 1536 bytes, then the allocation bitmap, the file data (a fragmented file's
//! pieces separated by one free block), the extents overflow file, the catalog
//! file, and the alternate volume header 1024 bytes before the end. An HFS
//! volume is the same with the master directory block at 1024, the bitmap at
//! 1536 and allocation block 0 at 2048 (`drAlBlSt` 4). Every catalog node is
//! recorded in [`HfsBuilt`] so tests can damage exactly the node they mean.
//!
//! Names in [`HfsSpec`] paths are as macOS shows them: a `:` in a component is
//! stored as `/` in the catalog (the reader turns it back into `:`).

use std::collections::{BTreeMap, BTreeSet};

use super::macroman;
use crate::image::SECTOR;
use crate::testkit as isokit;

/// The recorded modification time of everything, in Mac epoch seconds
/// (2024-05-06T07:08:09).
pub const MTIME_SECS: u32 = 3_797_824_089;
/// [`MTIME_SECS`] as the reader reports it for HFS+ (UTC).
pub const MTIME_PLUS: &str = "2024-05-06T07:08:09Z";
/// [`MTIME_SECS`] as the reader reports it for HFS (local time, no zone).
pub const MTIME_HFS: &str = "2024-05-06T07:08:09";
/// Name of the HFS+ folder holding hard-linked files.
pub const PRIVATE_FILES: &str = "\0\0\0\0HFS+ Private Data";

/// A file to put on the volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HfsFile {
    /// Path, `/`-separated, without a leading `/`.
    pub path: String,
    /// Data fork.
    pub data: Vec<u8>,
    /// Resource fork.
    pub rsrc: Vec<u8>,
    /// Pieces the data fork is split into (one free block between pieces).
    pub pieces: u32,
    /// Finder type.
    pub ftype: [u8; 4],
    /// Finder creator.
    pub creator: [u8; 4],
}

impl HfsFile {
    /// A contiguous file without resource fork.
    pub fn new(path: &str, data: Vec<u8>) -> Self {
        HfsFile {
            path: path.into(),
            data,
            rsrc: Vec::new(),
            pieces: 1,
            ftype: [0; 4],
            creator: [0; 4],
        }
    }

    /// With a resource fork.
    pub fn rsrc(mut self, r: Vec<u8>) -> Self {
        self.rsrc = r;
        self
    }

    /// Data fork split into `pieces` extents.
    pub fn fragmented(mut self, pieces: u32) -> Self {
        self.pieces = pieces.max(1);
        self
    }

    /// Finder type and creator.
    pub fn typed(mut self, t: &[u8; 4], c: &[u8; 4]) -> Self {
        self.ftype = *t;
        self.creator = *c;
        self
    }
}

/// What holds the volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    /// The image is the volume.
    Bare,
    /// An Apple partition map with map blocks of `unit` bytes (512 or 2048).
    Apm {
        /// Map block size.
        unit: u64,
    },
    /// An ISO 9660 volume (from [`crate::testkit`]) with the same files, an
    /// Apple partition map in its system area and the HFS volume after it.
    Hybrid,
    /// HFS+ only: embedded in an HFS wrapper volume.
    Wrapper,
}

/// What to build.
#[derive(Debug, Clone)]
pub struct HfsSpec {
    /// HFS+ (else HFS).
    pub plus: bool,
    /// HFSX (case-sensitive HFS+).
    pub hfsx: bool,
    /// Files.
    pub files: Vec<HfsFile>,
    /// Extra (possibly empty) directories.
    pub dirs: Vec<String>,
    /// HFS+ symlinks: `(path, target)`.
    pub symlinks: Vec<(String, String)>,
    /// HFS+ hard links: paths that share one data fork.
    pub hard_links: Vec<(Vec<String>, Vec<u8>)>,
    /// Allocation block size.
    pub block_size: u32,
    /// Catalog and extents B-tree node size (HFS: always 512).
    pub node_size: u32,
    /// Volume name.
    pub volume_name: String,
    /// Container.
    pub container: Container,
    /// HFS+: mark journaled and add the journal files.
    pub journaled: bool,
}

impl HfsSpec {
    /// An HFS+ volume with 2048-byte blocks and 4096-byte nodes.
    pub fn plus(files: Vec<HfsFile>) -> Self {
        HfsSpec {
            plus: true,
            hfsx: false,
            files,
            dirs: Vec::new(),
            symlinks: Vec::new(),
            hard_links: Vec::new(),
            block_size: 2048,
            node_size: 4096,
            volume_name: "Test Volume".into(),
            container: Container::Bare,
            journaled: false,
        }
    }

    /// An HFS volume with 2048-byte allocation blocks.
    pub fn hfs(files: Vec<HfsFile>) -> Self {
        HfsSpec {
            plus: false,
            node_size: 512,
            ..Self::plus(files)
        }
    }
}

/// The image and where things were put. Disc positions are bytes.
#[derive(Debug, Clone, Default)]
pub struct HfsBuilt {
    /// The image.
    pub image: Vec<u8>,
    /// Partition start (0 for a bare volume).
    pub partition_offset: u64,
    /// Start of the volume read (the embedded one for a wrapper).
    pub volume_offset: u64,
    /// Bytes of that volume.
    pub volume_len: u64,
    /// Primary volume header / MDB.
    pub primary_header: u64,
    /// Alternate volume header / MDB.
    pub alternate_header: u64,
    /// File path (`/a/b`) -> data fork pieces `(disc offset, bytes)`.
    pub data: BTreeMap<String, Vec<(u64, u64)>>,
    /// File path -> resource fork pieces.
    pub rsrc: BTreeMap<String, Vec<(u64, u64)>>,
    /// Path -> CNID (`/` is 2).
    pub cnids: BTreeMap<String, u32>,
    /// Catalog node number -> `(disc offset, bytes)`.
    pub catalog_nodes: Vec<(u64, u64)>,
    /// Catalog leaf node numbers, in key order.
    pub catalog_leaves: Vec<u32>,
    /// Catalog index node numbers.
    pub catalog_index: Vec<u32>,
    /// Path -> catalog node holding its file or folder record.
    pub record_node: BTreeMap<String, u32>,
    /// Path -> catalog node holding its thread record.
    pub thread_node: BTreeMap<String, u32>,
    /// Extents overflow node number -> `(disc offset, bytes)`.
    pub extents_nodes: Vec<(u64, u64)>,
}

impl HfsBuilt {
    /// Sectors `(first, count)` covering catalog node `n`.
    pub fn catalog_sectors(&self, n: u32) -> (u64, u64) {
        let (d, l) = self.catalog_nodes[n as usize];
        (d / SECTOR, (d + l).div_ceil(SECTOR) - d / SECTOR)
    }
}

// ---------------------------------------------------------------- helpers

fn put(d: &mut Vec<u8>, off: usize, b: &[u8]) {
    if d.len() < off + b.len() {
        d.resize(off + b.len(), 0);
    }
    d[off..off + b.len()].copy_from_slice(b);
}

fn put16(d: &mut Vec<u8>, off: usize, v: u16) {
    put(d, off, &v.to_be_bytes());
}

fn put32(d: &mut Vec<u8>, off: usize, v: u32) {
    put(d, off, &v.to_be_bytes());
}

fn put64(d: &mut Vec<u8>, off: usize, v: u64) {
    put(d, off, &v.to_be_bytes());
}

/// The on-disc form of a displayed name: `:` -> `/`.
fn disk_name(s: &str) -> String {
    s.replace(':', "/")
}

fn utf16(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

/// A B-tree node.
fn node(ns: usize, kind: i8, height: u8, flink: u32, blink: u32, recs: &[Vec<u8>]) -> Vec<u8> {
    let mut n = vec![0u8; ns];
    put32(&mut n, 0, flink);
    put32(&mut n, 4, blink);
    n[8] = kind as u8;
    n[9] = height;
    put16(&mut n, 10, recs.len() as u16);
    let mut off = 14usize;
    for (i, r) in recs.iter().enumerate() {
        put16(&mut n, ns - 2 - 2 * i, off as u16);
        put(&mut n, off, r);
        off += r.len();
    }
    put16(&mut n, ns - 2 - 2 * recs.len(), off as u16);
    assert!(off + 2 * (recs.len() + 1) <= ns, "node overflow");
    n
}

struct Tree {
    nodes: Vec<Vec<u8>>,
    /// Leaf node of each input record.
    leaf_of: Vec<u32>,
    leaves: Vec<u32>,
    index: Vec<u32>,
}

struct TreeParams {
    ns: usize,
    max_key: u16,
    attributes: u32,
    compare: u8,
    /// Index key from a leaf record's key.
    index_key: fn(&[u8]) -> Vec<u8>,
}

/// A B-tree of `recs` (`(key, data)`, sorted), header node first.
fn btree(recs: &[(Vec<u8>, Vec<u8>)], p: &TreeParams) -> Tree {
    let ns = p.ns;
    let fits = |sizes: &[usize], add: usize| {
        14 + sizes.iter().sum::<usize>() + add + 2 * (sizes.len() + 2) <= ns
    };
    // Leaves.
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut sizes: Vec<usize> = Vec::new();
    let leaf_rec = |i: usize| -> Vec<u8> {
        let (k, d) = &recs[i];
        let mut r = k.clone();
        if r.len() % 2 == 1 {
            r.push(0);
        }
        r.extend_from_slice(d);
        r
    };
    for i in 0..recs.len() {
        let l = leaf_rec(i).len();
        if groups.is_empty() || !fits(&sizes, l) {
            groups.push(Vec::new());
            sizes.clear();
        }
        groups.last_mut().unwrap().push(i);
        sizes.push(l);
    }
    let mut t = Tree {
        nodes: vec![Vec::new()],
        leaf_of: vec![0; recs.len()],
        leaves: Vec::new(),
        index: Vec::new(),
    };
    let first = 1u32;
    let nl = groups.len() as u32;
    // Level entries: (node number, first key).
    let mut level: Vec<(u32, Vec<u8>)> = Vec::new();
    for (g, idx) in groups.iter().enumerate() {
        let n = first + g as u32;
        let flink = if g + 1 < groups.len() { n + 1 } else { 0 };
        let blink = if g > 0 { n - 1 } else { 0 };
        let rs: Vec<Vec<u8>> = idx.iter().map(|&i| leaf_rec(i)).collect();
        for &i in idx {
            t.leaf_of[i] = n;
        }
        t.nodes.push(node(ns, -1, 1, flink, blink, &rs));
        t.leaves.push(n);
        level.push((n, recs[idx[0]].0.clone()));
    }
    let mut height = 1u8;
    while level.len() > 1 {
        height += 1;
        let mut groups: Vec<Vec<(u32, Vec<u8>)>> = Vec::new();
        let mut sizes: Vec<usize> = Vec::new();
        for (n, k) in level {
            let mut r = (p.index_key)(&k);
            if r.len() % 2 == 1 {
                r.push(0);
            }
            let l = r.len() + 4;
            if groups.is_empty() || !fits(&sizes, l) {
                groups.push(Vec::new());
                sizes.clear();
            }
            groups.last_mut().unwrap().push((n, k));
            sizes.push(l);
        }
        let base = t.nodes.len() as u32;
        let mut next = Vec::new();
        for (g, kids) in groups.iter().enumerate() {
            let n = base + g as u32;
            let flink = if g + 1 < groups.len() { n + 1 } else { 0 };
            let blink = if g > 0 { n - 1 } else { 0 };
            let rs: Vec<Vec<u8>> = kids
                .iter()
                .map(|(c, k)| {
                    let mut r = (p.index_key)(k);
                    if r.len() % 2 == 1 {
                        r.push(0);
                    }
                    r.extend(c.to_be_bytes());
                    r
                })
                .collect();
            t.nodes.push(node(ns, 0, height, flink, blink, &rs));
            t.index.push(n);
            next.push((n, kids[0].1.clone()));
        }
        level = next;
    }
    let root = level.first().map_or(0, |x| x.0);
    let depth = if recs.is_empty() {
        0
    } else {
        u16::from(height)
    };
    let total = t.nodes.len() as u32;
    // Header node.
    let mut h = vec![0u8; 106];
    put16(&mut h, 0, depth);
    put32(&mut h, 2, root);
    put32(&mut h, 6, recs.len() as u32);
    put32(&mut h, 10, if nl > 0 { first } else { 0 });
    put32(&mut h, 14, if nl > 0 { first + nl - 1 } else { 0 });
    put16(&mut h, 18, ns as u16);
    put16(&mut h, 20, p.max_key);
    put32(&mut h, 22, total);
    put32(&mut h, 26, 0);
    put32(&mut h, 32, ns as u32);
    h[37] = p.compare;
    put32(&mut h, 38, p.attributes);
    let map_len = ns - 248 - 8;
    let mut map = vec![0u8; map_len];
    for n in 0..total as usize {
        if n / 8 < map_len {
            map[n / 8] |= 0x80 >> (n % 8);
        }
    }
    t.nodes[0] = node(ns, 1, 0, 0, 0, &[h, vec![0u8; 128], map]);
    t
}

// ---------------------------------------------------------------- items

#[derive(Debug, Clone)]
enum Kind {
    Dir,
    File {
        data: Vec<u8>,
        rsrc: Vec<u8>,
        pieces: u32,
        ftype: [u8; 4],
        creator: [u8; 4],
        mode: u16,
        special: u32,
    },
}

#[derive(Debug, Clone)]
struct Item {
    /// Spec path without leading `/` ("" for the root).
    path: String,
    name: String,
    parent: u32,
    cnid: u32,
    kind: Kind,
}

fn parent_of(p: &str) -> &str {
    p.rsplit_once('/').map_or("", |x| x.0)
}

fn items(spec: &HfsSpec) -> Vec<Item> {
    let mut dirs: BTreeSet<String> = BTreeSet::new();
    let add_parents = |p: &str, dirs: &mut BTreeSet<String>| {
        let mut q = parent_of(p);
        while !q.is_empty() {
            dirs.insert(q.to_string());
            q = parent_of(q);
        }
    };
    for d in &spec.dirs {
        dirs.insert(d.clone());
        add_parents(d, &mut dirs);
    }
    let mut files: Vec<(String, Kind)> = Vec::new();
    for f in &spec.files {
        add_parents(&f.path, &mut dirs);
        files.push((
            f.path.clone(),
            Kind::File {
                data: f.data.clone(),
                rsrc: f.rsrc.clone(),
                pieces: f.pieces,
                ftype: f.ftype,
                creator: f.creator,
                mode: 0o100644,
                special: 0,
            },
        ));
    }
    if spec.plus {
        for (p, target) in &spec.symlinks {
            add_parents(p, &mut dirs);
            files.push((
                p.clone(),
                Kind::File {
                    data: target.as_bytes().to_vec(),
                    rsrc: Vec::new(),
                    pieces: 1,
                    ftype: *b"slnk",
                    creator: *b"rhap",
                    mode: 0o120755,
                    special: 0,
                },
            ));
        }
        if spec.journaled {
            files.push((".journal".into(), file_kind(vec![0xAA; 8192])));
            files.push((".journal_info_block".into(), file_kind(vec![0x55; 512])));
        }
    }
    let mut out = vec![Item {
        path: String::new(),
        name: spec.volume_name.clone(),
        parent: 1,
        cnid: 2,
        kind: Kind::Dir,
    }];
    let mut ids: BTreeMap<String, u32> = BTreeMap::new();
    ids.insert(String::new(), 2);
    let mut next = 16u32;
    let mut new_id = || {
        next += 1;
        next - 1
    };
    for d in &dirs {
        ids.insert(d.clone(), new_id());
    }
    for d in &dirs {
        out.push(Item {
            path: d.clone(),
            name: d.rsplit('/').next().unwrap_or(d).to_string(),
            parent: ids[parent_of(d)],
            cnid: ids[d],
            kind: Kind::Dir,
        });
    }
    for (p, k) in files {
        out.push(Item {
            name: p.rsplit('/').next().unwrap_or(&p).to_string(),
            parent: ids[parent_of(&p)],
            cnid: new_id(),
            path: p,
            kind: k,
        });
    }
    if spec.plus && !spec.hard_links.is_empty() {
        let private = new_id();
        out.push(Item {
            path: PRIVATE_FILES.into(),
            name: PRIVATE_FILES.into(),
            parent: 2,
            cnid: private,
            kind: Kind::Dir,
        });
        for (paths, data) in &spec.hard_links {
            let inode = new_id();
            out.push(Item {
                path: format!("{PRIVATE_FILES}/iNode{inode}"),
                name: format!("iNode{inode}"),
                parent: private,
                cnid: inode,
                kind: file_kind(data.clone()),
            });
            for p in paths {
                out.push(Item {
                    name: p.rsplit('/').next().unwrap_or(p).to_string(),
                    parent: ids[parent_of(p)],
                    cnid: new_id(),
                    path: p.clone(),
                    kind: Kind::File {
                        data: Vec::new(),
                        rsrc: Vec::new(),
                        pieces: 1,
                        ftype: *b"hlnk",
                        creator: *b"hfs+",
                        mode: 0o100644,
                        special: inode,
                    },
                });
            }
        }
    }
    out
}

fn file_kind(data: Vec<u8>) -> Kind {
    Kind::File {
        data,
        rsrc: Vec::new(),
        pieces: 1,
        ftype: [0; 4],
        creator: [0; 4],
        mode: 0o100644,
        special: 0,
    }
}

// ---------------------------------------------------------------- volume

/// Extents and `(volume offset, bytes)` pieces of a fork.
type Placed = (Vec<(u32, u32)>, Vec<(u64, u64)>);
/// A catalog record: sort key, key, data, path, is a thread.
type CatRec = ((u32, Vec<u16>), Vec<u8>, Vec<u8>, String, bool);
/// An extents overflow record: sort key, key, data.
type ExtRec = ((u32, u8, u32), Vec<u8>, Vec<u8>);

struct Vb {
    bs: u64,
    /// Volume-relative byte of allocation block 0.
    base: u64,
    next: u64,
    img: Vec<u8>,
}

impl Vb {
    fn pos(&self, block: u64) -> u64 {
        self.base + block * self.bs
    }

    fn alloc(&mut self, data: &[u8], blocks: u64) -> u64 {
        let start = self.next;
        let p = self.pos(start) as usize;
        put(&mut self.img, p, data);
        self.next += blocks;
        let end = self.pos(self.next) as usize;
        if self.img.len() < end {
            self.img.resize(end, 0);
        }
        start
    }

    /// Place a fork: extents and `(volume offset, bytes)` pieces.
    fn fork(&mut self, data: &[u8], pieces: u32) -> Placed {
        let mut ext = Vec::new();
        let mut at = Vec::new();
        if data.is_empty() {
            return (ext, at);
        }
        let blocks = (data.len() as u64).div_ceil(self.bs);
        let per = blocks.div_ceil(u64::from(pieces)).max(1);
        let mut done = 0u64;
        while done < blocks {
            let n = per.min(blocks - done);
            let a = (done * self.bs) as usize;
            let b = (((done + n) * self.bs) as usize).min(data.len());
            let s = self.alloc(&data[a..b], n);
            ext.push((s as u32, n as u32));
            at.push((self.pos(s), (b - a) as u64));
            done += n;
            if done < blocks {
                self.next += 1;
            }
        }
        (ext, at)
    }
}

fn fork_plus(d: &mut Vec<u8>, off: usize, logical: u64, ext: &[(u32, u32)]) {
    put64(d, off, logical);
    put32(d, off + 12, ext.iter().map(|e| e.1).sum());
    for (i, &(s, c)) in ext.iter().take(8).enumerate() {
        put32(d, off + 16 + 8 * i, s);
        put32(d, off + 20 + 8 * i, c);
    }
}

fn ext_hfs(d: &mut Vec<u8>, off: usize, ext: &[(u32, u32)]) {
    for (i, &(s, c)) in ext.iter().take(3).enumerate() {
        put16(d, off + 4 * i, s as u16);
        put16(d, off + 4 * i + 2, c as u16);
    }
}

fn key_plus(parent: u32, name: &str) -> Vec<u8> {
    let u = utf16(name);
    let mut k = Vec::new();
    put16(&mut k, 0, 6 + 2 * u.len() as u16);
    put32(&mut k, 2, parent);
    put16(&mut k, 6, u.len() as u16);
    for (i, c) in u.iter().enumerate() {
        put16(&mut k, 8 + 2 * i, *c);
    }
    k
}

fn key_hfs(parent: u32, name: &str) -> Vec<u8> {
    let n = macroman::encode(name);
    let n = &n[..n.len().min(31)];
    let mut k = vec![(6 + n.len()) as u8, 0];
    k.extend(parent.to_be_bytes());
    k.push(n.len() as u8);
    k.extend_from_slice(n);
    k
}

/// HFS catalog index keys are padded to the maximum length (37).
fn index_key_hfs(k: &[u8]) -> Vec<u8> {
    let mut r = k.to_vec();
    r.resize(38, 0);
    r[0] = 37;
    r
}

fn same_key(k: &[u8]) -> Vec<u8> {
    k.to_vec()
}

/// A built volume, positions relative to its start.
struct Vol {
    img: Vec<u8>,
    data: BTreeMap<String, Vec<(u64, u64)>>,
    rsrc: BTreeMap<String, Vec<(u64, u64)>>,
    cnids: BTreeMap<String, u32>,
    catalog_nodes: Vec<(u64, u64)>,
    catalog_leaves: Vec<u32>,
    catalog_index: Vec<u32>,
    record_node: BTreeMap<String, u32>,
    thread_node: BTreeMap<String, u32>,
    extents_nodes: Vec<(u64, u64)>,
}

fn build_volume(spec: &HfsSpec) -> Vol {
    let plus = spec.plus;
    let bs = u64::from(spec.block_size);
    let ns = if plus { spec.node_size as usize } else { 512 };
    let base = if plus { 0 } else { 2048 };
    let mut vb = Vb {
        bs,
        base,
        next: 0,
        img: vec![0u8; base as usize],
    };
    // Boot blocks + header (HFS+: inside the first blocks), bitmap.
    if plus {
        let head = 1536u64.div_ceil(bs);
        vb.alloc(&[], head);
        vb.alloc(&[], 1);
    } else {
        vb.img.resize(2048, 0);
    }
    let all = items(spec);
    let mut out = Vol {
        img: Vec::new(),
        data: BTreeMap::new(),
        rsrc: BTreeMap::new(),
        cnids: BTreeMap::new(),
        catalog_nodes: Vec::new(),
        catalog_leaves: Vec::new(),
        catalog_index: Vec::new(),
        record_node: BTreeMap::new(),
        thread_node: BTreeMap::new(),
        extents_nodes: Vec::new(),
    };
    // Catalog records: (sort key, key, data, path, is thread).
    let mut recs: Vec<CatRec> = Vec::new();
    // Extents overflow records: (sort key, key, data).
    let mut ovf: Vec<ExtRec> = Vec::new();
    let per_rec = if plus { 8 } else { 3 };
    let (mut nfiles, mut nfolders, mut root_files) = (0u32, 0u32, 0u16);
    for it in &all {
        let shown = format!("/{}", it.path);
        let shown = if it.path.is_empty() {
            "/".to_string()
        } else {
            shown
        };
        out.cnids.insert(shown.clone(), it.cnid);
        let dname = disk_name(&it.name);
        let key = if plus {
            key_plus(it.parent, &dname)
        } else {
            key_hfs(it.parent, &dname)
        };
        let sort = (it.parent, utf16(&dname));
        let mut thread = Vec::new();
        match &it.kind {
            Kind::Dir => {
                if it.cnid != 2 {
                    nfolders += 1;
                }
                let valence = all.iter().filter(|c| c.parent == it.cnid).count() as u32;
                let mut d = Vec::new();
                if plus {
                    put16(&mut d, 0, 1);
                    put32(&mut d, 4, valence);
                    put32(&mut d, 8, it.cnid);
                    for o in [12, 16, 20, 24] {
                        put32(&mut d, o, MTIME_SECS);
                    }
                    put32(&mut d, 32, 99);
                    put32(&mut d, 36, 99);
                    put16(&mut d, 42, 0o040755);
                    put32(&mut d, 84, 0);
                    put16(&mut thread, 0, 3);
                } else {
                    d.push(1);
                    d.push(0);
                    put16(&mut d, 4, valence as u16);
                    put32(&mut d, 6, it.cnid);
                    put32(&mut d, 10, MTIME_SECS);
                    put32(&mut d, 14, MTIME_SECS);
                    d.resize(70, 0);
                    thread.push(3);
                }
                recs.push((sort, key, d, shown.clone(), false));
            }
            Kind::File {
                data,
                rsrc,
                pieces,
                ftype,
                creator,
                mode,
                special,
            } => {
                nfiles += 1;
                if it.parent == 2 {
                    root_files += 1;
                }
                let (dext, dat) = vb.fork(data, *pieces);
                let (rext, rat) = vb.fork(rsrc, 1);
                if !data.is_empty() {
                    out.data.insert(shown.clone(), dat);
                }
                if !rsrc.is_empty() {
                    out.rsrc.insert(shown.clone(), rat);
                }
                for (ft, ext) in [(0u8, &dext), (0xFF, &rext)] {
                    let mut start = 0u32;
                    for (i, chunk) in ext.chunks(per_rec).enumerate() {
                        if i > 0 {
                            let mut k = Vec::new();
                            let mut d = Vec::new();
                            if plus {
                                put16(&mut k, 0, 10);
                                k.push(ft);
                                k.push(0);
                                put32(&mut k, 4, it.cnid);
                                put32(&mut k, 8, start);
                                d.resize(64, 0);
                                for (j, &(s, c)) in chunk.iter().enumerate() {
                                    put32(&mut d, 8 * j, s);
                                    put32(&mut d, 8 * j + 4, c);
                                }
                            } else {
                                k = vec![7, ft];
                                k.extend(it.cnid.to_be_bytes());
                                k.extend((start as u16).to_be_bytes());
                                d.resize(12, 0);
                                ext_hfs(&mut d, 0, chunk);
                            }
                            ovf.push(((it.cnid, ft, start), k, d));
                        }
                        start += chunk.iter().map(|e| e.1).sum::<u32>();
                    }
                }
                let mut d = Vec::new();
                if plus {
                    put16(&mut d, 0, 2);
                    put32(&mut d, 8, it.cnid);
                    for o in [12, 16, 20, 24] {
                        put32(&mut d, o, MTIME_SECS);
                    }
                    put32(&mut d, 32, 99);
                    put32(&mut d, 36, 99);
                    put16(&mut d, 42, *mode);
                    put32(&mut d, 44, *special);
                    put(&mut d, 48, ftype);
                    put(&mut d, 52, creator);
                    fork_plus(&mut d, 88, data.len() as u64, &dext);
                    fork_plus(&mut d, 168, rsrc.len() as u64, &rext);
                    d.resize(248, 0);
                    put16(&mut thread, 0, 4);
                } else {
                    d.push(2);
                    d.push(0);
                    put(&mut d, 4, ftype);
                    put(&mut d, 8, creator);
                    put32(&mut d, 20, it.cnid);
                    put32(&mut d, 26, data.len() as u32);
                    put32(
                        &mut d,
                        30,
                        (dext.iter().map(|e| e.1).sum::<u32>() as u64 * bs) as u32,
                    );
                    put32(&mut d, 36, rsrc.len() as u32);
                    put32(
                        &mut d,
                        40,
                        (rext.iter().map(|e| e.1).sum::<u32>() as u64 * bs) as u32,
                    );
                    put32(&mut d, 44, MTIME_SECS);
                    put32(&mut d, 48, MTIME_SECS);
                    d.resize(102, 0);
                    ext_hfs(&mut d, 74, &dext);
                    ext_hfs(&mut d, 86, &rext);
                }
                recs.push((sort, key, d, shown.clone(), false));
            }
        }
        // Thread records: every folder; HFS+ files too.
        if !thread.is_empty() {
            let tkey = if plus {
                key_plus(it.cnid, "")
            } else {
                key_hfs(it.cnid, "")
            };
            if plus {
                put32(&mut thread, 4, it.parent);
                let u = utf16(&dname);
                put16(&mut thread, 8, u.len() as u16);
                for (i, c) in u.iter().enumerate() {
                    put16(&mut thread, 10 + 2 * i, *c);
                }
            } else {
                thread.resize(46, 0);
                put32(&mut thread, 10, it.parent);
                let n = macroman::encode(&dname);
                let n = &n[..n.len().min(31)];
                thread[14] = n.len() as u8;
                thread[15..15 + n.len()].copy_from_slice(n);
            }
            recs.push(((it.cnid, Vec::new()), tkey, thread, shown, true));
        }
    }
    recs.sort_by(|a, b| a.0.cmp(&b.0));
    ovf.sort_by_key(|a| a.0);

    // Extents overflow file, then the catalog file.
    let ext_tree = btree(
        &ovf.iter()
            .map(|r| (r.1.clone(), r.2.clone()))
            .collect::<Vec<_>>(),
        &TreeParams {
            ns,
            max_key: if plus { 10 } else { 7 },
            attributes: if plus { 2 } else { 0 },
            compare: 0,
            index_key: same_key,
        },
    );
    let cat_tree = btree(
        &recs
            .iter()
            .map(|r| (r.1.clone(), r.2.clone()))
            .collect::<Vec<_>>(),
        &TreeParams {
            ns,
            max_key: if plus { 516 } else { 37 },
            attributes: if plus { 6 } else { 0 },
            compare: if spec.hfsx {
                0xBC
            } else if plus {
                0xCF
            } else {
                0
            },
            index_key: if plus { same_key } else { index_key_hfs },
        },
    );
    let place = |t: &Tree, vb: &mut Vb| -> (u64, u64, Vec<(u64, u64)>) {
        let bytes: Vec<u8> = t.nodes.concat();
        let blocks = (bytes.len() as u64).div_ceil(vb.bs);
        let s = vb.alloc(&bytes, blocks);
        let nodes = (0..t.nodes.len() as u64)
            .map(|i| (vb.pos(s) + i * ns as u64, ns as u64))
            .collect();
        (s, blocks, nodes)
    };
    let (xs, xb, xn) = place(&ext_tree, &mut vb);
    let (cs, cb, cn) = place(&cat_tree, &mut vb);
    out.extents_nodes = xn;
    out.catalog_nodes = cn;
    out.catalog_leaves = cat_tree.leaves.clone();
    out.catalog_index = cat_tree.index.clone();
    for (i, r) in recs.iter().enumerate() {
        let n = cat_tree.leaf_of[i];
        if r.4 {
            out.thread_node.insert(r.3.clone(), n);
        } else {
            out.record_node.insert(r.3.clone(), n);
        }
    }

    // Tail: the alternate header 1024 bytes before the end.
    let tail = if plus { 1024u64.div_ceil(bs).max(1) } else { 0 };
    vb.alloc(&[], tail);
    let total = vb.next;
    let vol_len = if plus {
        total * bs
    } else {
        base + total * bs + 1024
    };
    vb.img.resize(vol_len as usize, 0);
    let mut h = Vec::new();
    let ext_bytes = ext_tree.nodes.len() as u64 * ns as u64;
    let cat_bytes = cat_tree.nodes.len() as u64 * ns as u64;
    if plus {
        put16(&mut h, 0, if spec.hfsx { 0x4858 } else { 0x482B });
        put16(&mut h, 2, if spec.hfsx { 5 } else { 4 });
        let attrs = 0x100 | if spec.journaled { 1 << 13 } else { 0 };
        put32(&mut h, 4, attrs);
        put(&mut h, 8, b"10.0");
        put32(&mut h, 16, MTIME_SECS);
        put32(&mut h, 20, MTIME_SECS);
        put32(&mut h, 32, nfiles);
        put32(&mut h, 36, nfolders);
        put32(&mut h, 40, bs as u32);
        put32(&mut h, 44, total as u32);
        put32(&mut h, 48, 0);
        put32(
            &mut h,
            64,
            all.iter().map(|i| i.cnid).max().unwrap_or(16) + 1,
        );
        let head = 1536u64.div_ceil(bs);
        fork_plus(&mut h, 112, bs, &[(head as u32, 1)]);
        fork_plus(&mut h, 192, ext_bytes, &[(xs as u32, xb as u32)]);
        fork_plus(&mut h, 272, cat_bytes, &[(cs as u32, cb as u32)]);
        h.resize(512, 0);
    } else {
        put16(&mut h, 0, 0x4244);
        put32(&mut h, 2, MTIME_SECS);
        put32(&mut h, 6, MTIME_SECS);
        put16(&mut h, 10, 0x100);
        put16(&mut h, 12, root_files);
        put16(&mut h, 14, 3);
        put16(&mut h, 18, total as u16);
        put32(&mut h, 20, bs as u32);
        put32(&mut h, 24, bs as u32);
        put16(&mut h, 28, (base / 512) as u16);
        put32(
            &mut h,
            30,
            all.iter().map(|i| i.cnid).max().unwrap_or(16) + 1,
        );
        put16(&mut h, 34, 0);
        let n = macroman::encode(&spec.volume_name);
        let n = &n[..n.len().min(27)];
        h.resize(36, 0);
        h.push(n.len() as u8);
        h.extend_from_slice(n);
        put32(&mut h, 84, nfiles);
        put32(&mut h, 88, nfolders);
        put32(&mut h, 130, ext_bytes as u32);
        ext_hfs(&mut h, 134, &[(xs as u32, xb as u32)]);
        put32(&mut h, 146, cat_bytes as u32);
        ext_hfs(&mut h, 150, &[(cs as u32, cb as u32)]);
        h.resize(512, 0);
    }
    put(&mut vb.img, 1024, &h);
    let alt = vol_len as usize - 1024;
    put(&mut vb.img, alt, &h);
    out.img = vb.img;
    out
}

fn shift(m: &mut BTreeMap<String, Vec<(u64, u64)>>, by: u64) {
    for v in m.values_mut() {
        for x in v.iter_mut() {
            x.0 += by;
        }
    }
}

fn apm(img: &mut Vec<u8>, unit: u64, part: (u64, u64), total: u64) {
    let u = unit as usize;
    let mut ddr = Vec::new();
    put16(&mut ddr, 0, 0x4552);
    put16(&mut ddr, 2, unit as u16);
    put32(&mut ddr, 4, (total / unit) as u32);
    put(img, 0, &ddr);
    for (i, (name, ty, start, count)) in [
        ("Apple", "Apple_partition_map", 1u64, 2u64),
        ("Test HFS", "Apple_HFS", part.0 / unit, part.1 / unit),
    ]
    .into_iter()
    .enumerate()
    {
        let mut e = Vec::new();
        put16(&mut e, 0, 0x504D);
        put32(&mut e, 4, 2);
        put32(&mut e, 8, start as u32);
        put32(&mut e, 12, count as u32);
        put(&mut e, 16, name.as_bytes());
        put(&mut e, 48, ty.as_bytes());
        put32(&mut e, 84, count as u32);
        put32(&mut e, 88, 0x33);
        e.resize(512, 0);
        put(img, u * (i + 1), &e);
    }
}

/// Build an image.
pub fn build(spec: &HfsSpec) -> HfsBuilt {
    let v = build_volume(spec);
    let vol_len = v.img.len() as u64;
    let mut b = HfsBuilt {
        data: v.data,
        rsrc: v.rsrc,
        cnids: v.cnids,
        catalog_nodes: v.catalog_nodes,
        catalog_leaves: v.catalog_leaves,
        catalog_index: v.catalog_index,
        record_node: v.record_node,
        thread_node: v.thread_node,
        extents_nodes: v.extents_nodes,
        volume_len: vol_len,
        ..HfsBuilt::default()
    };
    let (image, part_off, vol_off) = match spec.container {
        Container::Bare => (v.img, 0, 0),
        Container::Apm { unit } => {
            let off = 32768u64;
            let len = vol_len.next_multiple_of(unit);
            let mut img = vec![0u8; off as usize];
            img.extend_from_slice(&v.img);
            img.resize((off + len) as usize, 0);
            let total = img.len() as u64;
            apm(&mut img, unit, (off, len), total);
            (img, off, off)
        }
        Container::Hybrid => {
            let iso = isokit::build(&isokit::Spec {
                files: spec
                    .files
                    .iter()
                    .map(|f| isokit::TestFile::new(&f.path.replace(':', "_"), f.data.clone()))
                    .collect(),
                dirs: spec.dirs.clone(),
                iso: true,
                joliet: true,
                rock_ridge: true,
                udf: None,
                volume_id: spec.volume_name.clone(),
            });
            let mut img = iso.image;
            let off = (img.len() as u64).next_multiple_of(SECTOR);
            img.resize(off as usize, 0);
            img.extend_from_slice(&v.img);
            let len = vol_len.next_multiple_of(512);
            img.resize((off + len) as usize, 0);
            let total = img.len() as u64;
            apm(&mut img, 512, (off, len), total);
            (img, off, off)
        }
        Container::Wrapper => {
            assert!(spec.plus, "an HFS wrapper holds an HFS+ volume");
            // Wrapper: MDB at 1024, bitmap at 1536, allocation block 0 at
            // 2048 (2048-byte blocks), the HFS+ volume from block 1.
            let abs = 2048u64;
            let count = vol_len.div_ceil(abs);
            let nblocks = 1 + count;
            let total = 2048 + nblocks * abs + 1024;
            let mut img = vec![0u8; total as usize];
            let off = 2048 + abs;
            put(&mut img, off as usize, &v.img);
            let mut h = Vec::new();
            put16(&mut h, 0, 0x4244);
            put32(&mut h, 2, MTIME_SECS);
            put32(&mut h, 6, MTIME_SECS);
            put16(&mut h, 10, 0x100);
            put16(&mut h, 14, 3);
            put16(&mut h, 18, nblocks as u16);
            put32(&mut h, 20, abs as u32);
            put16(&mut h, 28, 4);
            h.resize(36, 0);
            h.push(7);
            h.extend_from_slice(b"Wrapper");
            put16(&mut h, 124, 0x482B);
            put16(&mut h, 126, 1);
            put16(&mut h, 128, count as u16);
            h.resize(512, 0);
            put(&mut img, 1024, &h);
            put(&mut img, total as usize - 1024, &h);
            (img, 0, off)
        }
    };
    shift(&mut b.data, vol_off);
    shift(&mut b.rsrc, vol_off);
    for x in b.catalog_nodes.iter_mut().chain(b.extents_nodes.iter_mut()) {
        x.0 += vol_off;
    }
    b.partition_offset = part_off;
    b.volume_offset = vol_off;
    b.primary_header = vol_off + 1024;
    b.alternate_header = vol_off + vol_len - 1024;
    // Whole sectors, like a disc image.
    let mut image = image;
    let n = (image.len() as u64).next_multiple_of(SECTOR);
    image.resize(n as usize, 0);
    b.image = image;
    b
}
