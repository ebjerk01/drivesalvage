// SPDX-License-Identifier: GPL-3.0-or-later
//! APFS: a read-only, damage-aware reader for Apple File System containers.
//!
//! [`analyze`] picks the newest valid container superblock (block 0 or the
//! checkpoint descriptor area), loads the container object map, then for
//! every volume its superblock, its object map and its file-system tree,
//! and lists the files: data extents (or the file extent tree of a sealed
//! volume), sparse files, symlinks, hard links. With one volume its files
//! are at the root; with several, each volume is a top folder named after
//! it. Every object's Fletcher-64 checksum is verified; when the newest
//! checkpoint's structures are unreadable, older checkpoints are tried.
//! Files no readable directory names are listed under
//! `/lost+found-recovered/#ID`.
//!
//! Not read: encrypted volumes (FileVault; detected and reported, never
//! decrypted), files compressed by macOS (`decmpfs`; listed as unknown),
//! Fusion containers' second device. See `docs/diskfs/apfs.md`.
//!
//! Provenance: written from Apple's "Apple File System Reference"
//! (2020-06-22). Tested against containers made by apfsprogs 0.2.1
//! (`mkapfs`, `apfsck` as black boxes) and with libfsapfs' `fsapfsinfo` as
//! a black-box second reader. No APFS implementation (apfs-fuse,
//! linux-apfs, apfsprogs or libfsapfs sources) was read.

mod btree;
mod fs;
mod obj;

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};

use drivesalvage_discfs::{DiscImage, Issue, Severity, Summary};

use crate::{empty_report, FsKind, FsOptions, FsReport};

use btree::Node;
use obj::{le32, le64, obj_type, Nx, Vsb};

pub use fs::LOST_DIR;

const OMAP_VAL_DELETED: u32 = 0x1;
pub(crate) const OMAP_VAL_ENCRYPTED: u32 = 0x4;
/// Most tree nodes followed in one tree.
const MAX_NODES: usize = 20_000_000;

/// Whether byte 0 of `img` holds an APFS container superblock (or, when
/// block 0 is unreadable, one of the first blocks of the descriptor area).
pub fn probe<R: Read + Seek>(img: &mut DiscImage<R>) -> bool {
    for pos in (0..=8u64).map(|k| k * 4096) {
        if let Ok(b) = img.read_meta(pos, 4096) {
            if &b[32..36] == b"NXSB" {
                let bs = le32(&b, 36) as u64;
                if (4096..=65536).contains(&bs) && bs.is_power_of_two() {
                    if let Ok(full) = img.read_meta(pos, bs) {
                        if Nx::parse(&full).is_some() {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

/// Reads objects of one container.
pub(crate) struct Ctx<'a, R> {
    pub img: &'a mut DiscImage<R>,
    pub bs: u64,
    pub blocks: u64,
    pub issues: Vec<Issue>,
}

/// An object map: oid -> every (xid, flags, paddr) mapping.
#[derive(Debug, Default)]
pub(crate) struct Omap {
    map: HashMap<u64, Vec<(u64, u32, u64)>>,
    pub bad_nodes: u64,
}

impl Omap {
    /// The newest mapping of `oid` at or before `xid`.
    pub(crate) fn lookup(&self, oid: u64, xid: u64) -> Option<(u64, u32)> {
        let v = self.map.get(&oid)?;
        v.iter()
            .filter(|m| m.0 <= xid)
            .max_by_key(|m| m.0)
            .filter(|m| m.1 & OMAP_VAL_DELETED == 0)
            .map(|m| (m.2, m.1))
    }

    /// Every mapping of `oid` at or before `xid`, newest first.
    pub(crate) fn all(&self, oid: u64, xid: u64) -> Vec<(u64, u32)> {
        let mut v: Vec<_> = self
            .map
            .get(&oid)
            .map(|v| {
                v.iter()
                    .filter(|m| m.0 <= xid && m.1 & OMAP_VAL_DELETED == 0)
                    .copied()
                    .collect()
            })
            .unwrap_or_default();
        v.sort_by_key(|m| std::cmp::Reverse(m.0));
        v.into_iter().map(|m| (m.2, m.1)).collect()
    }
}

/// How a tree walk went.
#[derive(Debug, Default)]
pub(crate) struct TreeStats {
    pub nodes: u64,
    pub bad: Vec<(u64, String)>,
    pub encrypted: bool,
}

impl<'a, R: Read + Seek> Ctx<'a, R> {
    pub(crate) fn issue(&mut self, sev: Severity, msg: impl Into<String>) {
        self.issues.push(Issue::new(sev, "apfs", None, msg));
    }

    /// Read block `paddr` and check its checksum.
    pub(crate) fn object(&mut self, paddr: u64) -> Result<Vec<u8>, String> {
        let pos = paddr
            .checked_mul(self.bs)
            .filter(|_| paddr != 0 && paddr < self.blocks);
        let Some(pos) = pos else {
            return Err(format!("block {paddr} is outside the container"));
        };
        let b = self
            .img
            .read_meta(pos, self.bs)
            .map_err(|e| e.to_string())?;
        if !obj::cksum_ok(&b) {
            return Err(format!("block {paddr}: checksum mismatch"));
        }
        Ok(b)
    }

    fn node(&mut self, paddr: u64, fixed: Option<(usize, usize)>) -> Result<Node, String> {
        let b = self.object(paddr)?;
        if !matches!(obj_type(&b), obj::TYPE_BTREE | obj::TYPE_BTREE_NODE) {
            return Err(format!("block {paddr} is not a B-tree node"));
        }
        btree::parse(&b, fixed)
    }

    /// Visit every leaf record of the tree rooted at `root` (a physical
    /// address, or with `virt` a virtual oid resolved through an object
    /// map at a transaction).
    pub(crate) fn walk(
        &mut self,
        root: u64,
        virt: Option<(&Omap, u64)>,
        visit: &mut dyn FnMut(&[u8], &[u8]),
    ) -> TreeStats {
        let mut st = TreeStats::default();
        let resolve = |oid: u64, st: &mut TreeStats| -> Option<u64> {
            match virt {
                None => Some(oid),
                Some((om, xid)) => match om.lookup(oid, xid) {
                    Some((p, f)) => {
                        if f & OMAP_VAL_ENCRYPTED != 0 {
                            st.encrypted = true;
                            return None;
                        }
                        Some(p)
                    }
                    None => {
                        st.bad.push((oid, "not in the object map".into()));
                        None
                    }
                },
            }
        };
        let Some(rp) = resolve(root, &mut st) else {
            return st;
        };
        let mut seen = HashSet::new();
        // (physical block, fixed key/value sizes, depth)
        type Pending = (u64, Option<(usize, usize)>, u32);
        let mut stack: Vec<Pending> = vec![(rp, None, 0)];
        while let Some((p, fixed, depth)) = stack.pop() {
            if !seen.insert(p) || seen.len() > MAX_NODES || depth > 40 {
                continue;
            }
            st.nodes += 1;
            let n = match self.node(p, fixed) {
                Ok(n) => n,
                Err(e) => {
                    st.bad.push((p, e));
                    continue;
                }
            };
            if n.leaf() {
                for (k, v) in &n.kv {
                    visit(k, v);
                }
                continue;
            }
            // Children in reverse so the leftmost is visited first.
            for (_, v) in n.kv.iter().rev() {
                if v.len() < 8 {
                    continue;
                }
                if let Some(c) = resolve(le64(v, 0), &mut st) {
                    stack.push((c, n.fixed, depth + 1));
                }
            }
        }
        st
    }

    /// Load the object map whose `omap_phys_t` is at `paddr`.
    pub(crate) fn omap(&mut self, paddr: u64) -> Result<Omap, String> {
        let b = self.object(paddr)?;
        if obj_type(&b) != obj::TYPE_OMAP {
            return Err(format!("block {paddr} is not an object map"));
        }
        let tree = le64(&b, 48);
        let mut om = Omap::default();
        let mut count = 0usize;
        let st = self.walk(tree, None, &mut |k, v| {
            if k.len() >= 16 && v.len() >= 16 && count < 50_000_000 {
                count += 1;
                om.map
                    .entry(le64(k, 0))
                    .or_default()
                    .push((le64(k, 8), le32(v, 0), le64(v, 8)));
            }
        });
        om.bad_nodes = st.bad.len() as u64;
        if st.nodes == st.bad.len() as u64 {
            return Err(st
                .bad
                .first()
                .map(|b| b.1.clone())
                .unwrap_or_else(|| "empty object map".into()));
        }
        Ok(om)
    }
}

/// Container superblocks, newest first: block 0 and the descriptor area.
fn superblocks<R: Read + Seek>(img: &mut DiscImage<R>) -> Vec<(Nx, u64)> {
    let mut out: Vec<(Nx, u64)> = Vec::new();
    let mut bs = 4096u64;
    let mut base = None;
    for pos in (0..=8u64).map(|k| k * 4096) {
        if let Ok(b) = img.read_meta(pos, 4096) {
            if &b[32..36] == b"NXSB" {
                bs = le32(&b, 36) as u64;
                if let Some(nx) = img.read_meta(pos, bs).ok().and_then(|b| Nx::parse(&b)) {
                    base = Some((nx.desc_base, nx.desc_blocks));
                    if pos == 0 {
                        out.push((nx, 0));
                    }
                    break;
                }
            }
        }
    }
    // The descriptor area (contiguous; a tree-shaped one is not read).
    let (db, n) = base.unwrap_or((1, 8));
    if n & 0x8000_0000 == 0 {
        for i in 0..(n as u64).min(4096) {
            let Some(pos) = db.checked_add(i).and_then(|x| x.checked_mul(bs)) else {
                break;
            };
            if let Some(nx) = img.read_meta(pos, bs).ok().and_then(|b| Nx::parse(&b)) {
                out.push((nx, db + i));
            }
        }
    }
    out.sort_by_key(|(nx, at)| (std::cmp::Reverse(nx.xid), *at));
    out.dedup_by_key(|(nx, _)| nx.xid);
    out
}

fn uuid_text(u: &[u8; 16]) -> String {
    let h: String = u.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// Read the container.
pub fn analyze<R: Read + Seek>(img: &mut DiscImage<R>, opts: FsOptions) -> FsReport {
    let sbs = superblocks(img);
    let Some((newest, _)) = sbs.first().cloned() else {
        return empty_report(
            FsKind::Apfs,
            vec![Issue::new(
                Severity::Error,
                "apfs",
                None,
                "no valid APFS container superblock",
            )],
        );
    };
    let mut ctx = Ctx {
        img,
        bs: newest.block_size,
        blocks: newest.block_count,
        issues: Vec::new(),
    };
    let mut rep = empty_report(FsKind::Apfs, Vec::new());
    rep.id = Some(uuid_text(&newest.uuid));
    rep.size_bytes = newest.block_size * newest.block_count;
    rep.cluster_bytes = newest.block_size;
    // The newest checkpoint whose container object map loads.
    let mut chosen = None;
    for (i, (nx, at)) in sbs.iter().enumerate() {
        match ctx.omap(nx.omap_oid) {
            Ok(om) => {
                if i > 0 {
                    ctx.issue(
                        Severity::Warning,
                        format!("the newest checkpoint is damaged; using an older one (transaction {}, block {at})", nx.xid),
                    );
                }
                chosen = Some((nx.clone(), om, i));
                break;
            }
            Err(e) => ctx.issue(
                Severity::Warning,
                format!(
                    "checkpoint {}: container object map unreadable ({e})",
                    nx.xid
                ),
            ),
        }
    }
    let Some((nx, com, _)) = chosen else {
        ctx.issue(
            Severity::Error,
            "no checkpoint has a readable container object map; files cannot be listed",
        );
        rep.issues = std::mem::take(&mut ctx.issues);
        return rep;
    };
    let d = &mut rep.details;
    d.insert("block_size".into(), nx.block_size.to_string());
    d.insert("blocks".into(), nx.block_count.to_string());
    d.insert("transaction".into(), nx.xid.to_string());
    d.insert("checkpoints_found".into(), sbs.len().to_string());
    if nx.incompat & 0x100 != 0 {
        d.insert("fusion".into(), "yes (only this device is read)".into());
    }
    if com.bad_nodes > 0 {
        ctx.issue(
            Severity::Warning,
            format!("{} container object map node(s) unreadable", com.bad_nodes),
        );
    }
    let mut vols = Vec::new();
    for (idx, &oid) in nx.fs_oids.iter().enumerate() {
        let mut vsb = None;
        for (p, _) in com.all(oid, nx.xid) {
            if let Some(v) = ctx.object(p).ok().and_then(|b| Vsb::parse(&b)) {
                vsb = Some(v);
                break;
            }
        }
        match vsb {
            Some(v) => vols.push(v),
            None => ctx.issue(
                Severity::Error,
                format!("volume {idx}: its superblock is unreadable; its files are not listed"),
            ),
        }
    }
    let several = vols.len() > 1;
    let mut names_used = HashSet::new();
    let mut entries = Vec::new();
    let mut deleted = Vec::new();
    let mut vdesc = Vec::new();
    for v in &vols {
        let mut name = crate::ext::util::name_text(&v.name).0.replace('/', "_");
        if name.is_empty() {
            name = format!("volume {}", v.fs_index);
        }
        while !names_used.insert(name.clone()) {
            name.push('_');
        }
        let base = if several {
            vec![name.clone()]
        } else {
            Vec::new()
        };
        vdesc.push(format!(
            "{} ({}, {}{}{}; {} files, {} folders, {} symlinks; UUID {}; made by {})",
            name,
            v.role_name(),
            if v.incompat & obj::INCOMPAT_CASE_INSENSITIVE != 0 {
                "case-insensitive"
            } else {
                "case-sensitive"
            },
            if v.encrypted() { ", encrypted" } else { "" },
            if v.incompat & obj::INCOMPAT_SEALED != 0 {
                ", sealed"
            } else {
                ""
            },
            v.num_files,
            v.num_dirs,
            v.num_symlinks,
            uuid_text(&v.uuid),
            crate::ext::util::name_text(&v.formatted_by).0
        ));
        if !several {
            rep.label = Some(name.clone());
        }
        let mut out = fs::read_volume(&mut ctx, v, base, &name, opts);
        entries.append(&mut out.entries);
        deleted.append(&mut out.deleted);
        for (k, val) in out.details {
            rep.details
                .insert(if several { format!("{name}: {k}") } else { k }, val);
        }
    }
    rep.details.insert("volumes".into(), vdesc.join("; "));
    let mut issues = std::mem::take(&mut ctx.issues);
    issues.sort_by_key(|a| std::cmp::Reverse(a.severity));
    rep.issues = issues;
    rep.summary = Summary::of(&entries);
    rep.entries = entries;
    rep.deleted = deleted;
    rep
}
