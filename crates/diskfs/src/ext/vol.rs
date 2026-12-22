// SPDX-License-Identifier: GPL-3.0-or-later
//! An opened ext2/3/4 volume: block reads (through the journal replay
//! overlay), group descriptors with their backups, inode lookup, allocation
//! bitmaps, and mapping a file's logical blocks to volume blocks through
//! block maps (ext2/3), extent trees (ext4) or inline data.
//!
//! Provenance: written from the Linux kernel documentation "ext4 Data
//! Structures and Algorithms" (docs.kernel.org/filesystems/ext4/), pages
//! "Block Group Descriptors", "Block and inode Bitmaps", "Inode Table",
//! "Index Nodes", "The Contents of inode.i_block" (direct/indirect block
//! maps, extent tree with uninitialised extents, inline data), "Bigalloc" and
//! "Checksums". Damage handling is our own design. No file system
//! implementation was read.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek};
use std::rc::Rc;

use drivesalvage_discfs::{DiscImage, Issue, Severity};

use super::inode::{ext_header, ext_index, ext_leaf, Inode, FL_EXTENTS, FL_INLINE_DATA};
use super::journal::{Copy, Journal};
use super::sb::{
    desc_checksum_ok, desc_locations, Group, Super, BG_BLOCK_UNINIT, BG_INODE_UNINIT, RO_HUGE_FILE,
};
use super::util::{crc32c, le32};

/// Most inode-table blocks kept in memory.
const CACHE_BLOCKS: usize = 4096;
/// Most extent/indirect blocks read for one file.
const TREE_BUDGET: u32 = 1 << 20;
/// Most runs kept for one file.
const MAX_RUNS: usize = 1 << 22;

/// How to read the tree blocks of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pick {
    /// The current contents.
    Live,
    /// A deleted file: the version of each tree block (current, or a copy in
    /// the journal) that still lists the most of it.
    Old,
}

#[derive(Debug, Clone, Copy)]
enum Tree {
    Extent(u16),
    Indirect,
}

/// A run of a file's logical blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Run {
    pub lblk: u64,
    pub len: u64,
    /// First volume block; `None` for an uninitialised extent (reads as zeros).
    pub phys: Option<u64>,
}

/// Where a file's bytes are.
#[derive(Debug, Default)]
pub(crate) struct Mapping {
    pub runs: Vec<Run>,
    /// Tree blocks (extent nodes, indirect blocks) used.
    pub meta: Vec<u64>,
    /// Logical block ranges whose mapping could not be read, with why.
    pub gaps: Vec<(u64, u64, String)>,
    /// Inline data: (file offset, volume byte position, length).
    pub inline: Vec<(u64, u64, u64)>,
    /// Problems worth a note.
    pub notes: Vec<String>,
}

/// The opened volume.
pub(crate) struct Vol<'a, R> {
    pub img: &'a mut DiscImage<R>,
    pub sb: Super,
    pub bs: u64,
    pub groups: Vec<Option<Group>>,
    pub issues: Vec<Issue>,
    cache: HashMap<u64, Result<Rc<Vec<u8>>, String>>,
    bbitmaps: HashMap<u64, Option<Rc<Vec<u8>>>>,
    ibitmaps: HashMap<u64, Option<Rc<Vec<u8>>>>,
    /// Journal replay: volume block -> its newer copy in the log.
    pub overlay: HashMap<u64, Copy>,
    pub journal: Option<Journal>,
    /// Checksum mismatches by structure: count and a few examples.
    pub csum_bad: BTreeMap<&'static str, (u64, Vec<String>)>,
    /// Facts for the report's details.
    pub details: BTreeMap<String, String>,
}

impl<'a, R: Read + Seek> Vol<'a, R> {
    pub fn new(img: &'a mut DiscImage<R>, sb: Super) -> Self {
        let bs = sb.block_size();
        Vol {
            img,
            sb,
            bs,
            groups: Vec::new(),
            issues: Vec::new(),
            cache: HashMap::new(),
            bbitmaps: HashMap::new(),
            ibitmaps: HashMap::new(),
            overlay: HashMap::new(),
            journal: None,
            csum_bad: BTreeMap::new(),
            details: BTreeMap::new(),
        }
    }

    pub fn issue(&mut self, sev: Severity, msg: impl Into<String>) {
        self.issues.push(Issue::new(sev, "ext", None, msg));
    }

    pub fn csum_mismatch(&mut self, what: &'static str, example: String) {
        let e = self.csum_bad.entry(what).or_default();
        e.0 += 1;
        if e.1.len() < 5 {
            e.1.push(example);
        }
    }

    /// Read volume block `blk` (its replayed journal copy, if any).
    pub fn read_block(&mut self, blk: u64) -> Result<Vec<u8>, String> {
        if let Some(c) = self.overlay.get(&blk).copied() {
            if let Some(b) = self
                .journal
                .as_ref()
                .and_then(|j| j.read_copy(self.img, &c))
            {
                return Ok(b);
            }
        }
        if blk >= self.sb.blocks_count {
            return Err(format!("block {blk} lies past the end of the file system"));
        }
        self.img
            .read_meta(blk * self.bs, self.bs)
            .map_err(|e| format!("block {blk}: {e}"))
    }

    /// Read a block, keeping it in memory (inode tables, bitmaps).
    fn read_cached(&mut self, blk: u64) -> Result<Rc<Vec<u8>>, String> {
        if let Some(r) = self.cache.get(&blk) {
            return r.clone();
        }
        if self.cache.len() >= CACHE_BLOCKS {
            self.cache.clear();
        }
        let r = self.read_block(blk).map(Rc::new);
        self.cache.insert(blk, r.clone());
        r
    }

    /// Read the group descriptors, falling back to backup copies of the
    /// descriptor table for blocks that are unreadable or implausible.
    pub fn load_groups(&mut self) {
        let total = self.sb.groups_total();
        // Bound the work by what the image can hold (a garbage-but-sane
        // superblock must not make us allocate for billions of groups).
        let span = self.bs * self.sb.blocks_per_group as u64;
        let fit = self.img.size().div_ceil(span.max(1)) + 1;
        let n = if total > (1 << 22) {
            total.min(fit)
        } else {
            total
        };
        if n < total {
            self.issue(
                Severity::Warning,
                format!("the file system has {total} block groups but the image holds only about {n}; the rest are not read"),
            );
        }
        let db = self.sb.desc_bytes();
        let per = (self.bs / db).max(1);
        self.groups = vec![None; n as usize];
        let mut bad_primary = 0u64;
        let mut lost = 0u64;
        let mut first_lost = None;
        let mut csum_bad = 0u64;
        for k in 0..n.div_ceil(per) {
            let g0 = k * per;
            let (locs, _) = desc_locations(&self.sb, g0);
            let mut copies: Vec<(usize, Vec<u8>)> = Vec::new();
            for (i, &blk) in locs.iter().enumerate() {
                if let Ok(b) = self.read_block(blk) {
                    copies.push((i, b));
                    if copies.len() >= 3 {
                        break;
                    }
                } else if i == 0 {
                    bad_primary += 1;
                }
            }
            for g in g0..(g0 + per).min(n) {
                let off = ((g - g0) * db) as usize;
                let mut chosen = None;
                for (i, b) in &copies {
                    let d = &b[off..off + db as usize];
                    let gd = Group::parse(&self.sb, d);
                    let ok = desc_checksum_ok(&self.sb, g, d);
                    if gd.plausible(&self.sb) {
                        if ok == Some(false) && *i == 0 {
                            csum_bad += 1;
                        }
                        chosen = Some((*i, gd));
                        break;
                    }
                }
                match chosen {
                    Some((i, mut gd)) => {
                        gd.from_backup = i > 0;
                        self.groups[g as usize] = Some(gd);
                    }
                    None => {
                        lost += 1;
                        first_lost.get_or_insert(g);
                    }
                }
            }
        }
        if bad_primary > 0 {
            self.issue(
                Severity::Warning,
                format!("{bad_primary} block(s) of the primary group descriptor table are unreadable; backup copies used where readable (their free counts and flags may be stale)"),
            );
        }
        if csum_bad > 0 {
            self.csum_mismatch("group descriptor", format!("{csum_bad} descriptor(s)"));
        }
        if lost > 0 {
            self.issue(
                Severity::Error,
                format!(
                    "{lost} block group descriptor(s) unreadable in every copy (first: group {}); inodes of those groups cannot be read",
                    first_lost.unwrap_or(0)
                ),
            );
        }
    }

    /// Whether group `g`'s descriptor may be trusted for the uninit flags.
    fn flags_trusted(&self, g: &Group) -> bool {
        !g.from_backup
    }

    /// Inodes of group `g` worth looking at (the ones past `itable_unused`
    /// were never used).
    pub fn used_inodes(&self, gi: u64) -> u32 {
        let ipg = self.sb.inodes_per_group;
        match self.groups.get(gi as usize).cloned().flatten() {
            None => 0,
            Some(g) => {
                let lazy =
                    self.sb.ro_compat & (super::sb::RO_GDT_CSUM | super::sb::RO_METADATA_CSUM) != 0;
                if lazy && self.flags_trusted(&g) {
                    if g.flags & BG_INODE_UNINIT != 0 {
                        return 0;
                    }
                    ipg.saturating_sub(g.itable_unused)
                } else {
                    ipg
                }
            }
        }
    }

    /// Volume byte position of inode `ino`, and its table block.
    pub fn inode_pos(&self, ino: u32) -> Result<(u64, u64), String> {
        if ino == 0 || ino > self.sb.inodes_count {
            return Err(format!("inode {ino} is out of range"));
        }
        let ipg = self.sb.inodes_per_group as u64;
        let gi = (ino as u64 - 1) / ipg;
        let idx = (ino as u64 - 1) % ipg;
        let g = self
            .groups
            .get(gi as usize)
            .cloned()
            .flatten()
            .ok_or_else(|| format!("inode {ino}: descriptor of block group {gi} unreadable"))?;
        let pos = g.inode_table * self.bs + idx * self.sb.inode_size as u64;
        Ok((pos, pos / self.bs))
    }

    /// Read inode `ino` (checking its checksum when the volume has them).
    pub fn read_inode(&mut self, ino: u32) -> Result<Inode, String> {
        let (pos, blk) = self.inode_pos(ino)?;
        let b = self
            .read_cached(blk)
            .map_err(|e| format!("inode {ino} unreadable ({e})"))?;
        let o = (pos - blk * self.bs) as usize;
        let raw = &b[o..o + self.sb.inode_size as usize];
        let i = Inode::parse(ino, raw, pos, self.sb.ro_compat & RO_HUGE_FILE != 0);
        if self.sb.csum() && i.mode != 0 && i.checksum_ok(self.sb.checksum_seed) == Some(false) {
            self.csum_mismatch("inode", format!("inode {ino}"));
        }
        Ok(i)
    }

    /// The raw inode-table block `blk` (for scanning).
    pub fn table_block(&mut self, blk: u64) -> Result<Rc<Vec<u8>>, String> {
        self.read_cached(blk)
    }

    /// Forget cached blocks (after the overlay changed).
    pub fn clear_cache(&mut self) {
        self.cache.clear();
    }

    fn bitmap(&mut self, gi: u64, inode: bool) -> Option<Rc<Vec<u8>>> {
        let map = if inode {
            &self.ibitmaps
        } else {
            &self.bbitmaps
        };
        if let Some(b) = map.get(&gi) {
            return b.clone();
        }
        let g = self.groups.get(gi as usize).cloned().flatten();
        let r = g.and_then(|g| {
            let uninit = if inode {
                BG_INODE_UNINIT
            } else {
                BG_BLOCK_UNINIT
            };
            let lazy =
                self.sb.ro_compat & (super::sb::RO_GDT_CSUM | super::sb::RO_METADATA_CSUM) != 0;
            if lazy && g.flags & uninit != 0 && self.flags_trusted(&g) {
                // Never initialised: nothing in use (the group's own
                // metadata blocks are not file data, so it does not matter
                // for recovery that they are not marked).
                return Some(Rc::new(vec![0u8; self.bs as usize]));
            }
            let blk = if inode {
                g.inode_bitmap
            } else {
                g.block_bitmap
            };
            let b = self.read_block(blk).ok()?;
            if self.sb.csum() {
                let bits = if inode {
                    self.sb.inodes_per_group as u64
                } else {
                    (self.sb.blocks_per_group as u64) >> self.sb.cluster_shift()
                };
                let n = (bits / 8).min(b.len() as u64) as usize;
                let c = crc32c(self.sb.checksum_seed, &b[..n]);
                let stored = if inode {
                    g.inode_bitmap_csum
                } else {
                    g.block_bitmap_csum
                };
                let ok = if self.sb.desc_bytes() >= 64 {
                    c == stored
                } else {
                    c & 0xFFFF == stored
                };
                if !ok {
                    self.csum_mismatch(
                        if inode {
                            "inode bitmap"
                        } else {
                            "block bitmap"
                        },
                        format!("group {gi}"),
                    );
                }
            }
            Some(Rc::new(b))
        });
        let map = if inode {
            &mut self.ibitmaps
        } else {
            &mut self.bbitmaps
        };
        map.insert(gi, r.clone());
        r
    }

    /// Whether volume block `blk` is allocated now (`None`: bitmap unreadable).
    pub fn block_in_use(&mut self, blk: u64) -> Option<bool> {
        let fdb = self.sb.first_data_block as u64;
        if blk < fdb || blk >= self.sb.blocks_count {
            return None;
        }
        let bpg = self.sb.blocks_per_group as u64;
        let gi = (blk - fdb) / bpg;
        let bit = ((blk - fdb) % bpg) >> self.sb.cluster_shift();
        let b = self.bitmap(gi, false)?;
        b.get((bit / 8) as usize).map(|x| x & (1 << (bit % 8)) != 0)
    }

    /// Whether inode `ino` is marked in use (`None`: bitmap unreadable).
    pub fn inode_in_use(&mut self, ino: u32) -> Option<bool> {
        if ino == 0 || ino > self.sb.inodes_count {
            return None;
        }
        let ipg = self.sb.inodes_per_group as u64;
        let gi = (ino as u64 - 1) / ipg;
        let bit = (ino as u64 - 1) % ipg;
        let b = self.bitmap(gi, true)?;
        b.get((bit / 8) as usize).map(|x| x & (1 << (bit % 8)) != 0)
    }

    /// Read a tree block (extent node or indirect block) of a file.
    fn read_tree(&mut self, blk: u64, pick: Pick, kind: Tree) -> Result<Vec<u8>, String> {
        if pick == Pick::Live {
            return self.read_block(blk);
        }
        let score = |b: &[u8], n: u64| -> u64 {
            match kind {
                Tree::Extent(d) => ext_header(b)
                    .filter(|h| h.depth == d)
                    .map_or(0, |h| 1 + h.entries as u64),
                Tree::Indirect => (0..b.len() / 4)
                    .filter(|&i| {
                        let v = le32(b, 4 * i) as u64;
                        v != 0 && v < n
                    })
                    .count() as u64,
            }
        };
        let n = self.sb.blocks_count;
        let mut best: Option<(u64, Vec<u8>)> = None;
        let copies = self
            .journal
            .as_ref()
            .map(|j| j.copies_of(blk))
            .unwrap_or_default();
        for c in copies {
            if let Some(b) = self
                .journal
                .as_ref()
                .and_then(|j| j.read_copy(self.img, &c))
            {
                let s = score(&b, n);
                if best.as_ref().is_none_or(|(bs, _)| s > *bs) {
                    best = Some((s, b));
                }
            }
        }
        let cur = self.read_block(blk);
        if let Ok(b) = &cur {
            let s = score(b, n);
            if best.as_ref().is_none_or(|(bs, _)| s > *bs) {
                best = Some((s, b.clone()));
            }
        }
        match (best, cur) {
            (Some((_, b)), _) => Ok(b),
            (None, Err(e)) => Err(e),
            (None, Ok(b)) => Ok(b),
        }
    }

    /// Map the logical blocks of `ino`.
    pub fn map(&mut self, ino: &Inode, pick: Pick) -> Mapping {
        let mut m = Mapping::default();
        let nblocks = ino.size.div_ceil(self.bs).min(1 << 32);
        if ino.flags & FL_INLINE_DATA != 0 {
            let first = ino.size.min(60);
            if first > 0 {
                m.inline.push((0, ino.pos + 0x28, first));
            }
            if ino.size > 60 {
                match ino.inline_xattr() {
                    Some((o, len)) => {
                        let len = (len as u64).min(ino.size - 60);
                        m.inline.push((60, ino.pos + o as u64, len));
                        if 60 + len < ino.size {
                            m.gaps.push((
                                0,
                                nblocks,
                                "inline data shorter than the file size".into(),
                            ));
                        }
                    }
                    None => m
                        .gaps
                        .push((0, nblocks, "inline data attribute missing".into())),
                }
            }
            return m;
        }
        let root = ino.i_block().to_vec();
        let mut seen = HashSet::new();
        let mut budget = TREE_BUDGET;
        if ino.flags & FL_EXTENTS != 0 {
            self.walk_ext(
                ino,
                &root,
                None,
                0,
                1 << 32,
                pick,
                &mut m,
                &mut seen,
                &mut budget,
            );
        } else {
            let p = self.bs / 4;
            for i in 0..12u64 {
                let v = le32(&root, 4 * i as usize) as u64;
                if v != 0 && i < nblocks {
                    self.push_run(&mut m, i, 1, Some(v));
                }
            }
            let mut base = 12u64;
            for (level, slot) in [(1u32, 12usize), (2, 13), (3, 14)] {
                let span = p.saturating_pow(level);
                let v = le32(&root, 4 * slot) as u64;
                if v != 0 && base < nblocks {
                    self.walk_ind(
                        v,
                        level,
                        base,
                        nblocks,
                        pick,
                        &mut m,
                        &mut seen,
                        &mut budget,
                    );
                }
                base = base.saturating_add(span);
            }
        }
        m.runs.sort_by_key(|r| r.lblk);
        m
    }

    fn push_run(&self, m: &mut Mapping, lblk: u64, len: u64, phys: Option<u64>) {
        if m.runs.len() >= MAX_RUNS {
            if m.notes.len() < 8 {
                m.notes
                    .push("too many extents; the rest of the map was not read".into());
            }
            return;
        }
        if let Some(p) = phys {
            if p.saturating_add(len) > self.sb.blocks_count || p < self.sb.first_data_block as u64 {
                m.gaps.push((
                    lblk,
                    lblk + len,
                    format!("blocks {p}+{len} lie outside the file system"),
                ));
                return;
            }
        }
        if let Some(last) = m.runs.last_mut() {
            if last.lblk + last.len == lblk {
                match (last.phys, phys) {
                    (Some(a), Some(b)) if a + last.len == b => {
                        last.len += len;
                        return;
                    }
                    (None, None) => {
                        last.len += len;
                        return;
                    }
                    _ => {}
                }
            }
        }
        m.runs.push(Run { lblk, len, phys });
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_ext(
        &mut self,
        ino: &Inode,
        node: &[u8],
        depth: Option<u16>,
        lo: u64,
        hi: u64,
        pick: Pick,
        m: &mut Mapping,
        seen: &mut HashSet<u64>,
        budget: &mut u32,
    ) {
        let Some(h) = ext_header(node).filter(|h| depth.is_none_or(|d| d == h.depth)) else {
            m.gaps.push((lo, hi, "invalid extent tree node".into()));
            return;
        };
        if h.depth == 0 {
            for i in 0..h.entries as usize {
                let (l, len, p, un) = ext_leaf(node, i);
                if len == 0 {
                    continue;
                }
                self.push_run(m, l, len, (!un).then_some(p));
            }
            return;
        }
        for i in 0..h.entries as usize {
            let (l, child) = ext_index(node, i);
            let next = if i + 1 < h.entries as usize {
                ext_index(node, i + 1).0
            } else {
                hi
            };
            if child >= self.sb.blocks_count || child == 0 {
                m.gaps.push((
                    l,
                    next,
                    format!("extent index points outside the volume (block {child})"),
                ));
                continue;
            }
            if !seen.insert(child) || *budget == 0 {
                m.gaps
                    .push((l, next, "extent tree loops or is too large".into()));
                continue;
            }
            *budget -= 1;
            m.meta.push(child);
            match self.read_tree(child, pick, Tree::Extent(h.depth - 1)) {
                Ok(b) => {
                    if pick == Pick::Live && self.sb.csum() {
                        if let Some(ch) = ext_header(&b) {
                            let t = 12 + 12 * ch.max as usize;
                            if t + 4 <= b.len()
                                && crc32c(ino.csum_seed(self.sb.checksum_seed), &b[..t])
                                    != le32(&b, t)
                            {
                                self.csum_mismatch(
                                    "extent block",
                                    format!("block {child} (inode {})", ino.ino),
                                );
                            }
                        }
                    }
                    self.walk_ext(ino, &b, Some(h.depth - 1), l, next, pick, m, seen, budget);
                }
                Err(e) => m
                    .gaps
                    .push((l, next, format!("extent tree block unreadable: {e}"))),
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_ind(
        &mut self,
        blk: u64,
        level: u32,
        base: u64,
        nblocks: u64,
        pick: Pick,
        m: &mut Mapping,
        seen: &mut HashSet<u64>,
        budget: &mut u32,
    ) {
        let p = self.bs / 4;
        let span = p.saturating_pow(level);
        let end = base.saturating_add(span).min(nblocks);
        if blk >= self.sb.blocks_count {
            m.gaps.push((
                base,
                end,
                format!("indirect block {blk} lies outside the volume"),
            ));
            return;
        }
        if !seen.insert(blk) || *budget == 0 {
            m.gaps
                .push((base, end, "block map loops or is too large".into()));
            return;
        }
        *budget -= 1;
        m.meta.push(blk);
        let b = match self.read_tree(blk, pick, Tree::Indirect) {
            Ok(b) => b,
            Err(e) => {
                m.gaps
                    .push((base, end, format!("indirect block unreadable: {e}")));
                return;
            }
        };
        let child_span = p.saturating_pow(level - 1);
        for i in 0..p {
            let lb = base.saturating_add(i.saturating_mul(child_span));
            if lb >= nblocks {
                break;
            }
            let v = le32(&b, (4 * i) as usize) as u64;
            if v == 0 {
                continue;
            }
            if level == 1 {
                self.push_run(m, lb, 1, Some(v));
            } else {
                self.walk_ind(v, level - 1, lb, nblocks, pick, m, seen, budget);
            }
        }
    }
}
