// SPDX-License-Identifier: GPL-3.0-or-later
//! Deleted files on btrfs.
//!
//! btrfs never overwrites a tree block in place (copy-on-write), so the
//! file-tree blocks of earlier transactions stay on disk until their space
//! is reused. Deleted files come back from three places:
//!
//! - inodes still in a live tree with no links (deleted while open, or a
//!   deletion interrupted by a crash), listed by the walk;
//! - the trees of the backup roots in the superblock (the last few
//!   transactions), including subvolumes that have since been deleted;
//! - every old leaf of a file tree still in the metadata chunks (the same
//!   idea as `btrfs restore` / `btrfs-find-root`, which were only used as
//!   black boxes).
//!
//! For each inode no longer in its live tree (or there with a different
//! generation), the newest item of each kind found wins; names come from the
//! inode references, and their parent directory's path from the live tree,
//! or from the old items, else the file goes under `/deleted-unnamed`. A
//! file whose disk extents are not used by any live file is rated
//! [`Recovery::Good`]; btrfs may still have reused the space for metadata.
//!
//! Provenance: our own design over the tree structures documented in the
//! btrfs documentation ("dev-btrfs-design": copy-on-write logging, Btree
//! roots; "On-disk Format": the backup roots in the superblock).

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Seek};

use drivesalvage_discfs::{Entry, EntryKind, Recovery, Status};

use super::items::*;
use super::sb::Backup;
use super::tree::Node;
use super::util::Key;
use super::walk::Walker;
use crate::ext::util::name_text;

/// Folder (not on the volume) for deleted files whose name or folder is
/// unknown.
pub const UNNAMED_DIR: &str = "deleted-unnamed";
/// Metadata scanned for old leaves at most.
const SCAN_LIMIT: u64 = 16 << 30;
/// Deleted entries listed at most.
const MAX_DELETED: usize = 1_000_000;

/// What was found.
#[derive(Default)]
pub(crate) struct Found {
    pub entries: Vec<Entry>,
    pub details: BTreeMap<String, String>,
}

/// `(parent directory, name)` references of an inode.
type Refs = Vec<(u64, Vec<u8>)>;

/// Items of one file tree from old blocks; the newest (by leaf generation)
/// of each kind wins.
#[derive(Default)]
struct Old {
    inodes: HashMap<u64, (u64, InodeItem)>,
    extents: HashMap<u64, BTreeMap<u64, (u64, FileExtent)>>,
    refs: HashMap<u64, (u64, Refs)>,
}

impl Old {
    fn add(&mut self, g: u64, k: Key, d: &[u8]) {
        match k.ty {
            INODE_ITEM => {
                if let Some(i) = InodeItem::parse(d) {
                    let e = self.inodes.entry(k.objectid).or_insert((0, i.clone()));
                    if g >= e.0 {
                        *e = (g, i);
                    }
                }
            }
            INODE_REF | INODE_EXTREF => {
                let v: Refs = if k.ty == INODE_REF {
                    inode_refs(d)
                        .into_iter()
                        .map(|(_, n)| (k.offset, n))
                        .collect()
                } else {
                    inode_extrefs(d)
                        .into_iter()
                        .map(|(p, _, n)| (p, n))
                        .collect()
                };
                let e = self.refs.entry(k.objectid).or_insert((0, Vec::new()));
                if g > e.0 {
                    *e = (g, v);
                } else if g == e.0 {
                    for x in v {
                        if !e.1.contains(&x) {
                            e.1.push(x);
                        }
                    }
                }
            }
            EXTENT_DATA => {
                if let Some(x) = FileExtent::parse(d) {
                    let m = self.extents.entry(k.objectid).or_default();
                    let e = m.entry(k.offset).or_insert((0, x.clone()));
                    if g >= e.0 {
                        *e = (g, x);
                    }
                }
            }
            _ => {}
        }
    }

    fn add_leaf(&mut self, n: &Node) {
        for i in 0..n.nritems {
            let (k, d) = n.item(i);
            self.add(n.generation, k, d);
        }
    }
}

/// Rate a deleted entry: its disk extents against those of live files.
pub(crate) fn assess<R: Read + Seek>(w: &Walker<'_, '_, R>, e: &mut Entry, disk: &[(u64, u64)]) {
    let used = |s: u64, l: u64| {
        let before = w.live_extents.range(..=s).next_back();
        before.is_some_and(|(ls, ll)| ls + ll > s)
            || w.live_extents.range(s..s + l).next().is_some()
    };
    let n_used = disk.iter().filter(|(s, l)| used(*s, *l)).count();
    let mut r = if disk.is_empty() || n_used == 0 {
        Recovery::Good
    } else if n_used < disk.len() {
        e.notes.push(format!(
            "{n_used} of its {} data extents are now used by other files",
            disk.len()
        ));
        Recovery::Partial
    } else {
        e.notes
            .push("its data extents are now used by other files".into());
        Recovery::Poor
    };
    match e.status {
        Status::Damaged { .. } if r == Recovery::Good => r = Recovery::Partial,
        Status::Unknown { .. } => r = Recovery::Poor,
        _ => {}
    }
    if e.kind == EntryKind::File && e.size.unwrap_or(0) > 0 && e.extents.is_empty() {
        r = Recovery::Poor;
    }
    e.recovery = Some(r);
}

/// Find deleted files.
pub(crate) fn recover<R: Read + Seek>(w: &mut Walker<'_, '_, R>, scan: bool) -> Found {
    let mut f = Found::default();
    let mut old: BTreeMap<u64, Old> = BTreeMap::new();
    let cur_gen = w.vol.sb.generation;

    // Backup roots: older roots trees, and the older top-level file tree.
    let backups: Vec<Backup> = w
        .vol
        .sb
        .backups
        .iter()
        .copied()
        .filter(|b| b.tree_root != 0 && b.tree_root_gen < cur_gen)
        .collect();
    let mut trees_read = 0u64;
    let mut seen_roots = std::collections::HashSet::new();
    for b in &backups {
        let (roots, _, _) = super::load_roots(w.vol, b.tree_root, b.tree_root_level);
        let mut list: Vec<(u64, u64, u8)> = roots
            .iter()
            .filter(|(id, _)| is_fs_tree(**id))
            .map(|(id, r)| (*id, r.item.bytenr, r.item.level))
            .collect();
        if b.fs_root != 0 {
            list.push((FS_TREE, b.fs_root, b.fs_root_level));
        }
        for (id, bytenr, level) in list {
            let live = w.roots.get(&id).map(|r| r.item.bytenr);
            if live == Some(bytenr) || !seen_roots.insert(bytenr) {
                continue;
            }
            let o = old.entry(id).or_default();
            let _ = w
                .vol
                .visit(bytenr, level, None, Key::MIN, Key::MAX, &mut |n, k, d| {
                    o.add(n.generation, k, d)
                });
            trees_read += 1;
        }
    }
    f.details
        .insert("deleted_backup_trees_read".into(), trees_read.to_string());

    // Old leaves still in the metadata chunks.
    if scan {
        let mut leaves = 0u64;
        let res = w.vol.scan_metadata(SCAN_LIMIT, &mut |n| {
            if n.level == 0 && is_fs_tree(n.owner) {
                leaves += 1;
                old.entry(n.owner).or_default().add_leaf(n);
            }
        });
        match res {
            Ok(bytes) => {
                f.details.insert(
                    "deleted_metadata_scan".into(),
                    format!("{} MiB scanned, {leaves} file-tree leaves", bytes >> 20),
                );
            }
            Err(e) => {
                f.details
                    .insert("deleted_metadata_scan".into(), format!("skipped: {e}"));
            }
        }
    }

    w.collect_live = false;
    f.entries.append(&mut w.deleted);
    for (id, o) in &old {
        // The candidates: inodes not in the live tree (or reused numbers).
        let mut cands: Vec<u64> = o
            .inodes
            .iter()
            .filter(|(ino, (_, i))| {
                **ino >= FIRST_FREE
                    && w.live_gen
                        .get(&(*id, **ino))
                        .is_none_or(|g| *g != i.generation)
            })
            .map(|(ino, _)| *ino)
            .collect();
        cands.sort_unstable();
        if cands.is_empty() {
            continue;
        }
        // A tree with only what we need.
        let mut t = FsTree {
            id: *id,
            ..FsTree::default()
        };
        for ino in &cands {
            t.inodes.insert(*ino, o.inodes[ino].1.clone());
            if let Some(m) = o.extents.get(ino) {
                t.extents.insert(
                    *ino,
                    m.iter().map(|(off, (_, x))| (*off, x.clone())).collect(),
                );
            }
        }
        for ino in cands {
            if f.entries.len() >= MAX_DELETED {
                break;
            }
            let i = t.inodes[&ino].clone();
            let comps = path_of(w, o, *id, ino, 0);
            let mut e = w.entry_for(&t, ino, &i, comps);
            e.deleted = true;
            let disk = std::mem::take(&mut w.last_disk);
            assess(w, &mut e, &disk);
            f.entries.push(e);
        }
    }
    w.collect_live = true;
    f
}

/// Path of an old inode: its name, under the live or old path of its
/// parent directory.
fn path_of<R: Read + Seek>(
    w: &Walker<'_, '_, R>,
    o: &Old,
    tree: u64,
    ino: u64,
    depth: usize,
) -> Vec<String> {
    let unnamed = |name: Option<&Vec<u8>>| {
        let n = name.map_or_else(
            || format!("#{ino}"),
            |n| format!("#{ino} {}", name_text(n).0),
        );
        vec![UNNAMED_DIR.to_string(), tree.to_string(), n]
    };
    let Some((_, refs)) = o.refs.get(&ino) else {
        return unnamed(None);
    };
    let Some((parent, name)) = refs.first() else {
        return unnamed(None);
    };
    let name = name_text(name).0;
    if let Some(p) = w.dir_paths.get(&(tree, *parent)) {
        let mut c = p.clone();
        c.push(name);
        return c;
    }
    if depth < 64 && o.inodes.contains_key(parent) && *parent != ino {
        let mut c = path_of(w, o, tree, *parent, depth + 1);
        c.push(name);
        return c;
    }
    unnamed(Some(&refs[0].1))
}
