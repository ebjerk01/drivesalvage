// SPDX-License-Identifier: GPL-3.0-or-later
//! APFS B-tree nodes: the table of contents (fixed `kvoff_t` or variable
//! `kvloc_t` entries), keys growing from the start of the key area and
//! values from the end of the node (before `btree_info_t` in a root).
//!
//! Provenance: "Apple File System Reference" (2020-06-22), chapter
//! "B-Trees" (btree_node_phys_t, btree_info_t, kvloc_t, kvoff_t, node and
//! tree flags).

use super::obj::{le16, le32};

pub(crate) const HDR: usize = 56;
const INFO: usize = 40;
pub(crate) const NODE_ROOT: u16 = 0x1;
pub(crate) const NODE_LEAF: u16 = 0x2;
const NODE_FIXED: u16 = 0x4;

/// A parsed node: its entries copied out.
#[derive(Debug, Clone)]
pub(crate) struct Node {
    pub flags: u16,
    /// Fixed key and value sizes (from the root's `btree_info_t`).
    pub fixed: Option<(usize, usize)>,
    pub kv: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Node {
    pub(crate) fn leaf(&self) -> bool {
        self.flags & NODE_LEAF != 0
    }
}

/// Parse node `b`. `fixed` gives the tree's fixed key and value sizes when
/// the node is not the root (the root carries them itself).
pub(crate) fn parse(b: &[u8], fixed: Option<(usize, usize)>) -> Result<Node, String> {
    let n = b.len();
    if n < HDR + INFO {
        return Err("B-tree node too small".into());
    }
    let flags = le16(b, 32);
    let level = le16(b, 34);
    let nkeys = le32(b, 36) as usize;
    let (toff, tlen) = (le16(b, 40) as usize, le16(b, 42) as usize);
    let root = flags & NODE_ROOT != 0;
    let leaf = flags & NODE_LEAF != 0;
    if leaf != (level == 0) || level > 32 {
        return Err(format!(
            "B-tree node flags 0x{flags:x} do not match level {level}"
        ));
    }
    let fixed = if root {
        let i = n - INFO;
        let (ks, vs) = (le32(b, i + 8) as usize, le32(b, i + 12) as usize);
        (ks > 0 && vs > 0).then_some((ks, vs))
    } else {
        fixed
    };
    let toc = HDR + toff;
    let kstart = toc + tlen;
    let vend = if root { n - INFO } else { n };
    if kstart > vend {
        return Err("B-tree table of contents runs past the node".into());
    }
    let is_fixed = flags & NODE_FIXED != 0;
    let esz = if is_fixed { 4 } else { 8 };
    if nkeys.saturating_mul(esz) > tlen {
        return Err(format!(
            "B-tree node: {nkeys} keys do not fit its table of contents"
        ));
    }
    let mut kv = Vec::with_capacity(nkeys);
    for i in 0..nkeys {
        let e = toc + esz * i;
        let (ko, kl, vo, vl) = if is_fixed {
            let Some((ks, vs)) = fixed else {
                return Err("fixed-size B-tree node without known sizes".into());
            };
            (
                le16(b, e) as usize,
                ks,
                le16(b, e + 2) as usize,
                if leaf { vs } else { 8 },
            )
        } else {
            (
                le16(b, e) as usize,
                le16(b, e + 2) as usize,
                le16(b, e + 4) as usize,
                le16(b, e + 6) as usize,
            )
        };
        let k0 = kstart + ko;
        if k0 + kl > vend {
            return Err(format!("B-tree key {i} runs past the key area"));
        }
        let val = if vo == 0xffff {
            Vec::new() // a ghost: key without value
        } else {
            if vo > vend || vo < vl || vend - vo < kstart {
                return Err(format!("B-tree value {i} is outside the value area"));
            }
            b[vend - vo..vend - vo + vl].to_vec()
        };
        kv.push((b[k0..k0 + kl].to_vec(), val));
    }
    Ok(Node { flags, fixed, kv })
}
