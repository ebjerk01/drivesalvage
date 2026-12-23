// SPDX-License-Identifier: GPL-3.0-or-later
//! Reading btrfs tree blocks: logical addresses through the chunk map to
//! every copy on the devices given (DUP, RAID1 mirrors), checksum, owner and
//! position checks, and range walks over a tree.
//!
//! Provenance: written from the node header, key pointer and item layouts
//! in the btrfs documentation ("On-disk Format": Header, Internal Node, Leaf
//! Node; `dev-btrfs-design.rst`: "Btree data structures"). The checks (the
//! block's own logical address, the filesystem UUID, the generation the
//! parent expects, levels that decrease by one) are those the design page
//! describes; the fallback to the next copy is our own.

use std::collections::HashMap;
use std::io::{Read, Seek};
use std::rc::Rc;

use drivesalvage_discfs::{DiscImage, Issue, Severity};

use super::chunks::{Chunk, ChunkMap, BG_METADATA, CHUNK_ITEM};
use super::csum::CsumType;
use super::sb::Super;
use super::util::{le32, le64, Key};

/// Size of the node header.
pub(crate) const HDR: usize = 0x65;
/// Nodes kept in memory before the cache is dropped.
const CACHE_NODES: usize = 4096;
/// Deepest tree followed (the format allows levels 0..7).
pub(crate) const MAX_LEVEL: u8 = 7;
/// Most errors kept per walk.
const MAX_ERRORS: usize = 64;

/// A verified tree block.
#[derive(Debug)]
pub(crate) struct Node {
    pub owner: u64,
    pub generation: u64,
    pub level: u8,
    pub nritems: usize,
    pub data: Vec<u8>,
}

impl Node {
    /// Leaf item `i`: key and data (empty when its bounds are bad).
    pub(crate) fn item(&self, i: usize) -> (Key, &[u8]) {
        let o = HDR + 25 * i;
        let k = Key::parse(&self.data, o);
        let off = le32(&self.data, o + 17) as usize + HDR;
        let size = le32(&self.data, o + 21) as usize;
        let d = self.data.get(off..off.saturating_add(size)).unwrap_or(&[]);
        (k, d)
    }

    /// Key pointer `i` of an internal node: key, child block, generation.
    pub(crate) fn ptr(&self, i: usize) -> (Key, u64, u64) {
        let o = HDR + 33 * i;
        (
            Key::parse(&self.data, o),
            le64(&self.data, o + 17),
            le64(&self.data, o + 25),
        )
    }
}

/// The volume: devices, geometry, chunk map and a node cache.
pub(crate) struct Vol<'a, R> {
    /// `(devid, image)`; the first is the image the report's extents refer to.
    pub devs: Vec<(u64, &'a mut DiscImage<R>)>,
    pub sb: Super,
    pub csum: CsumType,
    pub chunks: ChunkMap,
    pub nodesize: u64,
    pub sectorsize: u64,
    cache: HashMap<u64, Rc<Node>>,
    pub issues: Vec<Issue>,
    /// Tree blocks read from a second copy because the first was bad.
    pub nodes_from_copy: u64,
    /// Tree blocks no copy of which could be read.
    pub nodes_bad: u64,
}

impl<'a, R: Read + Seek> Vol<'a, R> {
    pub(crate) fn new(devs: Vec<(u64, &'a mut DiscImage<R>)>, sb: Super) -> Self {
        let csum = CsumType::from_raw(sb.csum_type).unwrap_or(CsumType::Crc32c);
        let chunks = ChunkMap::from_sys_array(&sb.sys_chunk_array);
        Vol {
            devs,
            csum,
            chunks,
            nodesize: sb.nodesize as u64,
            sectorsize: sb.sectorsize as u64,
            sb,
            cache: HashMap::new(),
            issues: Vec::new(),
            nodes_from_copy: 0,
            nodes_bad: 0,
        }
    }

    pub(crate) fn issue(&mut self, sev: Severity, msg: impl Into<String>) {
        self.issues.push(Issue::new(sev, "btrfs", None, msg));
    }

    /// Index in `devs` of a device id.
    pub(crate) fn dev_index(&self, devid: u64) -> Option<usize> {
        self.devs.iter().position(|d| d.0 == devid)
    }

    /// Read `len` bytes at a physical position of device `devid`, only if
    /// every byte was rescued.
    pub(crate) fn read_phys(&mut self, devid: u64, pos: u64, len: u64) -> Result<Vec<u8>, String> {
        let i = self
            .dev_index(devid)
            .ok_or_else(|| format!("device {devid} is not given"))?;
        self.devs[i]
            .1
            .read_meta(pos, len)
            .map_err(|e| e.to_string())
    }

    /// Load the chunk tree (after the system chunks of the superblock).
    pub(crate) fn load_chunk_tree(&mut self, root: u64, level: u8) -> Result<usize, String> {
        let mut found = Vec::new();
        let errs = self.visit(
            root,
            level,
            None,
            Key::new(256, CHUNK_ITEM, 0),
            Key::new(256, CHUNK_ITEM, u64::MAX),
            &mut |_, k, d| {
                if k.ty == CHUNK_ITEM {
                    if let Some((c, _)) = Chunk::parse(d, 0, k.offset) {
                        found.push(c);
                    }
                }
            },
        );
        if found.is_empty() {
            return Err(errs
                .first()
                .cloned()
                .unwrap_or_else(|| "the chunk tree is empty".into()));
        }
        let n = found.len();
        for c in found {
            self.chunks.insert(c);
        }
        for e in errs {
            self.issue(Severity::Warning, format!("chunk tree: {e}"));
        }
        Ok(n)
    }

    fn check_node(&self, b: &[u8], logical: u64) -> Result<(), String> {
        if le64(b, 0x30) != logical {
            return Err(format!(
                "tree block at logical {logical} records address {} (misplaced or overwritten)",
                le64(b, 0x30)
            ));
        }
        if b[0x20..0x30] != self.sb.metadata_uuid {
            return Err(format!(
                "tree block at logical {logical} belongs to another file system"
            ));
        }
        if !self.csum.verify(&b[0x20..], &b[..0x20]) {
            return Err(format!(
                "tree block at logical {logical}: checksum mismatch"
            ));
        }
        let level = b[0x64];
        let n = le32(b, 0x60) as usize;
        let per = if level == 0 { 25 } else { 33 };
        if level > MAX_LEVEL || HDR + n * per > b.len() {
            return Err(format!("tree block at logical {logical}: bad header"));
        }
        Ok(())
    }

    /// Read and verify the tree block at `logical`, trying every copy.
    pub(crate) fn node(&mut self, logical: u64, gen: Option<u64>) -> Result<Rc<Node>, String> {
        if let Some(n) = self.cache.get(&logical) {
            return Ok(n.clone());
        }
        let ns = self.nodesize;
        let pieces = self.chunks.map(logical, ns)?;
        let ncopies = pieces.iter().map(|p| p.copies.len()).max().unwrap_or(0);
        let mut why = String::from("no copy on the devices given");
        for k in 0..ncopies {
            let mut buf = Vec::with_capacity(ns as usize);
            let mut ok = true;
            for p in &pieces {
                let Some(&(devid, phys)) = p.copies.get(k).or(p.copies.first()) else {
                    ok = false;
                    break;
                };
                match self.read_phys(devid, phys, p.len) {
                    Ok(b) => buf.extend_from_slice(&b),
                    Err(e) => {
                        why = format!("tree block at logical {logical}: {e}");
                        ok = false;
                        break;
                    }
                }
            }
            if !ok {
                continue;
            }
            if let Err(e) = self.check_node(&buf, logical) {
                why = e;
                continue;
            }
            let g = le64(&buf, 0x50);
            if let Some(want) = gen {
                if g != want {
                    why = format!(
                        "tree block at logical {logical} has generation {g}, its parent expects {want} (a stale or lost write)"
                    );
                    continue;
                }
            }
            if k > 0 {
                self.nodes_from_copy += 1;
            }
            let n = Rc::new(Node {
                owner: le64(&buf, 0x58),
                generation: g,
                level: buf[0x64],
                nritems: le32(&buf, 0x60) as usize,
                data: buf,
            });
            if self.cache.len() >= CACHE_NODES {
                self.cache.clear();
            }
            self.cache.insert(logical, n.clone());
            return Ok(n);
        }
        self.nodes_bad += 1;
        Err(why)
    }

    /// Walk the items with keys in `[lo, hi]` of the tree rooted at `root`
    /// (level `level`), calling `f(node, key, data)` in key order. Returns
    /// what could not be read.
    pub(crate) fn visit(
        &mut self,
        root: u64,
        level: u8,
        gen: Option<u64>,
        lo: Key,
        hi: Key,
        f: &mut dyn FnMut(&Node, Key, &[u8]),
    ) -> Vec<String> {
        let mut errs = Vec::new();
        self.visit_rec(root, Some(level), gen, lo, hi, f, &mut errs, 0);
        errs
    }

    #[allow(clippy::too_many_arguments)]
    fn visit_rec(
        &mut self,
        at: u64,
        level: Option<u8>,
        gen: Option<u64>,
        lo: Key,
        hi: Key,
        f: &mut dyn FnMut(&Node, Key, &[u8]),
        errs: &mut Vec<String>,
        depth: usize,
    ) {
        if depth > MAX_LEVEL as usize + 1 {
            return;
        }
        let n = match self.node(at, gen) {
            Ok(n) => n,
            Err(e) => {
                if errs.len() < MAX_ERRORS {
                    errs.push(e);
                }
                return;
            }
        };
        if let Some(l) = level {
            if n.level != l {
                if errs.len() < MAX_ERRORS {
                    errs.push(format!(
                        "tree block at logical {at} has level {}, expected {l}",
                        n.level
                    ));
                }
                return;
            }
        }
        if n.level == 0 {
            for i in 0..n.nritems {
                let (k, d) = n.item(i);
                if k >= lo && k <= hi {
                    f(&n, k, d);
                }
            }
            return;
        }
        for i in 0..n.nritems {
            let (k, child, cgen) = n.ptr(i);
            if k > hi {
                break;
            }
            if i + 1 < n.nritems && n.ptr(i + 1).0 <= lo {
                continue;
            }
            self.visit_rec(
                child,
                Some(n.level - 1),
                Some(cgen),
                lo,
                hi,
                f,
                errs,
                depth + 1,
            );
        }
    }

    /// Read `len` bytes at logical `logical` from the first copy whose bytes
    /// were all rescued (and, with `check`, pass it). Returns the bytes and
    /// whether any copy passed.
    pub(crate) fn read_logical(
        &mut self,
        logical: u64,
        len: u64,
        check: &dyn Fn(&[u8]) -> bool,
    ) -> Result<Vec<u8>, String> {
        let pieces = self.chunks.map(logical, len)?;
        let ncopies = pieces.iter().map(|p| p.copies.len()).max().unwrap_or(0);
        let mut why = String::from("no copy on the devices given");
        for k in 0..ncopies {
            let mut buf = Vec::with_capacity(len as usize);
            let mut ok = true;
            for p in &pieces {
                let Some(&(devid, phys)) = p.copies.get(k).or(p.copies.first()) else {
                    ok = false;
                    break;
                };
                match self.read_phys(devid, phys, p.len) {
                    Ok(b) => buf.extend_from_slice(&b),
                    Err(e) => {
                        why = e;
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                if check(&buf) {
                    return Ok(buf);
                }
                why = "checksum mismatch".into();
            }
        }
        Err(why)
    }

    /// Scan the metadata chunks for leaves (first copy on the first device
    /// only), calling `f` for every block that verifies. Refuses when the
    /// metadata chunks hold more than `limit` bytes. Returns bytes scanned.
    pub(crate) fn scan_metadata(
        &mut self,
        limit: u64,
        f: &mut dyn FnMut(&Node),
    ) -> Result<u64, String> {
        let chunks: Vec<Chunk> = self
            .chunks
            .chunks
            .values()
            .filter(|c| c.ty & BG_METADATA != 0)
            .cloned()
            .collect();
        let total: u64 = chunks.iter().map(|c| c.length).sum();
        if total > limit {
            return Err(format!(
                "the metadata chunks hold {} MiB, more than the {} MiB scan limit",
                total >> 20,
                limit >> 20
            ));
        }
        let primary = self.devs[0].0;
        let ss = self.sectorsize.max(512);
        let ns = self.nodesize;
        const WIN: u64 = 4 << 20;
        let mut scanned = 0u64;
        for c in chunks {
            let mut logical = c.start;
            let end = c.start + c.length;
            while logical < end {
                let span = WIN.min(end - logical);
                let pieces = match self.chunks.map(logical, span) {
                    Ok(p) => p,
                    Err(_) => break,
                };
                for p in pieces {
                    let Some(&(_, phys)) = p.copies.iter().find(|x| x.0 == primary) else {
                        continue;
                    };
                    if phys + p.len > self.devs[0].1.size() {
                        continue;
                    }
                    let mut buf = vec![0u8; p.len as usize];
                    if self.devs[0].1.read_raw(phys, &mut buf).is_err() {
                        continue;
                    }
                    scanned += p.len;
                    let mut o = 0u64;
                    while o + ns <= p.len {
                        let lg = p.logical + o;
                        let b = &buf[o as usize..(o + ns) as usize];
                        if le64(b, 0x30) == lg
                            && self.devs[0].1.bad_in(phys + o, phys + o + ns).is_empty()
                            && self.check_node(b, lg).is_ok()
                        {
                            let n = Node {
                                owner: le64(b, 0x58),
                                generation: le64(b, 0x50),
                                level: b[0x64],
                                nritems: le32(b, 0x60) as usize,
                                data: b.to_vec(),
                            };
                            f(&n);
                            o += ns;
                        } else {
                            o += ss;
                        }
                    }
                }
                logical += span;
            }
        }
        Ok(scanned)
    }
}
