// SPDX-License-Identifier: GPL-3.0-or-later
//! File backup jobs as the app shows them: one row per saved job with its
//! last run, next run, health and the last error; a run with progress as
//! [`Update`]s; schedules switched on and off; a new job; and, for a job's
//! repository, its snapshots, a restore into a new folder, a check (with
//! repair) and retention with a dry run. No toolkit code here; the engine
//! is `drivesalvage_fbackup` (docs/FBACKUP.md).
//!
//! Provenance: original code over `drivesalvage_fbackup` (`job`, `browse`,
//! `restore`, `verify`, `prune`, `repo`).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use drivesalvage_fbackup::format::{local_time, now_ns};
use drivesalvage_fbackup::human_bytes;
use drivesalvage_fbackup::job::{self, Job, RunOutcome, VerifyAfter};
use drivesalvage_fbackup::repo::{InitOptions, Repo};
use drivesalvage_fbackup::{browse, prune, restore, verify};

/// How many snapshots to keep (`prune`'s policy).
pub use drivesalvage_fbackup::prune::Policy;

use crate::{Result, Update};

/// One job, ready to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobRow {
    pub name: String,
    pub repo: String,
    pub sources: Vec<String>,
    /// The calendar expression, or `manual` when no timer is switched on.
    pub schedule: String,
    pub schedule_on: bool,
    /// Local time of the last run's end.
    pub last_run: Option<String>,
    /// `ok`, `partial`, `failed` or `stopped`.
    pub last_result: Option<String>,
    pub next_run: Option<String>,
    /// `never`, `ok`, `partial`, `failed`, `stopped`, `missed` or `running`.
    pub health: &'static str,
    /// One line for people (the error, when there is one).
    pub message: String,
    /// Files and bytes of the last snapshot.
    pub files: u64,
    pub bytes: u64,
    /// The job's timer unit is written (switching it on needs no install).
    pub schedule_installed: bool,
    /// The job's retention, applied after each run.
    pub keep: Option<Policy>,
}

impl JobRow {
    /// Whether the row should draw attention (red or yellow).
    pub fn needs_attention(&self) -> bool {
        matches!(self.health, "failed" | "partial" | "missed")
    }

    /// A short summary line: `ok - last backup 2026-12-23 14:05, 1.2 GiB`.
    pub fn summary(&self) -> String {
        let size = if self.bytes > 0 {
            format!(", {} in {} files", human_bytes(self.bytes), self.files)
        } else {
            String::new()
        };
        format!("{}: {}{size}", self.health, self.message)
    }
}

/// The rows of the jobs in `dir` (pure apart from reading the job files
/// and asking systemd about timers).
pub fn rows_in(dir: &Path, now: i64) -> Vec<JobRow> {
    job::list(dir)
        .into_iter()
        .map(|j| {
            let st = job::load_status(dir, &j.name);
            let sched = job::schedule_state(&j.name);
            let h = job::health(&j, &st, &sched, now);
            let stats = st.last_stats.clone().unwrap_or_default();
            JobRow {
                repo: j.repo.display().to_string(),
                sources: j.paths.iter().map(|p| p.display().to_string()).collect(),
                schedule: if sched.on() {
                    j.schedule.clone().unwrap_or_else(|| "daily".into())
                } else {
                    "manual".into()
                },
                schedule_on: sched.on(),
                last_run: st.last_end_ns.map(local_time),
                last_result: st.last_result.clone(),
                next_run: sched
                    .next_run
                    .filter(|_| sched.on())
                    .map(|s| local_time(s.saturating_mul(1_000_000_000))),
                health: h.state,
                message: h.message,
                files: stats.files,
                bytes: stats.bytes,
                schedule_installed: sched.installed,
                keep: j.keep,
                name: j.name,
            }
        })
        .collect()
}

/// The rows of the user's jobs.
pub fn rows() -> Vec<JobRow> {
    rows_in(&job::jobs_dir(), now_ns())
}

/// Whether any job needs attention, and a line about the first one (for a
/// banner on the start page).
pub fn attention() -> Option<String> {
    rows()
        .into_iter()
        .find(JobRow::needs_attention)
        .map(|r| format!("Backup '{}': {}", r.name, r.message))
}

/// Runs a job now. Progress goes to `update`; `stop` ends it cleanly (no
/// snapshot; the next run reuses what was stored). Alerts are sent when
/// `alerts` (as the timer's runs do).
pub fn run(
    name: &str,
    alerts: bool,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<RunOutcome> {
    let dir = job::jobs_dir();
    let j = Job::load(&dir, name).map_err(|e| e.to_string())?;
    update(Update::Step(format!("Backing up {}", j.name)));
    let stopf = || stop.load(Ordering::Relaxed);
    let mut progress = |p: &drivesalvage_fbackup::backup::Progress| {
        let f =
            (p.bytes_total > 0).then(|| (p.bytes as f64 / p.bytes_total as f64).clamp(0.0, 1.0));
        let line = if p.phase == "scan" {
            "Counting files".to_owned()
        } else {
            format!(
                "{} files, {} ({} new)",
                p.files,
                human_bytes(p.bytes),
                human_bytes(p.bytes_new)
            )
        };
        update(Update::Fraction(f, line));
    };
    Ok(job::run_job(&dir, &j, alerts, true, &stopf, &mut progress))
}

/// A one-line verdict of a run.
pub fn verdict(o: &RunOutcome) -> String {
    match (o.result, &o.backup) {
        ("ok", Some(b)) => format!(
            "Backup '{}' saved: {} files, {} new",
            o.job,
            b.stats.files,
            human_bytes(b.stats.bytes_new)
        ),
        ("partial", Some(b)) => format!(
            "Backup '{}' saved, but {} file(s) could not be read completely",
            o.job, b.errors_total
        ),
        ("stopped", _) => format!("Backup '{}' stopped", o.job),
        _ => format!(
            "Backup '{}' failed: {}",
            o.job,
            o.error.as_deref().unwrap_or("unknown error")
        ),
    }
}

/// Switches a job's timer on or off (it must be installed: `backup schedule
/// install`, or [`install_schedule`]).
pub fn set_schedule(name: &str, on: bool) -> Result<()> {
    job::set_enabled(name, on).map_err(|e| e.to_string())
}

/// Switches a job's schedule on (writing its timer first when there is
/// none) or off. Off by default: nothing is scheduled until the user asks.
pub fn switch_schedule(name: &str, on: bool) -> Result<()> {
    let installed = job::schedule_state(name).installed;
    match (on, installed) {
        (true, false) => install_schedule(name, true),
        (false, false) => Ok(()),
        (_, true) => set_schedule(name, on),
    }
}

/// Writes a job's timer for this program and optionally switches it on.
pub fn install_schedule(name: &str, enable: bool) -> Result<()> {
    let j = Job::load(&job::jobs_dir(), name).map_err(|e| e.to_string())?;
    // The CLI next to the app, else the one on PATH.
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("drivesalvage")))
        .filter(|p| p.exists())
        .unwrap_or_else(|| "/usr/bin/drivesalvage".into());
    job::install(&j, &exe, enable)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

// ------------------------------------------------------------------ run now

/// A finished run, in plain terms (for a page that does not know the
/// engine's types).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ran {
    pub job: String,
    /// `ok`, `partial`, `failed` or `stopped`.
    pub result: String,
    pub verdict: String,
    pub snapshot: Option<String>,
    pub files: u64,
    pub bytes: u64,
    pub bytes_new: u64,
    /// Files and folders that could not be read (the first ones).
    pub unread: Vec<String>,
    pub unread_total: u64,
}

/// [`run`] as a [`Ran`]. The app's own runs send no alerts (the user is
/// watching); the timer's runs do.
pub fn run_now(name: &str, stop: &AtomicBool, update: &mut dyn FnMut(Update)) -> Result<Ran> {
    let o = run(name, false, stop, update)?;
    let b = o.backup.as_ref();
    Ok(Ran {
        job: o.job.clone(),
        result: o.result.to_owned(),
        verdict: verdict(&o),
        snapshot: b.map(|b| b.short_id.clone()),
        files: b.map_or(0, |b| b.stats.files),
        bytes: b.map_or(0, |b| b.stats.bytes),
        bytes_new: b.map_or(0, |b| b.stats.bytes_new),
        unread: b
            .map(|b| {
                b.errors
                    .iter()
                    .take(200)
                    .map(|e| format!("{}: {}", e.path, e.error))
                    .collect()
            })
            .unwrap_or_default(),
        unread_total: b.map_or(0, |b| b.errors_total),
    })
}

// ------------------------------------------------------------------ new job

/// A new job as the page asks for it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewJob {
    pub name: String,
    /// An existing repository, or a new or empty folder for a new one.
    pub repo: PathBuf,
    pub paths: Vec<PathBuf>,
}

/// Why a new job cannot be saved yet, or `None`.
pub fn new_job_problem(n: &NewJob) -> Option<String> {
    if n.name.trim().is_empty() {
        return Some("Give the job a name".into());
    }
    if !job::valid_name(n.name.trim()) {
        return Some("A job name is 1 to 64 letters, digits, '_', '.' or '-' (not first)".into());
    }
    if n.repo.as_os_str().is_empty() {
        return Some("Choose where the backups go (the repository)".into());
    }
    if n.paths.is_empty() {
        return Some("Add the folders to back up".into());
    }
    if n.paths.iter().any(|p| n.repo.starts_with(p)) {
        return Some("The repository cannot be inside a folder it backs up".into());
    }
    None
}

/// Saves a new job in `dir` (never replaces one). The repository is opened,
/// or created (with normal parity) in a new or empty folder. Its schedule
/// stays off. Returns whether a repository was created.
pub fn add_job_in(dir: &Path, n: &NewJob, now: i64) -> Result<bool> {
    if let Some(p) = new_job_problem(n) {
        return Err(p);
    }
    let created = if n.repo.join("config.json").exists() {
        Repo::open(&n.repo).map_err(|e| e.to_string())?;
        false
    } else {
        Repo::init(
            &n.repo,
            &InitOptions {
                parity_roots: Some(32),
                ..InitOptions::default()
            },
        )
        .map_err(|e| e.to_string())?;
        true
    };
    let j = Job {
        name: n.name.trim().to_owned(),
        repo: n.repo.clone(),
        paths: n.paths.clone(),
        exclude: Vec::new(),
        include: Vec::new(),
        one_file_system: false,
        skip_unreadable: true,
        schedule: None,
        keep: None,
        verify: VerifyAfter::Quick,
        tags: Vec::new(),
        created_ns: now,
    };
    j.save(dir, false).map_err(|e| e.to_string())?;
    Ok(created)
}

/// [`add_job_in`] for the user's jobs.
pub fn add_job(n: &NewJob) -> Result<bool> {
    add_job_in(&job::jobs_dir(), n, now_ns())
}

// ---------------------------------------------------------------- snapshots

/// One snapshot of a repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotRow {
    /// The full id (hex): what restore takes.
    pub id: String,
    pub short_id: String,
    pub time_local: String,
    pub job: Option<String>,
    pub paths: Vec<String>,
    pub complete: bool,
    pub errors_total: u64,
    pub files: u64,
    pub bytes: u64,
    pub bytes_new: u64,
}

fn open(repo: &Path) -> Result<Repo> {
    Repo::open(repo).map_err(|e| match e {
        drivesalvage_fbackup::Error::NotFound(_) if !repo.exists() => format!(
            "The repository {} is not there; is the backup disk connected and mounted?",
            repo.display()
        ),
        e => e.to_string(),
    })
}

/// The snapshots of `repo`, newest first (only `job`'s when given), and
/// problems with snapshots that cannot be read.
pub fn snapshots(repo: &Path, job: Option<&str>) -> Result<(Vec<SnapshotRow>, Vec<String>)> {
    let r = open(repo)?;
    let (list, problems) = browse::list(&r).map_err(|e| e.to_string())?;
    let mut rows: Vec<SnapshotRow> = list
        .into_iter()
        .filter(|s| job.is_none() || s.job.as_deref() == job)
        .map(|s| SnapshotRow {
            id: s.id.hex(),
            short_id: s.short_id,
            time_local: s.time_local,
            job: s.job,
            paths: s.paths,
            complete: s.complete,
            errors_total: s.errors_total,
            files: s.files,
            bytes: s.bytes,
            bytes_new: s.bytes_new,
        })
        .collect();
    rows.reverse();
    Ok((rows, problems))
}

// ------------------------------------------------------------------ restore

/// What a restore brought back.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Restored {
    pub target: PathBuf,
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
    pub files_intact: u64,
    /// Files restored with zeros where data was lost: (path, why, bytes).
    pub damaged: Vec<(String, String, u64)>,
    pub skipped: Vec<String>,
    pub warnings: Vec<String>,
}

impl Restored {
    pub fn verdict(&self) -> String {
        if self.damaged.is_empty() {
            format!(
                "Restored {} files ({}) intact into {}",
                self.files,
                human_bytes(self.bytes),
                self.target.display()
            )
        } else {
            format!(
                "Restored {} files into {}: {} intact, {} with lost parts (filled with zeros)",
                self.files,
                self.target.display(),
                self.files_intact,
                self.damaged.len()
            )
        }
    }
}

/// Why `target` cannot take a restore: it must be new, or an empty folder.
pub fn restore_target_problem(target: &Path) -> Option<String> {
    match std::fs::symlink_metadata(target) {
        Err(_) => None,
        Ok(m) if !m.is_dir() => Some(format!("{} is a file, not a folder", target.display())),
        Ok(_) => match std::fs::read_dir(target).map(|mut rd| rd.next().is_none()) {
            Ok(true) => None,
            Ok(false) => Some(format!(
                "{} is not empty: restore goes into a new or empty folder, nothing is overwritten",
                target.display()
            )),
            Err(e) => Some(format!("{}: {e}", target.display())),
        },
    }
}

/// Restores snapshot `id` of `repo` (all of it, or `paths` inside it) into
/// `target`, a new or empty folder. Nothing existing is overwritten.
pub fn restore(
    repo: &Path,
    id: &str,
    paths: &[String],
    target: &Path,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<Restored> {
    if let Some(p) = restore_target_problem(target) {
        return Err(p);
    }
    let r = open(repo)?;
    let (_, snap) = r.find_snapshot(id).map_err(|e| e.to_string())?;
    update(Update::Step(format!("Restoring into {}", target.display())));
    // An empty folder the user chose is used as it is.
    let force = target.is_dir();
    let o = restore::Options {
        paths: paths.to_vec(),
        force,
        no_metadata: false,
    };
    let stopf = || stop.load(Ordering::Relaxed);
    let mut progress = |p: &restore::Progress| {
        let f =
            (p.bytes_total > 0).then(|| (p.bytes as f64 / p.bytes_total as f64).clamp(0.0, 1.0));
        update(Update::Fraction(
            f,
            format!("{} files, {}: {}", p.files, human_bytes(p.bytes), p.current),
        ));
    };
    let rep = restore::restore(&r, &snap, target, &o, &stopf, &mut progress)
        .map_err(|e| e.to_string())?;
    Ok(Restored {
        target: target.to_owned(),
        files: rep.files,
        dirs: rep.dirs,
        bytes: rep.bytes,
        files_intact: rep.files_intact,
        damaged: rep
            .damaged
            .iter()
            .map(|d| {
                let why = match d.cause {
                    "source" => "could not be read when it was backed up",
                    _ => "damaged or missing in the repository",
                };
                (d.path.clone(), why.to_owned(), d.bytes)
            })
            .collect(),
        skipped: rep.skipped,
        warnings: rep.warnings,
    })
}

// ------------------------------------------------------------------- verify

/// What a check found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Verified {
    pub ok: bool,
    pub full: bool,
    pub repair: bool,
    pub snapshots: u64,
    pub packs: u64,
    pub blobs: u64,
    pub bytes_read: u64,
    /// (what, object, detail, repaired).
    pub problems: Vec<(String, String, String, bool)>,
    /// Backed-up files that cannot be restored completely: (snapshot, path).
    pub affected: Vec<(String, String)>,
    pub affected_total: u64,
    pub repaired_packs: u64,
    pub index_rebuilt: bool,
    pub parity_created: u64,
}

impl Verified {
    pub fn verdict(&self) -> String {
        let what = if self.full {
            "Full check"
        } else {
            "Quick check"
        };
        let open = self.problems.iter().filter(|p| !p.3).count();
        let fixed = self.problems.len() - open;
        match (open, fixed) {
            (0, 0) => format!(
                "{what}: the repository is healthy ({} snapshots, {} packs)",
                self.snapshots, self.packs
            ),
            (0, f) => format!("{what}: {f} problem(s) found and repaired"),
            (o, _) if self.repair => format!(
                "{what}: {o} problem(s) could not be repaired; {} file(s) cannot be restored completely",
                self.affected_total
            ),
            (o, _) => format!(
                "{what}: {o} problem(s) found; {} file(s) cannot be restored completely. Check again with Repair on",
                self.affected_total
            ),
        }
    }
}

/// Checks `repo` (quick: index, snapshots and listings; full: every pack
/// read back), and with `repair` repairs what parity and the index allow.
pub fn check(
    repo: &Path,
    full: bool,
    repair: bool,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<Verified> {
    let r = open(repo)?;
    update(Update::Step(
        if full {
            "Reading the whole repository back"
        } else {
            "Checking the index and the snapshots"
        }
        .into(),
    ));
    let stopf = || stop.load(Ordering::Relaxed);
    let mut progress = |p: &verify::Progress| {
        let f = (p.total > 0).then(|| (p.done as f64 / p.total as f64).clamp(0.0, 1.0));
        update(Update::Fraction(
            f,
            format!("{}: {} of {}", p.phase, p.done, p.total),
        ));
    };
    let v = verify::verify(&r, verify::Options { full, repair }, &stopf, &mut progress)
        .map_err(|e| e.to_string())?;
    Ok(Verified {
        ok: v.ok(),
        full,
        repair,
        snapshots: v.snapshots,
        packs: v.packs,
        blobs: v.blobs,
        bytes_read: v.bytes_read,
        problems: v
            .problems
            .iter()
            .map(|p| {
                (
                    p.what.to_owned(),
                    p.object.clone(),
                    p.detail.clone(),
                    p.repaired,
                )
            })
            .collect(),
        affected: v
            .affected
            .iter()
            .map(|a| (a.snapshot.clone(), a.path.clone()))
            .collect(),
        affected_total: v.affected_total,
        repaired_packs: v.repaired_packs,
        index_rebuilt: v.index_rebuilt,
        parity_created: v.parity_created,
    })
}

// -------------------------------------------------------------------- prune

/// One snapshot's fate in a prune: (short id, time, kept, why).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub short_id: String,
    pub time_local: String,
    pub keep: bool,
    pub reasons: Vec<String>,
}

/// What a prune did (or, as a dry run, would do).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pruned {
    pub dry_run: bool,
    pub decisions: Vec<Decision>,
    pub kept: u64,
    pub removed: u64,
    pub bytes_freed: u64,
    pub warnings: Vec<String>,
}

impl Pruned {
    pub fn verdict(&self) -> String {
        if self.dry_run {
            format!(
                "Dry run: {} snapshot(s) would be kept and {} removed, freeing about {}. Nothing was changed.",
                self.kept,
                self.removed,
                human_bytes(self.bytes_freed)
            )
        } else {
            format!(
                "Kept {} snapshot(s), removed {}, freed {}",
                self.kept,
                self.removed,
                human_bytes(self.bytes_freed)
            )
        }
    }
}

/// A policy for people: "7 daily, 4 weekly, 12 monthly".
pub fn policy_words(p: &Policy) -> String {
    let mut v = Vec::new();
    for (n, w) in [
        (p.last, "last"),
        (p.hourly, "hourly"),
        (p.daily, "daily"),
        (p.weekly, "weekly"),
        (p.monthly, "monthly"),
        (p.yearly, "yearly"),
    ] {
        if n > 0 {
            v.push(format!("{n} {w}"));
        }
    }
    if let Some(d) = p.within_days {
        v.push(format!("all of the last {d} days"));
    }
    if v.is_empty() {
        "keep everything".into()
    } else {
        v.join(", ")
    }
}

/// Applies `policy` to `job`'s snapshots in `repo` (all snapshots without
/// a job). A dry run changes nothing.
pub fn prune(
    repo: &Path,
    job: Option<&str>,
    policy: Policy,
    dry_run: bool,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<Pruned> {
    let r = open(repo)?;
    update(Update::Step(if dry_run {
        "Working out what would be removed".into()
    } else {
        "Removing snapshots and freeing space".into()
    }));
    let o = prune::Options {
        policy,
        job: job.map(str::to_owned),
        dry_run,
        repack_threshold: None,
    };
    let stopf = || stop.load(Ordering::Relaxed);
    let mut progress = |p: &prune::Progress| {
        let f = (p.total > 0).then(|| (p.done as f64 / p.total as f64).clamp(0.0, 1.0));
        update(Update::Fraction(
            f,
            format!("{}: {} of {}", p.phase, p.done, p.total),
        ));
    };
    let rep = prune::prune(&r, &o, true, &stopf, &mut progress).map_err(|e| e.to_string())?;
    let mut decisions: Vec<Decision> = rep
        .decisions
        .iter()
        .map(|d| Decision {
            short_id: d.short_id.clone(),
            time_local: d.time_local.clone(),
            keep: d.keep,
            reasons: d.reasons.clone(),
        })
        .collect();
    decisions.sort_by(|a, b| b.time_local.cmp(&a.time_local));
    Ok(Pruned {
        dry_run: rep.dry_run,
        decisions,
        kept: rep.snapshots_kept,
        removed: rep.snapshots_removed,
        bytes_freed: rep.bytes_freed,
        warnings: rep.warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivesalvage_fbackup::job::Status;

    #[test]
    fn rows_show_health() {
        let dir = std::env::temp_dir().join(format!("ds-appcore-fbackup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let j = Job {
            name: "photos".into(),
            repo: "/backup/repo".into(),
            paths: vec!["/home/u/Photos".into()],
            exclude: Vec::new(),
            include: Vec::new(),
            one_file_system: false,
            skip_unreadable: true,
            schedule: None,
            keep: None,
            verify: VerifyAfter::Quick,
            tags: Vec::new(),
            created_ns: 1,
        };
        j.save(&dir, false).unwrap();
        let r = &rows_in(&dir, 10)[0];
        assert_eq!((r.health, r.schedule.as_str()), ("never", "manual"));
        assert!(!r.needs_attention());
        let st = Status {
            last_result: Some("failed".into()),
            last_error: Some("the repository /backup/repo is not there".into()),
            last_end_ns: Some(5),
            ..Status::default()
        };
        job::save_status(&dir, "photos", &st).unwrap();
        let r = &rows_in(&dir, 10)[0];
        assert_eq!(r.health, "failed");
        assert!(r.needs_attention());
        assert!(r.summary().contains("is not there"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A new job, a backup, the snapshot list, a restore into a new folder
    /// (byte-equal), a check, a dry-run prune and a prune, all on files in
    /// a scratch folder. No timer is touched.
    #[test]
    fn new_job_backup_restore_check_and_prune() {
        let base = std::env::temp_dir().join(format!("ds-appcore-fb-flow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        std::fs::create_dir_all(src.join("a/b")).unwrap();
        std::fs::write(src.join("a/b/one.txt"), b"one").unwrap();
        std::fs::write(src.join("two.bin"), vec![7u8; 70_000]).unwrap();
        std::fs::write(src.join("empty"), b"").unwrap();
        let jobs = base.join("jobs");
        let repo = base.join("repo");
        let mut n = NewJob {
            name: "-bad".into(),
            repo: repo.clone(),
            paths: vec![src.clone()],
        };
        assert!(new_job_problem(&n).unwrap().contains("name"));
        n.name = "docs".into();
        n.repo = src.join("inside");
        assert!(new_job_problem(&n).unwrap().contains("inside"));
        n.repo = repo.clone();
        assert!(add_job_in(&jobs, &n, 1).unwrap());
        assert!(add_job_in(&jobs, &n, 1).is_err(), "never replaces a job");
        let j = Job::load(&jobs, "docs").unwrap();
        assert!(j.schedule.is_none());
        // Back up through the engine directly (run() reads the user's jobs).
        let stop = AtomicBool::new(false);
        let out = job::run_job(&jobs, &j, false, true, &|| false, &mut |_| {});
        assert_eq!(out.result, "ok", "{:?}", out.error);
        let (snaps, problems) = snapshots(&repo, Some("docs")).unwrap();
        assert!(problems.is_empty());
        assert_eq!(snaps.len(), 1);
        assert!(snaps[0].complete);
        assert!(snapshots(&repo, Some("other")).unwrap().0.is_empty());
        // Restore refuses a non-empty folder, takes a new one.
        assert!(restore_target_problem(&src).unwrap().contains("not empty"));
        let mut ups = 0;
        assert!(restore(&repo, &snaps[0].id, &[], &src, &stop, &mut |_| ups += 1).is_err());
        let out_dir = base.join("restored");
        let r = restore(&repo, &snaps[0].id, &[], &out_dir, &stop, &mut |_| ups += 1).unwrap();
        assert!(r.damaged.is_empty());
        assert!(r.verdict().contains("intact"));
        let back = out_dir.join("src");
        assert_eq!(std::fs::read(back.join("a/b/one.txt")).unwrap(), b"one");
        assert_eq!(std::fs::read(back.join("two.bin")).unwrap().len(), 70_000);
        assert!(back.join("empty").exists());
        // An empty chosen folder is fine too.
        let empty = base.join("empty-target");
        std::fs::create_dir_all(&empty).unwrap();
        restore(
            &repo,
            &snaps[0].id,
            &["src/a".into()],
            &empty,
            &stop,
            &mut |_| {},
        )
        .unwrap();
        assert!(empty.join("src/a/b/one.txt").exists());
        // Check, then prune.
        let v = check(&repo, true, false, &stop, &mut |_| {}).unwrap();
        assert!(v.ok, "{:?}", v.problems);
        assert!(v.verdict().contains("healthy"));
        let p = Policy {
            last: 1,
            ..Policy::default()
        };
        assert_eq!(policy_words(&p), "1 last");
        let d = prune(&repo, Some("docs"), p, true, &stop, &mut |_| {}).unwrap();
        assert!(d.dry_run && d.decisions.len() == 1 && d.decisions[0].keep);
        assert!(d.verdict().contains("Nothing was changed"));
        let d = prune(&repo, Some("docs"), p, false, &stop, &mut |_| {}).unwrap();
        assert_eq!((d.kept, d.removed), (1, 0));
        assert!(prune(&repo, None, Policy::default(), true, &stop, &mut |_| {}).is_err());
        assert!(ups > 0);
        assert!(snapshots(&base.join("gone"), None)
            .unwrap_err()
            .contains("not there"));
        let _ = std::fs::remove_dir_all(&base);
    }
}
