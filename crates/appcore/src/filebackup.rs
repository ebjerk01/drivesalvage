// SPDX-License-Identifier: GPL-3.0-or-later
//! File backup jobs as the app shows them: one row per saved job with its
//! last run, next run, health and the last error; a run with progress as
//! [`Update`]s; schedules switched on and off. No toolkit code here; the
//! engine is `drivesalvage_fbackup` (docs/FBACKUP.md).
//!
//! Provenance: original code over `drivesalvage_fbackup::job`.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use drivesalvage_fbackup::format::{local_time, now_ns};
use drivesalvage_fbackup::human_bytes;
use drivesalvage_fbackup::job::{self, Job, RunOutcome};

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

#[cfg(test)]
mod tests {
    use super::*;
    use drivesalvage_fbackup::job::{Status, VerifyAfter};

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
}
