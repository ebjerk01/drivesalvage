// SPDX-License-Identifier: GPL-3.0-or-later
//! `backup verify`: prove the repository intact, find what is damaged and
//! which backed-up files it affects, and repair what can be repaired.
//!
//! - **Quick** (default): index files, that every pack the index names
//!   exists with a plausible size, every snapshot file, and every folder
//!   listing of every snapshot (read and checked); every file chunk must be
//!   in the index.
//! - **Full** (`full`): also reads every pack completely: its SHA-256 must
//!   match its name and every blob in it must decompress to its id.
//! - **Repair** (`repair`): damaged packs with parity are repaired (into a
//!   new file, checked against the pack id, then moved over the damaged
//!   one); lost or damaged index files are rebuilt from the packs; missing
//!   parity is created.
//!
//! Provenance: original code over our format and `drivesalvage-ecc`
//! (sidecar verify and repair).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use serde::Serialize;

use crate::index::{Index, Loc};
use crate::pack;
use crate::repo::Repo;
use crate::tree::{NodeKind, Tree};
use crate::{Error, Id, Result};

#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    pub full: bool,
    pub repair: bool,
}

/// One problem found.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Problem {
    /// `config`, `index`, `pack`, `parity`, `snapshot`, `tree` or `chunk`.
    pub what: &'static str,
    pub object: String,
    pub detail: String,
    pub repaired: bool,
}

/// A backed-up file (or folder) that cannot be restored completely.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Affected {
    pub snapshot: String,
    pub path: String,
    /// Bytes of the file in damaged or missing chunks (folders: 0).
    pub bytes: u64,
}

/// Progress of a verify.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Progress {
    /// `index`, `packs` or `snapshots`.
    pub phase: &'static str,
    pub done: u64,
    pub total: u64,
}

/// The result of a verify.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Report {
    pub full: bool,
    pub snapshots: u64,
    pub index_files: u64,
    pub packs: u64,
    pub blobs: u64,
    /// Bytes read back (full verify).
    pub bytes_read: u64,
    pub problems: Vec<Problem>,
    /// Packs no index names (left by an interrupted run; `prune` removes
    /// them, `verify --repair` indexes them).
    pub unindexed_packs: u64,
    /// Packs without their parity sidecar (repositories with parity).
    pub packs_without_parity: u64,
    pub affected: Vec<Affected>,
    pub affected_total: u64,
    pub repaired_packs: u64,
    pub index_rebuilt: bool,
    pub parity_created: u64,
    pub seconds: f64,
}

impl Report {
    /// Nothing is wrong any more (everything found was repaired).
    pub fn ok(&self) -> bool {
        self.problems.iter().all(|p| p.repaired)
    }
}

const MAX_AFFECTED: usize = 10_000;

struct V<'a> {
    repo: &'a Repo,
    r: Report,
    stop: &'a (dyn Fn() -> bool + Sync),
    progress: &'a mut dyn FnMut(&Progress),
}

impl V<'_> {
    fn problem(&mut self, what: &'static str, object: String, detail: String) -> usize {
        self.r.problems.push(Problem {
            what,
            object,
            detail,
            repaired: false,
        });
        self.r.problems.len() - 1
    }

    fn check_stop(&self) -> Result<()> {
        if (self.stop)() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Repairs a damaged pack from its parity: into a new file that must
    /// hash to the pack id, then over the damaged pack.
    fn repair_pack(&mut self, id: &Id) -> Result<String> {
        let pp = pack::pack_path(&self.repo.root, id);
        let ecc = pack::parity_path(&self.repo.root, id);
        if !ecc.exists() {
            return Err(Error::NotFound("no parity for this pack".into()));
        }
        let tmp = self.repo.tmp_path("repair");
        let spec = drivesalvage_ecc::ImageSpec::new(&pp);
        let src = drivesalvage_ecc::EccSource::Sidecar(ecc);
        let out = drivesalvage_ecc::RepairOutput::NewFile {
            path: tmp.clone(),
            overwrite: false,
        };
        let ctl = drivesalvage_ecc::Control::default();
        let rep = drivesalvage_ecc::repair(&spec, &src, &out, &ctl);
        let rep = match rep {
            Ok(r) => r,
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                return Err(e.into());
            }
        };
        let ok = fs::read(&tmp).is_ok_and(|b| Id::of(&b) == *id);
        if !ok {
            let _ = fs::remove_file(&tmp);
            return Err(Error::Corrupt(format!(
                "parity could not restore it ({}, {} block(s) left damaged)",
                rep.status, rep.unrepaired_blocks
            )));
        }
        self.repo.move_into_place(&tmp, &pp)?;
        self.repo.forget_handles();
        Ok(format!(
            "repaired from parity ({} block(s))",
            rep.repaired_blocks
        ))
    }
}

/// Verifies (and with `o.repair` repairs) the repository.
pub fn verify(
    repo: &Repo,
    o: Options,
    stop: &(dyn Fn() -> bool + Sync),
    progress: &mut dyn FnMut(&Progress),
) -> Result<Report> {
    let start = Instant::now();
    let _lock = repo.lock(o.repair, true)?;
    if o.repair {
        repo.clean_tmp();
    }
    let mut v = V {
        repo,
        r: Report {
            full: o.full,
            ..Report::default()
        },
        stop,
        progress,
    };
    // 1. Index files.
    (v.progress)(&Progress {
        phase: "index",
        ..Progress::default()
    });
    let mut idx = Index::default();
    let mut covered: HashSet<Id> = HashSet::new();
    let mut bad_index_files: Vec<PathBuf> = Vec::new();
    for (id, p, _) in repo.index_files()? {
        v.r.index_files += 1;
        match fs::read(&p)
            .map_err(|e| Error::Io(e.to_string()))
            .and_then(|b| crate::index::decode(&b, Some(&id)))
        {
            Ok(locs) => {
                for l in locs {
                    covered.insert(l.pack);
                    idx.insert(l);
                }
            }
            Err(e) => {
                v.problem("index", id.short(), e.to_string());
                bad_index_files.push(p);
            }
        }
    }
    // 2. Packs on disk against the index.
    let on_disk: HashMap<Id, (PathBuf, u64)> = repo
        .pack_files()?
        .into_iter()
        .map(|(id, p, len)| (id, (p, len)))
        .collect();
    let mut ends: HashMap<Id, u64> = HashMap::new();
    for l in idx.locs() {
        let e = ends.entry(l.pack).or_default();
        *e = (*e).max(l.entry.end());
    }
    let mut missing_packs = Vec::new();
    for (pid, end) in &ends {
        match on_disk.get(pid) {
            None => {
                v.problem("pack", pid.short(), "missing".into());
                missing_packs.push(*pid);
            }
            Some((_, len)) if *len < end + pack::FOOTER as u64 => {
                v.problem(
                    "pack",
                    pid.short(),
                    format!("{len} bytes, shorter than its contents"),
                );
            }
            _ => {}
        }
    }
    for p in &missing_packs {
        idx.drop_pack(p);
    }
    let unindexed: Vec<Id> = on_disk
        .keys()
        .filter(|id| !covered.contains(id))
        .copied()
        .collect();
    v.r.unindexed_packs = unindexed.len() as u64;
    v.r.packs = on_disk.len() as u64;
    v.r.blobs = idx.len() as u64;
    let parity_on = repo.config.parity.is_some();
    let mut no_parity: Vec<Id> = Vec::new();
    if parity_on {
        for id in on_disk.keys() {
            if !pack::parity_path(&repo.root, id).exists() {
                no_parity.push(*id);
            }
        }
        v.r.packs_without_parity = no_parity.len() as u64;
    }
    // 3. Full: read every pack.
    let mut bad_blobs: HashSet<Id> = HashSet::new();
    let mut rebuilt: Vec<Loc> = Vec::new();
    if o.full || (o.repair && (!bad_index_files.is_empty() || !unindexed.is_empty())) {
        let mut ids: Vec<Id> = on_disk.keys().copied().collect();
        ids.sort();
        let total = ids.len() as u64;
        // Blobs listed per pack (to check, and to know what a damaged pack
        // takes with it).
        let mut per_pack: HashMap<Id, Vec<Loc>> = HashMap::new();
        for l in idx.locs() {
            per_pack.entry(l.pack).or_default().push(*l);
        }
        for (i, pid) in ids.iter().enumerate() {
            v.check_stop()?;
            (v.progress)(&Progress {
                phase: "packs",
                done: i as u64,
                total,
            });
            let indexed = covered.contains(pid);
            if !o.full && indexed {
                continue;
            }
            let (path, _) = &on_disk[pid];
            let mut bytes = fs::read(path).map_err(|e| crate::io_err(path.display(), e))?;
            v.r.bytes_read += bytes.len() as u64;
            if Id::of(&bytes) != *pid {
                let at = v.problem("pack", pid.short(), "content does not match its id".into());
                if o.repair {
                    match v.repair_pack(pid) {
                        Ok(msg) => {
                            v.r.problems[at].repaired = true;
                            v.r.problems[at].detail.push_str(&format!("; {msg}"));
                            v.r.repaired_packs += 1;
                            bytes = fs::read(path).map_err(|e| crate::io_err(path.display(), e))?;
                        }
                        Err(e) => v.r.problems[at]
                            .detail
                            .push_str(&format!("; not repaired: {e}")),
                    }
                } else if pack::parity_path(&repo.root, pid).exists() {
                    v.r.problems[at]
                        .detail
                        .push_str("; it has parity: run verify --full --repair");
                }
            }
            // Check each listed blob.
            let listed = per_pack.get(pid).cloned().unwrap_or_default();
            for l in &listed {
                if let Err(e) = pack::blob_in(&bytes, &l.entry) {
                    bad_blobs.insert(l.entry.id);
                    v.problem(
                        "chunk",
                        l.entry.id.short(),
                        format!("in pack {}: {e}", pid.short()),
                    );
                }
            }
            if !indexed && o.repair {
                // Index what an interrupted run or a lost index left behind.
                let entries = pack::table_in(&bytes).unwrap_or_else(|_| pack::scan(&bytes));
                for e in entries {
                    if pack::blob_in(&bytes, &e).is_ok() {
                        rebuilt.push(Loc {
                            pack: *pid,
                            entry: e,
                        });
                    }
                }
            }
        }
    }
    // Blobs that have a good copy elsewhere are fine.
    let bad_blobs: HashSet<Id> = bad_blobs
        .into_iter()
        .filter(|id| repo.blob(&idx, id).is_err())
        .collect();
    // 4. Rebuild the index.
    if o.repair && (!rebuilt.is_empty() || !bad_index_files.is_empty()) {
        if !rebuilt.is_empty() {
            repo.write_index(&rebuilt)?;
            for l in &rebuilt {
                idx.insert(*l);
            }
        }
        for p in &bad_index_files {
            let _ = fs::remove_file(p);
        }
        for pr in v.r.problems.iter_mut().filter(|p| p.what == "index") {
            pr.repaired = true;
            pr.detail.push_str("; rebuilt from the packs");
        }
        v.r.index_rebuilt = true;
    }
    // 5. Missing parity.
    if o.repair {
        if let Some(par) = repo.config.parity {
            for id in &no_parity {
                let p = pack::pack_path(&repo.root, id);
                let healthy = fs::read(&p).is_ok_and(|b| Id::of(&b) == *id);
                if healthy && crate::backup::make_parity(repo, &p, id, par).is_ok() {
                    v.r.parity_created += 1;
                }
            }
        }
    }
    // 6. Snapshots and their trees.
    let (snaps, problems) = repo.snapshots()?;
    for p in problems {
        v.problem("snapshot", String::new(), p);
    }
    v.r.snapshots = snaps.len() as u64;
    // Each tree is read once; what it contributes (its damaged files, its
    // subtrees, or why it cannot be read) is kept, so a folder that did not
    // change between snapshots (the same tree) is reported in every snapshot
    // that holds it, not only the first.
    let mut walked: HashMap<Id, std::result::Result<WalkedTree, String>> = HashMap::new();
    let total = snaps.len() as u64;
    for (i, (sid, s)) in snaps.iter().enumerate() {
        v.check_stop()?;
        (v.progress)(&Progress {
            phase: "snapshots",
            done: i as u64,
            total,
        });
        let mut seen_trees: HashSet<Id> = HashSet::new();
        let mut stack: Vec<(Id, String, u32)> = vec![(s.tree, String::new(), 0)];
        while let Some((tid, base, depth)) = stack.pop() {
            if !seen_trees.insert(tid) {
                continue;
            }
            let w = walked.entry(tid).or_insert_with(|| {
                repo.tree(&idx, &tid)
                    .map(|t| walk_tree(&t, &idx, &bad_blobs))
                    .map_err(|e| e.to_string())
            });
            let join = |name: &str| {
                if base.is_empty() {
                    name.to_owned()
                } else {
                    format!("{base}/{name}")
                }
            };
            match w {
                Err(e) => {
                    let msg = format!("snapshot {}: {e}", sid.short());
                    v.problem("tree", tid.short(), msg);
                    affect(&mut v.r, sid, if base.is_empty() { "/" } else { &base }, 0);
                }
                Ok(w) => {
                    for (name, lost) in &w.damaged {
                        affect(&mut v.r, sid, &join(name), *lost);
                    }
                    if depth < 512 {
                        for (name, st) in &w.subtrees {
                            stack.push((*st, join(name), depth + 1));
                        }
                    }
                }
            }
        }
    }
    // Files whose chunks are missing from the index entirely.
    let missing_chunks = v.r.affected_total > 0 && bad_blobs.is_empty() && missing_packs.is_empty();
    if missing_chunks {
        v.problem(
            "chunk",
            String::new(),
            "file chunks missing from the index (see affected files)".into(),
        );
    }
    v.r.seconds = start.elapsed().as_secs_f64();
    Ok(v.r)
}

/// What one tree adds to the affected-files list.
struct WalkedTree {
    /// Files with chunks that are damaged or missing: (name, bytes lost).
    damaged: Vec<(String, u64)>,
    /// Folders: (name, tree).
    subtrees: Vec<(String, Id)>,
}

fn walk_tree(t: &Tree, idx: &Index, bad_blobs: &HashSet<Id>) -> WalkedTree {
    let mut w = WalkedTree {
        damaged: Vec::new(),
        subtrees: Vec::new(),
    };
    for n in &t.nodes {
        match n.kind {
            NodeKind::Dir => {
                if let Some(st) = n.subtree {
                    w.subtrees.push((n.name.clone(), st));
                }
            }
            NodeKind::File => {
                let lost: u64 = n
                    .content
                    .iter()
                    .filter(|c| !idx.contains(&c.id) || bad_blobs.contains(&c.id))
                    .map(|c| u64::from(c.len))
                    .sum();
                if lost > 0 {
                    w.damaged.push((n.name.clone(), lost));
                }
            }
            _ => {}
        }
    }
    w
}

fn affect(r: &mut Report, sid: &Id, path: &str, bytes: u64) {
    r.affected_total += 1;
    if r.affected.len() < MAX_AFFECTED {
        r.affected.push(Affected {
            snapshot: sid.short(),
            path: path.to_owned(),
            bytes,
        });
    }
}
