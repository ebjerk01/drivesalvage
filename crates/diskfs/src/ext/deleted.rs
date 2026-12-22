// SPDX-License-Identifier: GPL-3.0-or-later
//! Deleted files on ext2/3/4.
//!
//! What survives a deletion differs by version, and the listing says so
//! honestly through [`Recovery`]:
//!
//! - The inode keeps its mode and gets a deletion time and a link count of
//!   zero. Whether its block list survives depends on who deleted it: the
//!   Linux kernel clears the block pointers (ext2/ext3) or the extent tree
//!   and size (ext4) when it frees the blocks; `debugfs rm` and older kernels
//!   leave them. When the inode still says where its blocks are, the file is
//!   recovered from it.
//! - With a journal (ext3/ext4), the log usually still holds older copies of
//!   the inode-table block from before the deletion, with the block list
//!   intact, until the log wraps around. The newest such copy is used, and
//!   older copies of extent/indirect blocks too.
//! - Names: a deleted directory entry stays in the directory block, inside
//!   the record length of the entry before it ("slack"); older copies of the
//!   directory blocks in the journal, and the blocks of deleted directories,
//!   are searched as well.
//!
//! Provenance: our own design over the structures documented in "ext4 Data
//! Structures and Algorithms" (docs.kernel.org/filesystems/ext4/, pages
//! "Index Nodes", "Directory Entries", "Journal (jbd2)"). The techniques are
//! publicly described in B. Carrier, *File System Forensic Analysis* (2005)
//! ch. 14-15 and K. D. Fairbanks, "An analysis of Ext4 for digital
//! forensics" (DFRWS 2012); what each deletion path leaves behind was
//! observed on our own images (debugfs 1.47.2 and Linux 6.x/7.x as black
//! boxes). No undelete tool's code (extundelete, ext4magic, The Sleuth Kit,
//! debugfs) was read.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};

use drivesalvage_discfs::{Entry, EntryKind, Recovery, Source};

use super::dir::{self, DirOpts, Dirent};
use super::inode::{dirent_type, Inode, FL_EA_INODE};
use super::journal::later;
use super::util::{iso_time, name_text};
use super::vol::{Pick, Vol};
use super::walk::{entry_for, plausible, Scan, Walk};

/// Folder for deleted entries whose name or parent is not known.
pub(crate) const UNNAMED_DIR: &str = "deleted-unnamed";

struct Cand {
    inode: Inode,
    /// Journal transaction the inode copy came from.
    seq: Option<u32>,
    /// Deletion time from the current inode.
    dtime: u32,
}

/// What the recovery found.
#[derive(Debug, Default)]
pub(crate) struct Deleted {
    pub entries: Vec<Entry>,
    /// Deleted inodes with neither a name nor a block list.
    pub nameless_without_data: u64,
    /// Inodes recovered from journal copies.
    pub from_journal: u64,
}

pub(crate) fn recover<R: Read + Seek>(vol: &mut Vol<'_, R>, w: &Walk, scan: &Scan) -> Deleted {
    let mut out = Deleted::default();
    let mut cands: HashMap<u32, Cand> = HashMap::new();
    for i in &scan.deleted {
        cands.insert(
            i.ino,
            Cand {
                inode: i.clone(),
                seq: None,
                dtime: i.dtime,
            },
        );
    }
    journal_inodes(vol, &mut cands, &mut out);
    let names = find_names(vol, w, &cands);

    // Children per deleted directory, to decide which unnamed directories
    // are worth listing.
    let mut has_kids: HashSet<u32> = HashSet::new();
    for (p, _) in names.values() {
        has_kids.insert(*p);
    }
    let mut inos: Vec<u32> = cands.keys().copied().collect();
    inos.sort_unstable();
    for ino in inos {
        let c = &cands[&ino];
        let info = c.inode.has_block_info();
        let comps = match path_of(ino, &names, w, &cands, 0) {
            Some(p) => p,
            None if info || has_kids.contains(&ino) => {
                vec![UNNAMED_DIR.to_string(), format!("#{ino}")]
            }
            None => {
                out.nameless_without_data += 1;
                continue;
            }
        };
        let unnamed = comps.first().is_some_and(|c| c == UNNAMED_DIR);
        let mut e = if info {
            let mut e = entry_for(vol, comps, &c.inode, Pick::Old);
            let (rec, note) = assess(vol, &c.inode);
            e.recovery = Some(rec);
            if let Some(n) = note {
                e.notes.push(n);
            }
            e
        } else {
            let mut e = Entry::new(comps, super::walk::kind_of(c.inode.mode), Source::Ext);
            e.mode = Some(c.inode.mode as u32);
            e.notes.push(format!("inode {ino}"));
            if c.inode.blocks > 0 {
                e.notes
                    .push(format!("it occupied about {} KiB", c.inode.blocks / 2));
            }
            if e.kind == EntryKind::File {
                e.set_unknown(
                    "deleted: the file system erased its block list, and no older copy of its inode is left in the journal",
                );
            }
            e.recovery = Some(Recovery::Poor);
            e
        };
        e.deleted = true;
        e.reconstructed = unnamed;
        if c.dtime != 0 {
            e.notes
                .push(format!("deleted {}", iso_time(c.dtime as i64, 0)));
        }
        if let Some(s) = c.seq {
            e.notes.push(format!(
                "block list from an older copy of the inode in the journal (transaction {s})"
            ));
        }
        if !names.contains_key(&ino) {
            e.notes.push("name not found".into());
        }
        out.entries.push(e);
    }
    out.entries.sort_by(|a, b| a.components.cmp(&b.components));
    out
}

/// Older copies of inode-table blocks in the journal: inodes that are free
/// now but had a block list then.
fn journal_inodes<R: Read + Seek>(
    vol: &mut Vol<'_, R>,
    cands: &mut HashMap<u32, Cand>,
    out: &mut Deleted,
) {
    let Some(j) = vol.journal.as_ref() else {
        return;
    };
    let isz = vol.sb.inode_size as u64;
    let ipg = vol.sb.inodes_per_group as u64;
    let per_block = vol.bs / isz;
    let itb = (ipg * isz).div_ceil(vol.bs);
    let mut tables: Vec<(u64, u64)> = vol
        .groups
        .iter()
        .enumerate()
        .filter_map(|(gi, g)| g.as_ref().map(|g| (g.inode_table, gi as u64)))
        .collect();
    tables.sort_unstable();
    let mut blocks: Vec<u64> = j.copies.keys().copied().collect();
    blocks.sort_unstable();
    let special: HashSet<u32> = vol.sb.special_inodes.iter().copied().collect();
    // ino -> (inode copy, transaction, copy was of a live inode)
    let mut best: HashMap<u32, (Inode, u32, bool)> = HashMap::new();
    for blk in blocks {
        let idx = tables.partition_point(|t| t.0 <= blk);
        if idx == 0 {
            continue;
        }
        let (start, gi) = tables[idx - 1];
        if blk >= start + itb {
            continue;
        }
        let copies = vol
            .journal
            .as_ref()
            .map(|j| j.copies_of(blk))
            .unwrap_or_default();
        for c in copies {
            let Some(b) = vol.journal.as_ref().and_then(|j| j.read_copy(vol.img, &c)) else {
                continue;
            };
            for k in 0..per_block {
                let ino = gi * ipg + (blk - start) * per_block + k + 1;
                if ino > vol.sb.inodes_count as u64 || (blk - start) * per_block + k >= ipg {
                    break;
                }
                let ino = ino as u32;
                if ino < vol.sb.first_ino || special.contains(&ino) {
                    continue;
                }
                let o = (k * isz) as usize;
                let old = Inode::parse(
                    ino,
                    &b[o..o + isz as usize],
                    c.pos + o as u64,
                    vol.sb.ro_compat & super::sb::RO_HUGE_FILE != 0,
                );
                if old.mode == 0
                    || !plausible(&old)
                    || !old.has_block_info()
                    || old.flags & FL_EA_INODE != 0
                {
                    continue;
                }
                let live = old.live();
                let better = match best.get(&ino) {
                    None => true,
                    Some((_, s, l)) => (live && !l) || (live == *l && later(c.seq, *s)),
                };
                if better {
                    best.insert(ino, (old, c.seq, live));
                }
            }
        }
    }
    for (ino, (old, seq, _)) in best {
        // Skip inodes in use now, and inodes reused for another file (a
        // different generation number).
        let cur = vol.read_inode(ino).ok();
        if let Some(cur) = &cur {
            if cur.live() && vol.inode_in_use(ino) != Some(false) {
                continue;
            }
            if cur.mode != 0 && cur.generation != old.generation {
                continue;
            }
        }
        if cands.get(&ino).is_some_and(|c| c.inode.has_block_info()) {
            continue;
        }
        out.from_journal += 1;
        cands.insert(
            ino,
            Cand {
                inode: old,
                seq: Some(seq),
                dtime: cur.map_or(0, |c| c.dtime),
            },
        );
    }
}

/// Names of deleted inodes: (parent directory inode, name).
fn find_names<R: Read + Seek>(
    vol: &mut Vol<'_, R>,
    w: &Walk,
    cands: &HashMap<u32, Cand>,
) -> HashMap<u32, (u32, Vec<u8>)> {
    let mut names: HashMap<u32, (u32, Vec<u8>)> = HashMap::new();
    let filetype = vol.sb.filetype();
    let fits = |d: &Dirent, cands: &HashMap<u32, Cand>| {
        cands.get(&d.ino).is_some_and(|c| {
            !filetype || d.ftype == 0 || dirent_type(d.ftype) == Some(c.inode.ftype())
        })
    };
    let add = |names: &mut HashMap<u32, (u32, Vec<u8>)>, parent: u32, d: &Dirent| {
        if d.ino != parent && fits(d, cands) {
            names.entry(d.ino).or_insert((parent, d.name.clone()));
        }
    };
    // 1. Slack of the live directories.
    for (p, d) in &w.slack {
        add(&mut names, *p, d);
    }
    let opts = DirOpts {
        filetype,
        inodes_count: vol.sb.inodes_count,
        block_size: vol.bs,
        slack: true,
        dx_root: false,
    };
    // 2. Older copies of live directory blocks in the journal.
    if vol.journal.is_some() {
        let mut blocks: Vec<(u64, u32)> = w.dir_blocks.iter().map(|(b, d)| (*b, *d)).collect();
        blocks.sort_unstable();
        for (blk, dino) in blocks {
            for d in journal_dir_entries(vol, blk, opts) {
                add(&mut names, dino, &d);
            }
        }
    }
    // 2b. Directories kept inline in their inode: every older copy of the
    // inode in the journal holds an older version of the entries.
    if vol.journal.is_some() {
        let mut live: Vec<u32> = w.dir_paths.keys().copied().collect();
        live.sort_unstable();
        for dino in live {
            let Ok(cur) = vol.read_inode(dino) else {
                continue;
            };
            if cur.flags & super::inode::FL_INLINE_DATA == 0 {
                continue;
            }
            for d in inline_dir_versions(vol, dino, cur.generation) {
                add(&mut names, dino, &d);
            }
        }
    }
    // 3. Deleted directories: their blocks now (when still free) and their
    // copies in the journal.
    let mut dirs: Vec<u32> = cands
        .iter()
        .filter(|(_, c)| c.inode.is_dir() && c.inode.has_block_info())
        .map(|(i, _)| *i)
        .collect();
    dirs.sort_unstable();
    for dino in dirs {
        let inode = cands[&dino].inode.clone();
        let m = vol.map(&inode, Pick::Old);
        let nblocks = inode.size.div_ceil(vol.bs).min(1 << 20);
        let mut found = Vec::new();
        for r in &m.runs {
            let Some(p0) = r.phys else { continue };
            for k in 0..r.len.min(nblocks.saturating_sub(r.lblk)) {
                let blk = p0 + k;
                if vol.block_in_use(blk) != Some(true) {
                    if let Ok(b) = vol.read_block(blk) {
                        let d = dir::parse(&b, opts);
                        found.extend(d.live);
                        found.extend(d.deleted);
                    }
                }
                found.extend(journal_dir_entries(vol, blk, opts));
            }
        }
        if inode.flags & super::inode::FL_INLINE_DATA != 0 {
            let d = vol.read_dir(&inode, Pick::Old, true);
            found.extend(d.entries);
            found.extend(d.deleted);
            found.extend(inline_dir_versions(vol, dino, inode.generation));
        }
        for d in found {
            if d.name != b"." && d.name != b".." {
                add(&mut names, dino, &d);
            }
        }
    }
    names
}

/// Entries of every journal copy of inline directory `ino` (same
/// generation).
fn inline_dir_versions<R: Read + Seek>(
    vol: &mut Vol<'_, R>,
    ino: u32,
    generation: u32,
) -> Vec<Dirent> {
    let mut v = Vec::new();
    let Ok((pos, blk)) = vol.inode_pos(ino) else {
        return v;
    };
    let off = (pos - blk * vol.bs) as usize;
    let isz = vol.sb.inode_size as usize;
    let huge = vol.sb.ro_compat & super::sb::RO_HUGE_FILE != 0;
    let copies = vol
        .journal
        .as_ref()
        .map(|j| j.copies_of(blk))
        .unwrap_or_default();
    for c in copies {
        let Some(b) = vol.journal.as_ref().and_then(|j| j.read_copy(vol.img, &c)) else {
            continue;
        };
        let old = Inode::parse(ino, &b[off..off + isz], c.pos + off as u64, huge);
        if old.generation != generation
            || !old.is_dir()
            || old.flags & super::inode::FL_INLINE_DATA == 0
        {
            continue;
        }
        let d = vol.read_dir(&old, Pick::Old, true);
        v.extend(
            d.entries
                .into_iter()
                .filter(|e| e.name != b"." && e.name != b".."),
        );
        v.extend(d.deleted);
    }
    v
}

fn journal_dir_entries<R: Read + Seek>(
    vol: &mut Vol<'_, R>,
    blk: u64,
    opts: DirOpts,
) -> Vec<Dirent> {
    let mut v = Vec::new();
    let copies = vol
        .journal
        .as_ref()
        .map(|j| j.copies_of(blk))
        .unwrap_or_default();
    for c in copies {
        if let Some(b) = vol.journal.as_ref().and_then(|j| j.read_copy(vol.img, &c)) {
            let d = dir::parse(&b, opts);
            v.extend(
                d.live
                    .into_iter()
                    .filter(|e| e.name != b"." && e.name != b".."),
            );
            v.extend(d.deleted);
        }
    }
    v
}

fn path_of(
    ino: u32,
    names: &HashMap<u32, (u32, Vec<u8>)>,
    w: &Walk,
    cands: &HashMap<u32, Cand>,
    depth: u32,
) -> Option<Vec<String>> {
    let (p, name) = names.get(&ino)?;
    let name = name_text(name).0;
    let mut base = if let Some(pp) = w.dir_paths.get(p) {
        pp.clone()
    } else if depth < 64 && cands.get(p).is_some_and(|c| c.inode.is_dir()) {
        path_of(*p, names, w, cands, depth + 1)
            .unwrap_or_else(|| vec![UNNAMED_DIR.to_string(), format!("#{p}")])
    } else {
        vec![UNNAMED_DIR.to_string()]
    };
    base.push(name);
    Some(base)
}

/// How likely the data is intact: its blocks free (Good), some reused
/// (Partial), all reused (Poor).
fn assess<R: Read + Seek>(vol: &mut Vol<'_, R>, i: &Inode) -> (Recovery, Option<String>) {
    let m = vol.map(i, Pick::Old);
    if !m.inline.is_empty() {
        return (Recovery::Good, None);
    }
    let nblocks = i.size.div_ceil(vol.bs);
    let (mut total, mut used, mut unknown) = (0u64, 0u64, 0u64);
    for r in &m.runs {
        let Some(p0) = r.phys else { continue };
        for k in 0..r.len.min(nblocks.saturating_sub(r.lblk)) {
            total += 1;
            match vol.block_in_use(p0 + k) {
                Some(true) => used += 1,
                Some(false) => {}
                None => unknown += 1,
            }
        }
    }
    if total == 0 && i.size > 0 && m.runs.is_empty() {
        return (Recovery::Poor, Some("no data blocks recorded".into()));
    }
    let gaps = !m.gaps.is_empty();
    if used == 0 && unknown == 0 && !gaps {
        (Recovery::Good, None)
    } else if total > 0 && used == total {
        (
            Recovery::Poor,
            Some(format!(
                "all {total} of its blocks are in use by other files now"
            )),
        )
    } else {
        let mut n = Vec::new();
        if used > 0 {
            n.push(format!(
                "{used} of {total} blocks are in use by other files now"
            ));
        }
        if unknown > 0 {
            n.push(format!(
                "{unknown} blocks with unreadable allocation bitmaps"
            ));
        }
        if gaps {
            n.push("part of its block list is missing".into());
        }
        (Recovery::Partial, Some(n.join("; ")))
    }
}
