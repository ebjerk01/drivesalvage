// SPDX-License-Identifier: GPL-3.0-or-later
//! HFS / HFS Plus B-trees (catalog and extents overflow files): reading nodes
//! through a fork's extents, the header node, and collecting every leaf node
//! by index descent and by the leaf chain, with damage bookkeeping.
//!
//! Provenance: original code, written from Apple Technical Note TN1150 "HFS
//! Plus Volume Format" (2004), "B-Trees": node descriptor (`fLink`, `bLink`,
//! `kind`, `height`, `numRecords`), record offsets at the end of the node,
//! header record (`treeDepth`, `rootNode`, `firstLeafNode`, `lastLeafNode`,
//! `nodeSize`, `totalNodes`, ...), map records and index records; and Inside
//! Macintosh: Files, chapter 2, "B*-Trees" (the HFS layout, 512-byte nodes).
//! No implementation source code was read.
//!
//! The leaves are found two ways, so one unreadable node loses as little as
//! possible: depth-first from the root through the index nodes, and along the
//! leaf chain from `firstLeafNode`. Every unreadable node is remembered with
//! the parent-ID range of the catalog keys it may have held (from the index
//! records around it). When anything was missed, the nodes that neither way
//! reached and that the map record marks as in use are read and their leaves
//! taken as well (`scanned`).

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};

use super::be16;
use super::volume::Vol;
use crate::bytes::{be32, slice};
use crate::image::{DiscImage, SECTOR};
use crate::report::Extent;

/// Most nodes visited in one tree.
pub const MAX_NODES: u32 = 1 << 20;
/// Deepest tree followed.
const MAX_DEPTH: u8 = 32;
/// Node kinds (TN1150 `kBTLeafNode` .. `kBTMapNode`).
pub const LEAF: i8 = -1;
const INDEX: i8 = 0;
const HEADER: i8 = 1;

/// A fork mapped to the disc: runs of `(fork offset, disc offset, bytes)`.
#[derive(Debug, Clone, Default)]
pub struct Fork {
    runs: Vec<(u64, u64, u64)>,
    /// Bytes the runs cover.
    pub size: u64,
}

impl Fork {
    /// The fork from its extents, clipped to `logical` bytes.
    pub fn new(vol: &Vol, extents: &[(u32, u32)], logical: u64) -> Self {
        let mut f = Fork::default();
        for &(start, count) in extents {
            if count == 0 || f.size >= logical {
                continue;
            }
            let len = (u64::from(count) * vol.block_size).min(logical - f.size);
            f.runs.push((f.size, vol.block_pos(u64::from(start)), len));
            f.size += len;
        }
        f
    }

    /// The fork's bytes as file extents.
    pub fn extents(&self) -> Vec<Extent> {
        self.runs
            .iter()
            .map(|&(o, d, l)| Extent::data(o, d, l))
            .collect()
    }

    /// The runs `(disc offset, bytes)`.
    pub fn disc_runs(&self) -> Vec<(u64, u64)> {
        self.runs.iter().map(|&(_, d, l)| (d, l)).collect()
    }

    /// Disc position of fork byte `off`.
    pub fn disc_of(&self, off: u64) -> Option<u64> {
        self.runs
            .iter()
            .find(|r| off >= r.0 && off < r.0 + r.2)
            .map(|r| r.1 + (off - r.0))
    }

    /// Read fork bytes `[off, off + len)` (only rescued bytes).
    pub fn read<R: Read + Seek>(
        &self,
        img: &mut DiscImage<R>,
        off: u64,
        len: u64,
    ) -> Result<Vec<u8>, NodeError> {
        let end = off
            .checked_add(len)
            .filter(|&e| e <= self.size)
            .ok_or_else(|| {
                NodeError::invalid(format!(
                    "bytes {off}..{} lie past the end of the {}-byte file",
                    off.saturating_add(len),
                    self.size
                ))
            })?;
        let mut out = Vec::with_capacity(len as usize);
        let mut p = off;
        while p < end {
            let r = self
                .runs
                .iter()
                .find(|r| p >= r.0 && p < r.0 + r.2)
                .ok_or_else(|| NodeError::invalid("fork has a gap"))?;
            let n = (r.0 + r.2 - p).min(end - p);
            let d = r.1 + (p - r.0);
            let b = img.read_meta(d, n).map_err(|e| NodeError {
                sector: Some(d / SECTOR),
                unreadable: true,
                msg: e.to_string(),
            })?;
            out.extend_from_slice(&b);
            p += n;
        }
        Ok(out)
    }
}

/// Why a node could not be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeError {
    /// Disc sector concerned.
    pub sector: Option<u64>,
    /// The bytes were not rescued (else they are invalid).
    pub unreadable: bool,
    /// What happened.
    pub msg: String,
}

impl NodeError {
    fn invalid(msg: impl Into<String>) -> Self {
        NodeError {
            sector: None,
            unreadable: false,
            msg: msg.into(),
        }
    }
}

/// A node's descriptor and record boundaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeView {
    /// Next node of the same level.
    pub flink: u32,
    /// Previous node of the same level.
    pub blink: u32,
    /// Kind (-1 leaf, 0 index, 1 header, 2 map).
    pub kind: i8,
    /// Level (1 for leaves).
    pub height: u8,
    /// Records as `[start, end)` byte ranges of the node.
    pub records: Vec<(usize, usize)>,
}

/// Parse a node: the descriptor and the record offset table, which must be
/// strictly increasing and inside the node.
pub fn parse_node(b: &[u8]) -> Option<NodeView> {
    let ns = b.len();
    let n = usize::from(be16(b, 10)?);
    // The offset table (n + 1 entries) and 14-byte descriptor must fit.
    if n == 0 || 14 + 2 * (n + 1) > ns {
        return None;
    }
    let off = |i: usize| be16(b, ns - 2 - 2 * i).map(usize::from);
    let mut records = Vec::with_capacity(n);
    let mut prev = off(0)?;
    if prev != 14 {
        return None;
    }
    let table = ns - 2 * (n + 1);
    for i in 1..=n {
        let o = off(i)?;
        if o <= prev || o > table {
            return None;
        }
        records.push((prev, o));
        prev = o;
    }
    Some(NodeView {
        flink: be32(b, 0)?,
        blink: be32(b, 4)?,
        kind: *b.get(8)? as i8,
        height: *b.get(9)?,
        records,
    })
}

/// The B-tree header record (TN1150 `BTHeaderRec`; the same first fields in HFS).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// Levels.
    pub depth: u16,
    /// Root node (0: the tree is empty).
    pub root: u32,
    /// Leaf records.
    pub leaf_records: u32,
    /// First leaf node.
    pub first_leaf: u32,
    /// Last leaf node.
    pub last_leaf: u32,
    /// Bytes per node.
    pub node_size: u32,
    /// Largest key.
    pub max_key_len: u16,
    /// Nodes in the file.
    pub total_nodes: u32,
    /// Free nodes.
    pub free_nodes: u32,
    /// Key comparison (HFSX catalog: 0xCF case folding, 0xBC binary).
    pub compare: u8,
    /// Attributes (`kBTBigKeysMask` 2, `kBTVariableIndexKeysMask` 4).
    pub attributes: u32,
}

/// The tree's header node: header record and node-use bitmap.
#[derive(Debug, Clone)]
pub struct Tree {
    /// Header record.
    pub hdr: Header,
    /// Map record of the header node (bit set: node in use).
    pub map: Vec<u8>,
}

impl Tree {
    /// Whether node `n` is in use: `None` when the header node's map does not
    /// cover it (further map nodes are not read).
    fn in_use(&self, n: u32) -> Option<bool> {
        let byte = self.map.get((n / 8) as usize)?;
        Some(byte & (0x80 >> (n % 8)) != 0)
    }
}

/// Read and check the header node (node 0) of the B-tree in `fork`. HFS trees
/// (`hfs`) must have 512-byte nodes.
pub fn open<R: Read + Seek>(
    img: &mut DiscImage<R>,
    fork: &Fork,
    hfs: bool,
) -> Result<Tree, NodeError> {
    let head = fork.read(img, 0, 512.min(fork.size))?;
    let ns = u32::from(be16(&head, 32).ok_or_else(|| NodeError::invalid("file too short"))?);
    if !ns.is_power_of_two() || !(512..=32768).contains(&ns) || (hfs && ns != 512) {
        return Err(NodeError::invalid(format!(
            "header node gives an invalid node size {ns}"
        )));
    }
    let buf = fork.read(img, 0, u64::from(ns))?;
    let v = parse_node(&buf).ok_or_else(|| NodeError::invalid("header node is malformed"))?;
    if v.kind != HEADER || v.records.len() < 3 {
        return Err(NodeError::invalid(format!(
            "node 0 is not a header node (kind {})",
            v.kind
        )));
    }
    let (s, e) = v.records[0];
    let r = slice(&buf, s, e - s).filter(|r| r.len() >= 42);
    let r = r.ok_or_else(|| NodeError::invalid("header record too short"))?;
    let g = |o| be32(r, o).unwrap_or(0);
    let hdr = Header {
        depth: be16(r, 0).unwrap_or(0),
        root: g(2),
        leaf_records: g(6),
        first_leaf: g(10),
        last_leaf: g(14),
        node_size: ns,
        max_key_len: be16(r, 20).unwrap_or(0),
        total_nodes: g(22),
        free_nodes: g(26),
        compare: r.get(37).copied().unwrap_or(0),
        attributes: g(38),
    };
    let fits = fork.size / u64::from(ns);
    if u64::from(hdr.total_nodes) > fits || hdr.total_nodes == 0 {
        return Err(NodeError::invalid(format!(
            "header says {} nodes, the file holds {fits}",
            hdr.total_nodes
        )));
    }
    if hdr.root >= hdr.total_nodes
        || hdr.first_leaf >= hdr.total_nodes
        || hdr.last_leaf >= hdr.total_nodes
        || (hdr.root == 0) != (hdr.depth == 0)
    {
        return Err(NodeError::invalid(format!(
            "header record is inconsistent (root {}, depth {}, leaves {}..{}, {} nodes)",
            hdr.root, hdr.depth, hdr.first_leaf, hdr.last_leaf, hdr.total_nodes
        )));
    }
    let (ms, me) = v.records[2];
    let map = buf[ms..me].to_vec();
    Ok(Tree { hdr, map })
}

/// A node that could not be used, and the parent IDs of the keys it may have
/// held (`lo ..= hi`; `None`: unbounded).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadNode {
    /// Node number.
    pub node: u32,
    /// Why.
    pub err: NodeError,
    /// A leaf (else an index node or unknown).
    pub leaf: bool,
    /// Lowest parent ID.
    pub lo: Option<u32>,
    /// Highest parent ID.
    pub hi: Option<u32>,
}

/// Outcome of [`walk`].
#[derive(Debug, Clone, Default)]
pub struct Walk {
    /// Nodes that could not be used.
    pub bad: Vec<BadNode>,
    /// The leaf chain ran from `firstLeafNode` to `lastLeafNode` without a
    /// broken link.
    pub chain_ok: bool,
    /// Leaves read.
    pub leaves: u32,
    /// Leaves found only by reading the unreached in-use nodes.
    pub scanned: u32,
    /// The node limit was hit.
    pub truncated: bool,
    /// Problems that lost nothing (a cycle, a link to a non-leaf, ...).
    pub notes: Vec<String>,
}

/// A node to visit: number, expected height, key parent-ID bounds.
type Pending = (u32, u8, Option<u32>, Option<u32>);

/// Parent ID of a catalog key record (both formats keep it at byte 2).
fn key_parent(rec: &[u8]) -> Option<u32> {
    be32(rec, 2)
}

/// Receives each leaf: node number, bytes, parsed view, found by scanning.
pub type LeafFn<'a> = dyn FnMut(u32, &[u8], &NodeView, bool) + 'a;

/// Every leaf node of the tree, each passed once to `leaf(node, bytes, view,
/// scanned)`.
pub fn walk<R: Read + Seek>(
    img: &mut DiscImage<R>,
    fork: &Fork,
    t: &Tree,
    leaf: &mut LeafFn<'_>,
) -> Walk {
    let h = &t.hdr;
    let ns = u64::from(h.node_size);
    let mut w = Walk::default();
    let mut visited: HashSet<u32> = HashSet::new();
    let mut flinks: HashMap<u32, u32> = HashMap::new();
    let mut bad_nodes: HashSet<u32> = HashSet::new();
    let total = h.total_nodes.min(MAX_NODES);
    let read = |img: &mut DiscImage<R>, n: u32| -> Result<(Vec<u8>, NodeView), NodeError> {
        let b = fork.read(img, u64::from(n) * ns, ns)?;
        let v = parse_node(&b).ok_or_else(|| NodeError {
            sector: fork.disc_of(u64::from(n) * ns).map(|d| d / SECTOR),
            unreadable: false,
            msg: "node is malformed (record offsets)".into(),
        })?;
        Ok((b, v))
    };

    // Depth-first through the index.
    if h.root != 0 {
        let mut stack: Vec<Pending> = vec![(h.root, h.depth.min(255) as u8, None, None)];
        while let Some((n, height, lo, hi)) = stack.pop() {
            if n == 0 || n >= total || !visited.insert(n) {
                if n != 0 {
                    w.notes
                        .push(format!("index points to node {n} twice or out of range"));
                }
                continue;
            }
            if visited.len() as u32 >= MAX_NODES {
                w.truncated = true;
                break;
            }
            let (b, v) = match read(img, n) {
                Ok(x) => x,
                Err(err) => {
                    bad_nodes.insert(n);
                    w.bad.push(BadNode {
                        node: n,
                        err,
                        leaf: height == 1,
                        lo,
                        hi,
                    });
                    continue;
                }
            };
            if v.kind == LEAF {
                flinks.insert(n, v.flink);
                w.leaves += 1;
                leaf(n, &b, &v, false);
            } else if v.kind == INDEX && (2..=MAX_DEPTH).contains(&v.height) {
                let height = v.height;
                let mut kids = Vec::with_capacity(v.records.len());
                for (i, &(s, e)) in v.records.iter().enumerate() {
                    let rec = &b[s..e];
                    let Some(child) = rec.len().checked_sub(4).and_then(|o| be32(rec, o)) else {
                        continue;
                    };
                    let klo = key_parent(rec);
                    let khi = v
                        .records
                        .get(i + 1)
                        .and_then(|&(s2, e2)| key_parent(&b[s2..e2]))
                        .or(hi);
                    kids.push((child, height - 1, klo.or(lo), khi));
                }
                stack.extend(kids.into_iter().rev());
            } else {
                bad_nodes.insert(n);
                w.bad.push(BadNode {
                    node: n,
                    err: NodeError {
                        sector: fork.disc_of(u64::from(n) * ns).map(|d| d / SECTOR),
                        unreadable: false,
                        msg: format!(
                            "expected a node of height {height}, found kind {} height {}",
                            v.kind, v.height
                        ),
                    },
                    leaf: height == 1,
                    lo,
                    hi,
                });
            }
        }
    }

    // The leaf chain.
    w.chain_ok = h.root == 0;
    let mut n = h.first_leaf;
    let mut steps = 0u32;
    let mut chain_seen: HashSet<u32> = HashSet::new();
    while n != 0 && h.root != 0 {
        steps += 1;
        if steps > total || !chain_seen.insert(n) || n >= total {
            w.notes
                .push(format!("leaf chain loops or leaves the file at node {n}"));
            break;
        }
        if let Some(&f) = flinks.get(&n) {
            if n == h.last_leaf {
                w.chain_ok = f == 0;
                break;
            }
            n = f;
            continue;
        }
        if bad_nodes.contains(&n) {
            break;
        }
        visited.insert(n);
        match read(img, n) {
            Ok((b, v)) if v.kind == LEAF => {
                flinks.insert(n, v.flink);
                w.leaves += 1;
                leaf(n, &b, &v, false);
                if n == h.last_leaf {
                    w.chain_ok = v.flink == 0;
                    break;
                }
                n = v.flink;
            }
            Ok((_, v)) => {
                w.notes
                    .push(format!("leaf chain reaches node {n} of kind {}", v.kind));
                break;
            }
            Err(err) => {
                bad_nodes.insert(n);
                w.bad.push(BadNode {
                    node: n,
                    err,
                    leaf: true,
                    lo: None,
                    hi: None,
                });
                break;
            }
        }
    }

    // Anything missed: read the in-use nodes neither way reached.
    if !w.bad.is_empty() || !w.chain_ok {
        for n in 1..total {
            if visited.contains(&n) || t.in_use(n) == Some(false) {
                continue;
            }
            let Ok((b, v)) = read(img, n) else { continue };
            if v.kind == LEAF && v.height == 1 {
                w.scanned += 1;
                leaf(n, &b, &v, true);
            }
        }
    }
    w
}
