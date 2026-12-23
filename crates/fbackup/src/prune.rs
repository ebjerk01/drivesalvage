// SPDX-License-Identifier: GPL-3.0-or-later
//! `backup prune`: forget snapshots by retention rules and free the space
//! only they used.
//!
//! Retention keeps, per group (a job, or else the same sources on the same
//! computer): the newest `last` snapshots, and the newest snapshot of each
//! of the newest `hourly`/`daily`/`weekly`/`monthly`/`yearly` periods
//! (local time; ISO weeks) that have one, and every snapshot younger than
//! `within_days`. Space is then freed: packs nothing uses are deleted,
//! packs mostly unused are rewritten with only what is still used, and the
//! index is rewritten. The order (new packs and index first, deletions
//! last) keeps the repository usable if prune is interrupted.
//!
//! Provenance: original code. The retention rules follow the common
//! grandfather-father-son scheme as described in the public user
//! documentation of backup tools (no source code read); ISO 8601 weeks via
//! jiff.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::time::Instant;

use serde::Serialize;

use crate::index::{Index, Loc};
use crate::pack::{self, PackWriter};
use crate::repo::Repo;
use crate::snapshot::Snapshot;
use crate::tree::NodeKind;
use crate::{Error, Id, Result};

/// How many snapshots to keep.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Policy {
    pub last: u32,
    pub hourly: u32,
    pub daily: u32,
    pub weekly: u32,
    pub monthly: u32,
    pub yearly: u32,
    /// Keep everything younger than this many days.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub within_days: Option<u32>,
}

impl Policy {
    pub fn is_empty(&self) -> bool {
        self.last == 0
            && self.hourly == 0
            && self.daily == 0
            && self.weekly == 0
            && self.monthly == 0
            && self.yearly == 0
            && self.within_days.is_none()
    }
}

/// What prune does.
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub policy: Policy,
    /// Only this job's snapshots.
    pub job: Option<String>,
    /// Say what would happen; change nothing.
    pub dry_run: bool,
    /// Rewrite packs at least this unused (0 to 1; default 0.25).
    pub repack_threshold: Option<f64>,
}

/// The decision about one snapshot.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Decision {
    pub id: Id,
    pub short_id: String,
    pub time_local: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    pub group: String,
    pub keep: bool,
    /// Why it is kept (`last`, `daily`, ...).
    pub reasons: Vec<String>,
}

/// Progress of a prune.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Progress {
    /// `scan`, `repack` or `delete`.
    pub phase: &'static str,
    pub done: u64,
    pub total: u64,
}

/// The result of a prune.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Report {
    pub dry_run: bool,
    pub decisions: Vec<Decision>,
    pub snapshots_kept: u64,
    pub snapshots_removed: u64,
    pub packs_deleted: u64,
    pub packs_repacked: u64,
    pub packs_written: u64,
    /// Packs left by interrupted runs (no index names them), deleted.
    pub packs_unindexed_deleted: u64,
    pub blobs_kept: u64,
    pub blobs_removed: u64,
    /// Repository bytes freed (or that would be).
    pub bytes_freed: u64,
    pub seconds: f64,
    /// Problems that stopped the freeing of space (nothing was deleted).
    pub warnings: Vec<String>,
}

/// Local-time period keys.
fn keys(ns: i64) -> Option<[String; 5]> {
    let z = jiff::Timestamp::from_nanosecond(i128::from(ns))
        .ok()?
        .to_zoned_datetime(jiff::tz::TimeZone::system());
    let w = z.iso_week_date();
    Some([
        z.strftime("%Y-%m-%d %H").to_string(),
        z.strftime("%Y-%m-%d").to_string(),
        format!("{}-W{:02}", w.year(), w.week()),
        z.strftime("%Y-%m").to_string(),
        z.strftime("%Y").to_string(),
    ])
}

fn group_of(s: &Snapshot) -> String {
    match &s.job {
        Some(j) => format!("job {j}"),
        None => {
            let mut p = s.paths.clone();
            p.sort();
            format!("{}: {}", s.hostname, p.join(", "))
        }
    }
}

/// Applies the policy (pure: `now_ns` is the current time).
pub fn plan(snaps: &[(Id, Snapshot)], o: &Options, now_ns: i64) -> Vec<Decision> {
    let mut groups: BTreeMap<String, Vec<&(Id, Snapshot)>> = BTreeMap::new();
    for s in snaps {
        if o.job.is_some() && s.1.job != o.job {
            continue;
        }
        groups.entry(group_of(&s.1)).or_default().push(s);
    }
    let p = &o.policy;
    let limits = [p.hourly, p.daily, p.weekly, p.monthly, p.yearly];
    const NAMES: [&str; 5] = ["hourly", "daily", "weekly", "monthly", "yearly"];
    let mut out = Vec::new();
    for (g, mut list) in groups {
        // Newest first.
        list.sort_by(|a, b| b.1.time_ns.cmp(&a.1.time_ns).then(b.0.cmp(&a.0)));
        let mut count = [0u32; 5];
        let mut last_key: [Option<String>; 5] = Default::default();
        for (i, (id, s)) in list.iter().enumerate() {
            let mut reasons = Vec::new();
            if (i as u64) < u64::from(p.last) {
                reasons.push("last".to_owned());
            }
            if let Some(k) = keys(s.time_ns) {
                for b in 0..5 {
                    if count[b] < limits[b] && last_key[b].as_deref() != Some(k[b].as_str()) {
                        last_key[b] = Some(k[b].clone());
                        count[b] += 1;
                        reasons.push(NAMES[b].to_owned());
                    }
                }
            }
            if let Some(d) = p.within_days {
                if now_ns.saturating_sub(s.time_ns) <= i64::from(d) * 86_400_000_000_000 {
                    reasons.push("within".to_owned());
                }
            }
            out.push(Decision {
                id: *id,
                short_id: id.short(),
                time_local: crate::format::local_time(s.time_ns),
                job: s.job.clone(),
                group: g.clone(),
                keep: !reasons.is_empty(),
                reasons,
            });
        }
    }
    out
}

/// Every blob the snapshots use (trees and chunks).
fn used_blobs(repo: &Repo, idx: &Index, snaps: &[&Snapshot]) -> Result<HashSet<Id>> {
    let mut used = HashSet::new();
    for s in snaps {
        let mut stack = vec![(s.tree, 0u32)];
        while let Some((t, depth)) = stack.pop() {
            if !used.insert(t) {
                continue;
            }
            let tree = repo.tree(idx, &t).map_err(|e| {
                Error::Corrupt(format!(
                    "a folder listing of snapshot {} cannot be read ({e}); run \
                     `backup verify --full --repair` first",
                    s.time
                ))
            })?;
            for n in &tree.nodes {
                match (n.kind, n.subtree) {
                    (NodeKind::Dir, Some(st)) if depth < 512 => stack.push((st, depth + 1)),
                    _ => used.extend(n.content.iter().map(|c| c.id)),
                }
            }
        }
    }
    Ok(used)
}

/// Applies retention and frees space. Takes the exclusive lock (`wait`:
/// wait for it).
pub fn prune(
    repo: &Repo,
    o: &Options,
    wait: bool,
    stop: &(dyn Fn() -> bool + Sync),
    progress: &mut dyn FnMut(&Progress),
) -> Result<Report> {
    let start = Instant::now();
    if o.policy.is_empty() {
        return Err(Error::Invalid(
            "give at least one --keep-* rule (prune never removes every snapshot)".into(),
        ));
    }
    let threshold = o.repack_threshold.unwrap_or(0.25).clamp(0.0, 1.0);
    let _lock = repo.lock(!o.dry_run, wait)?;
    let (snaps, problems) = repo.snapshots()?;
    if !problems.is_empty() && !o.dry_run {
        return Err(Error::Corrupt(format!(
            "{} snapshot file(s) cannot be read ({}); run `backup verify` and fix that first \
             (nothing was changed)",
            problems.len(),
            problems[0]
        )));
    }
    let decisions = plan(&snaps, o, crate::format::now_ns());
    let remove: HashSet<Id> = decisions.iter().filter(|d| !d.keep).map(|d| d.id).collect();
    let mut r = Report {
        dry_run: o.dry_run,
        snapshots_removed: remove.len() as u64,
        snapshots_kept: (snaps.len() - remove.len()) as u64,
        decisions,
        ..Report::default()
    };
    progress(&Progress {
        phase: "scan",
        ..Progress::default()
    });
    let (idx, idx_problems) = repo.load_index()?;
    if !idx_problems.is_empty() {
        return Err(Error::Corrupt(format!(
            "the index is damaged ({}); run `backup verify --repair` first (nothing was changed)",
            idx_problems[0]
        )));
    }
    let kept: Vec<&Snapshot> = snaps
        .iter()
        .filter(|(id, _)| !remove.contains(id))
        .map(|(_, s)| s)
        .collect();
    let used = used_blobs(repo, &idx, &kept)?;
    // Packs: how much of each is still used.
    let mut per_pack: HashMap<Id, Vec<Loc>> = HashMap::new();
    for l in idx.locs() {
        per_pack.entry(l.pack).or_default().push(*l);
    }
    let on_disk: HashMap<Id, u64> = repo
        .pack_files()?
        .into_iter()
        .map(|(id, _, len)| (id, len))
        .collect();
    let mut delete: Vec<Id> = Vec::new();
    let mut repack: Vec<Id> = Vec::new();
    // A blob used and kept in some pack that stays: not copied again.
    let mut keep_locs: Vec<Loc> = Vec::new();
    let mut kept_blobs: HashSet<Id> = HashSet::new();
    let mut ids: Vec<&Id> = per_pack.keys().collect();
    ids.sort();
    for pid in &ids {
        let locs = &per_pack[*pid];
        let total: u64 = locs.iter().map(|l| l.entry.end() - l.entry.offset).sum();
        let used_b: u64 = locs
            .iter()
            .filter(|l| used.contains(&l.entry.id))
            .map(|l| l.entry.end() - l.entry.offset)
            .sum();
        if !on_disk.contains_key(*pid) {
            continue;
        }
        if used_b == 0 {
            delete.push(**pid);
        } else if total > 0
            && (total - used_b) as f64 / total as f64 >= threshold
            && total != used_b
        {
            repack.push(**pid);
        } else {
            for l in locs {
                keep_locs.push(*l);
                if used.contains(&l.entry.id) {
                    kept_blobs.insert(l.entry.id);
                }
            }
        }
    }
    let unindexed: Vec<Id> = on_disk
        .keys()
        .filter(|id| !per_pack.contains_key(id))
        .copied()
        .collect();
    let all_blobs: HashSet<Id> = idx.locs().map(|l| l.entry.id).collect();
    r.blobs_kept = all_blobs.iter().filter(|b| used.contains(b)).count() as u64;
    r.blobs_removed = all_blobs.len() as u64 - r.blobs_kept;
    let freed_packs: u64 = delete
        .iter()
        .chain(&repack)
        .chain(&unindexed)
        .map(|id| on_disk.get(id).copied().unwrap_or(0))
        .sum();
    if o.dry_run {
        let mut copied = 0u64;
        for pid in &repack {
            copied += per_pack[pid]
                .iter()
                .filter(|l| used.contains(&l.entry.id))
                .map(|l| l.entry.end() - l.entry.offset)
                .sum::<u64>();
        }
        r.packs_deleted = delete.len() as u64;
        r.packs_repacked = repack.len() as u64;
        r.packs_unindexed_deleted = unindexed.len() as u64;
        r.bytes_freed = freed_packs.saturating_sub(copied);
        r.seconds = start.elapsed().as_secs_f64();
        return Ok(r);
    }
    // 1. Forget snapshots.
    for id in &remove {
        let p = repo.snapshot_path(id);
        fs::remove_file(&p).map_err(|e| crate::io_err(p.display(), e))?;
    }
    if !remove.is_empty() {
        crate::repo::sync_dir(&repo.root.join("snapshots"))?;
    }
    // 2. Copy what is still used out of the packs to rewrite.
    let mut new_locs: Vec<Loc> = Vec::new();
    let mut writer: Option<PackWriter> = None;
    let mut written = 0u64;
    let mut failed_repack: HashSet<Id> = HashSet::new();
    let finish = |w: PackWriter, new_locs: &mut Vec<Loc>| -> Result<u64> {
        let tmp = w.tmp.clone();
        let (id, entries, size) = w.finish()?;
        let dest = pack::pack_path(&repo.root, &id);
        repo.move_into_place(&tmp, &dest)?;
        if let Some(par) = repo.config.parity {
            crate::backup::make_parity(repo, &dest, &id, par)?;
        }
        new_locs.extend(entries.into_iter().map(|e| Loc { pack: id, entry: e }));
        Ok(size)
    };
    let total = repack.len() as u64;
    for (i, pid) in repack.iter().enumerate() {
        if stop() {
            break;
        }
        progress(&Progress {
            phase: "repack",
            done: i as u64,
            total,
        });
        for l in &per_pack[pid] {
            let id = l.entry.id;
            if !used.contains(&id) || kept_blobs.contains(&id) {
                continue;
            }
            let stored = match repo.stored(l).and_then(|s| {
                pack::decompress(l.entry.comp, &s, l.entry.raw_len).and_then(|d| {
                    if Id::of(&d) == id {
                        Ok(s)
                    } else {
                        Err(Error::Corrupt("content does not match its id".into()))
                    }
                })
            }) {
                Ok(s) => s,
                Err(e) => {
                    // Keep the old pack: never lose the last copy.
                    r.warnings.push(format!(
                        "pack {} kept: blob {} cannot be copied ({e})",
                        pid.short(),
                        id.short()
                    ));
                    failed_repack.insert(*pid);
                    break;
                }
            };
            if writer.is_none() {
                writer = Some(PackWriter::create(repo.tmp_path("pack"))?);
            }
            if let Some(w) = writer.as_mut() {
                w.add(id, l.entry.kind, l.entry.comp, l.entry.raw_len, &stored)?;
                kept_blobs.insert(id);
                if w.len() >= repo.config.pack_size {
                    if let Some(w) = writer.take() {
                        finish(w, &mut new_locs)?;
                        written += 1;
                    }
                }
            }
        }
    }
    if let Some(w) = writer.take() {
        if !w.is_empty() {
            finish(w, &mut new_locs)?;
            written += 1;
        } else {
            let _ = fs::remove_file(&w.tmp);
        }
    }
    let stopped = stop();
    // Packs that could not be rewritten (or were not reached) stay.
    let mut done_repack: Vec<Id> = Vec::new();
    for pid in &repack {
        if failed_repack.contains(pid) || stopped {
            keep_locs.extend(per_pack[pid].iter().copied());
        } else {
            done_repack.push(*pid);
        }
    }
    // 3. A new index of everything that stays, then drop the old ones.
    let old_index = repo.index_files()?;
    let new_packs: HashSet<Id> = new_locs.iter().map(|l| l.pack).collect();
    let mut all = keep_locs;
    all.extend(new_locs);
    let new_id = repo.write_index(&all)?;
    for (id, p, _) in old_index {
        if id != new_id {
            let _ = fs::remove_file(p);
        }
    }
    crate::repo::sync_dir(&repo.root.join("index"))?;
    // 4. Delete packs nothing uses any more.
    let gone: Vec<Id> = delete
        .iter()
        .chain(&done_repack)
        .chain(&unindexed)
        .copied()
        .collect();
    let total = gone.len() as u64;
    let mut freed = 0u64;
    for (i, pid) in gone.iter().enumerate() {
        progress(&Progress {
            phase: "delete",
            done: i as u64,
            total,
        });
        let p = pack::pack_path(&repo.root, pid);
        freed += on_disk.get(pid).copied().unwrap_or(0);
        let _ = fs::remove_file(&p);
        let e = pack::parity_path(&repo.root, pid);
        if let Ok(m) = fs::metadata(&e) {
            freed += m.len();
        }
        let _ = fs::remove_file(e);
    }
    repo.forget_handles();
    let new_bytes: u64 = repo
        .pack_files()?
        .iter()
        .filter(|(id, _, _)| new_packs.contains(id))
        .map(|(_, _, len)| *len)
        .sum();
    r.packs_deleted = delete.len() as u64;
    r.packs_repacked = done_repack.len() as u64;
    r.packs_written = written;
    r.packs_unindexed_deleted = unindexed.len() as u64;
    r.bytes_freed = freed.saturating_sub(new_bytes);
    r.seconds = start.elapsed().as_secs_f64();
    if stopped {
        r.warnings
            .push("stopped: some packs were not rewritten; run prune again".into());
    }
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 86_400_000_000_000;

    fn snaps(times: &[i64]) -> Vec<(Id, Snapshot)> {
        times
            .iter()
            .map(|t| {
                let mut s = Snapshot::new(*t, vec!["/a".into()], Id::of(b"t"));
                s.hostname = "h".into();
                (Id::of(&t.to_le_bytes()), s)
            })
            .collect()
    }

    fn kept(d: &[Decision], all: &[(Id, Snapshot)]) -> Vec<i64> {
        let mut v: Vec<i64> = d
            .iter()
            .filter(|d| d.keep)
            .map(|d| all.iter().find(|s| s.0 == d.id).unwrap().1.time_ns)
            .collect();
        v.sort();
        v
    }

    #[test]
    fn retention_rules() {
        // Noon (UTC) of 60 days, two snapshots a day.
        let base = 1_767_225_600_000_000_000i64; // 2026-01-01T00:00:00Z
        let times: Vec<i64> = (0..60)
            .flat_map(|d| {
                [
                    base + d * DAY + DAY / 2,
                    base + d * DAY + DAY / 2 + 3_600_000_000_000,
                ]
            })
            .collect();
        let all = snaps(&times);
        let now = base + 61 * DAY;
        let o = |p: Policy| Options {
            policy: p,
            ..Options::default()
        };
        let d = plan(
            &all,
            &o(Policy {
                last: 3,
                ..Policy::default()
            }),
            now,
        );
        assert_eq!(kept(&d, &all), times[times.len() - 3..].to_vec());
        let d = plan(
            &all,
            &o(Policy {
                daily: 7,
                ..Policy::default()
            }),
            now,
        );
        let k = kept(&d, &all);
        assert_eq!(k.len(), 7);
        // The newest snapshot of each day is kept.
        assert!(k
            .iter()
            .all(|t| (t - base) % DAY == DAY / 2 + 3_600_000_000_000));
        let d = plan(
            &all,
            &o(Policy {
                monthly: 12,
                ..Policy::default()
            }),
            now,
        );
        assert_eq!(kept(&d, &all).len(), 3, "January, February and 1 March");
        let d = plan(
            &all,
            &o(Policy {
                within_days: Some(10),
                ..Policy::default()
            }),
            now,
        );
        assert_eq!(kept(&d, &all).len(), 18);
        let d = plan(
            &all,
            &o(Policy {
                last: 1,
                weekly: 4,
                ..Policy::default()
            }),
            now,
        );
        let k = kept(&d, &all);
        assert!((4..=5).contains(&k.len()), "{}", k.len());
        // A different job is a different group, and --job limits the scope.
        let mut all2 = all.clone();
        all2[0].1.job = Some("x".into());
        let d = plan(
            &all2,
            &o(Policy {
                last: 1,
                ..Policy::default()
            }),
            now,
        );
        assert_eq!(d.iter().filter(|d| d.keep).count(), 2);
        let mut oj = o(Policy {
            last: 1,
            ..Policy::default()
        });
        oj.job = Some("x".into());
        assert_eq!(plan(&all2, &oj, now).len(), 1);
        assert!(Policy::default().is_empty());
    }
}
