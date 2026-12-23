// SPDX-License-Identifier: GPL-3.0-or-later
//! Saved backup jobs, their last result, their health, and their
//! schedules as systemd **user** timers.
//!
//! A job is `backup-jobs/NAME.json` in the drivesalvage configuration
//! folder (`$XDG_CONFIG_HOME/drivesalvage`, shared with the app's
//! settings and alerts); its last result is `backup-jobs/NAME.status.json`.
//! A schedule is a pair of units in `$XDG_CONFIG_HOME/systemd/user`
//! (`drivesalvage-backup-NAME.service` and `.timer`) that runs
//! `drivesalvage backup job run NAME --alert`. Installing a schedule does
//! not switch it on; enabling it does (`systemctl --user enable --now`).
//! A failed, incomplete or missed backup raises an alert through the
//! user's alert settings (`drivesalvage alert`).
//!
//! Provenance: original code. Unit files after systemd.service(5),
//! systemd.timer(5) and systemd.unit(5) (specifier `%` escaping, quoting
//! in `ExecStart=`); calendar expressions are checked and stepped with
//! `systemd-analyze calendar` (black box, systemd-analyze(1)); the folder
//! layout after the XDG Base Directory Specification 0.8.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::backup::{self, Hooks, Parent};
use crate::format::now_ns;
use crate::glob::Filter;
use crate::prune::{self, Policy};
use crate::repo::Repo;
use crate::snapshot::Stats;
use crate::source::LocalFs;
use crate::verify;
use crate::{Error, Result};

/// Runs another program instead of `systemctl` (tests).
pub const ENV_SYSTEMCTL: &str = "DRIVESALVAGE_SYSTEMCTL";
/// Runs another program instead of `systemd-analyze` (tests).
pub const ENV_ANALYZE: &str = "DRIVESALVAGE_SYSTEMD_ANALYZE";

/// What to check after a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VerifyAfter {
    None,
    /// Index, snapshots and folder listings (fast).
    #[default]
    Quick,
    /// Read everything back.
    Full,
}

fn yes() -> bool {
    true
}

/// A saved backup job.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub name: String,
    pub repo: PathBuf,
    pub paths: Vec<PathBuf>,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub include: Vec<String>,
    #[serde(default)]
    pub one_file_system: bool,
    /// Record unreadable files instead of failing (on by default for jobs:
    /// an unattended backup should save what it can).
    #[serde(default = "yes")]
    pub skip_unreadable: bool,
    /// systemd calendar expression (`daily`, `Mon..Fri 18:00`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,
    /// Retention applied after each successful run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep: Option<Policy>,
    #[serde(default)]
    pub verify: VerifyAfter,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// When the job was saved (ns), for "missed" before a first run.
    #[serde(default)]
    pub created_ns: i64,
}

/// The last run of a job.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Status {
    pub last_start_ns: Option<i64>,
    pub last_end_ns: Option<i64>,
    /// `ok`, `partial` (some files unreadable), `failed` or `stopped`.
    pub last_result: Option<String>,
    pub last_error: Option<String>,
    pub last_snapshot: Option<String>,
    pub last_ok_ns: Option<i64>,
    pub last_stats: Option<Stats>,
    /// A missed-backup alert was sent at this time (reset by a good run).
    pub missed_alert_ns: Option<i64>,
    /// The process running the job now (cleared at the end).
    pub running_pid: Option<u32>,
}

/// The configuration folder of jobs.
pub fn jobs_dir() -> PathBuf {
    drivesalvage_notify::config::dir().join("backup-jobs")
}

/// A job name is also part of unit and file names: 1 to 64 of
/// `A-Z a-z 0-9 _ . -`, not starting with `.` or `-`.
pub fn valid_name(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && !s.starts_with(['.', '-'])
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
}

fn check_name(s: &str) -> Result<()> {
    if valid_name(s) {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "job name '{s}': 1 to 64 letters, digits, '_', '.' or '-' (not first)"
        )))
    }
}

fn job_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.json"))
}

fn status_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.status.json"))
}

fn write_json<T: Serialize>(p: &Path, v: &T) -> Result<()> {
    let dir = p
        .parent()
        .ok_or_else(|| Error::Invalid("bad path".into()))?;
    fs::create_dir_all(dir).map_err(|e| crate::io_err(dir.display(), e))?;
    let tmp = p.with_extension(format!("tmp{}", std::process::id()));
    let mut b = serde_json::to_vec_pretty(v).unwrap_or_default();
    b.push(b'\n');
    fs::write(&tmp, &b)
        .and_then(|_| fs::rename(&tmp, p))
        .map_err(|e| crate::io_err(p.display(), e))
}

impl Job {
    /// Checks a job before it is saved.
    pub fn validate(&self) -> Result<()> {
        check_name(&self.name)?;
        if self.paths.is_empty() {
            return Err(Error::Invalid(
                "a job needs folders or files to back up".into(),
            ));
        }
        if !self.repo.is_absolute() || self.paths.iter().any(|p| !p.is_absolute()) {
            return Err(Error::Invalid(
                "a job needs absolute paths (it runs from a timer)".into(),
            ));
        }
        Filter::new(&self.include, &self.exclude).map_err(Error::Invalid)?;
        if let Some(c) = &self.schedule {
            check_calendar(c)?;
        }
        Ok(())
    }

    /// Saves the job in `dir` (see [`jobs_dir`]); `replace` allows
    /// overwriting a job of that name.
    pub fn save(&self, dir: &Path, replace: bool) -> Result<()> {
        self.validate()?;
        let p = job_path(dir, &self.name);
        if p.exists() && !replace {
            return Err(Error::Exists(format!("job '{}'", self.name)));
        }
        write_json(&p, self)
    }

    pub fn load(dir: &Path, name: &str) -> Result<Job> {
        check_name(name)?;
        let p = job_path(dir, name);
        let b = fs::read(&p).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Error::NotFound(format!(
                    "no backup job '{name}' (see `drivesalvage backup job list`)"
                ))
            } else {
                crate::io_err(p.display(), e)
            }
        })?;
        serde_json::from_slice(&b).map_err(|e| Error::Corrupt(format!("{}: {e}", p.display())))
    }

    /// The backup options of the job.
    pub fn options(&self) -> Result<backup::Options> {
        Ok(backup::Options {
            paths: self.paths.clone(),
            filter: Filter::new(&self.include, &self.exclude).map_err(Error::Invalid)?,
            one_file_system: self.one_file_system,
            skip_unreadable: self.skip_unreadable,
            tags: self.tags.clone(),
            job: Some(self.name.clone()),
            parent: Parent::Auto,
            scan: true,
        })
    }
}

/// Every saved job, by name; unreadable job files are skipped.
pub fn list(dir: &Path) -> Vec<Job> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.filter_map(|e| e.ok()) {
            let n = e.file_name().to_string_lossy().into_owned();
            if let Some(name) = n.strip_suffix(".json") {
                if !name.ends_with(".status") {
                    if let Ok(j) = Job::load(dir, name) {
                        out.push(j);
                    }
                }
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Removes a job and its status (not its schedule; see [`uninstall`]).
pub fn remove(dir: &Path, name: &str) -> Result<()> {
    check_name(name)?;
    let p = job_path(dir, name);
    fs::remove_file(&p).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Error::NotFound(format!("no backup job '{name}'"))
        } else {
            crate::io_err(p.display(), e)
        }
    })?;
    let _ = fs::remove_file(status_path(dir, name));
    Ok(())
}

pub fn load_status(dir: &Path, name: &str) -> Status {
    fs::read(status_path(dir, name))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn save_status(dir: &Path, name: &str, s: &Status) -> Result<()> {
    write_json(&status_path(dir, name), s)
}

// ---------------------------------------------------------------- schedules

/// The base name of a job's units.
pub fn unit_base(name: &str) -> String {
    format!("drivesalvage-backup-{name}")
}

/// Where user units go (`$XDG_CONFIG_HOME/systemd/user`).
pub fn units_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"))
        .join("systemd")
        .join("user")
}

fn tool(env: &str, default: &str, args: &[&str]) -> Result<String> {
    let prog = std::env::var(env).unwrap_or_else(|_| default.into());
    let o = Command::new(&prog)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Error::Io(format!("cannot run {prog}: {e}")))?;
    let out = String::from_utf8_lossy(&o.stdout).trim().to_owned();
    if o.status.success() {
        Ok(out)
    } else {
        let err = String::from_utf8_lossy(&o.stderr).trim().to_owned();
        Err(Error::Io(if err.is_empty() { out } else { err }))
    }
}

/// `systemctl --user ARGS`.
pub fn systemctl(args: &[&str]) -> Result<String> {
    let mut a = vec!["--user"];
    a.extend_from_slice(args);
    tool(ENV_SYSTEMCTL, "systemctl", &a)
}

/// Checks a calendar expression: no control characters, and
/// `systemd-analyze calendar` accepts it (when it is installed).
pub fn check_calendar(c: &str) -> Result<()> {
    if c.trim().is_empty() || c.chars().any(char::is_control) || c.len() > 200 {
        return Err(Error::Invalid(format!(
            "schedule '{c}': not a calendar expression"
        )));
    }
    match tool(ENV_ANALYZE, "systemd-analyze", &["calendar", c]) {
        Ok(_) => Ok(()),
        Err(Error::Io(e)) if e.starts_with("cannot run") => Ok(()),
        Err(e) => Err(Error::Invalid(format!(
            "schedule '{c}': systemd does not accept it ({e}); try daily, weekly, \
             'Mon..Fri 18:00' or '*-*-* 02:30'"
        ))),
    }
}

/// The time between two runs of a calendar expression, in seconds: known
/// words directly, others from `systemd-analyze calendar --iterations=2`;
/// one day when it cannot be told.
pub fn interval_secs(c: &str) -> i64 {
    match c.trim() {
        "minutely" => return 60,
        "hourly" => return 3600,
        "daily" => return 86_400,
        "weekly" => return 7 * 86_400,
        "monthly" => return 31 * 86_400,
        "quarterly" => return 92 * 86_400,
        "semiannually" => return 183 * 86_400,
        "yearly" | "annually" => return 366 * 86_400,
        _ => {}
    }
    let Ok(out) = tool(
        ENV_ANALYZE,
        "systemd-analyze",
        &["calendar", "--iterations=2", c],
    ) else {
        return 86_400;
    };
    // Lines like "(in UTC): Wed 2026-12-23 23:00:00 UTC".
    let times: Vec<i64> = out
        .lines()
        .filter_map(|l| l.trim().strip_prefix("(in UTC):"))
        .filter_map(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            let s = format!("{}T{}Z", w.get(1)?, w.get(2)?);
            s.parse::<jiff::Timestamp>().ok().map(|t| t.as_second())
        })
        .collect();
    match times.as_slice() {
        [a, b, ..] if b > a => b - a,
        _ => 86_400,
    }
}

/// Quotes a word for `ExecStart=` (systemd.service(5)): `%` doubled,
/// double quotes around anything with spaces, quotes or backslashes.
pub fn exec_word(s: &str) -> String {
    let s = s.replace('%', "%%");
    if s.is_empty()
        || s.chars()
            .any(|c| c.is_whitespace() || c == '"' || c == '\\' || c == '\'')
    {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        s
    }
}

/// The service unit of a job.
pub fn service_text(name: &str, exe: &Path) -> String {
    format!(
        "# Written by `drivesalvage backup schedule install` (docs/FBACKUP.md).\n\
         [Unit]\n\
         Description=drivesalvage: file backup job {name}\n\
         Documentation=man:drivesalvage(1)\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         ExecStart={} backup job run {name} --alert --wait --progress none\n\
         Nice=10\n\
         IOSchedulingClass=idle\n\
         NoNewPrivileges=yes\n",
        exec_word(&exe.to_string_lossy())
    )
}

/// The timer unit of a job.
pub fn timer_text(name: &str, calendar: &str) -> String {
    format!(
        "# Written by `drivesalvage backup schedule install` (docs/FBACKUP.md).\n\
         # Off until enabled: drivesalvage backup schedule enable {name}\n\
         [Unit]\n\
         Description=drivesalvage: schedule of file backup job {name}\n\
         \n\
         [Timer]\n\
         OnCalendar={calendar}\n\
         Persistent=true\n\
         AccuracySec=1min\n\
         \n\
         [Install]\n\
         WantedBy=timers.target\n"
    )
}

/// A job's schedule as systemd sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ScheduleState {
    pub installed: bool,
    /// `enabled`, `disabled`, ... (systemctl is-enabled).
    pub enabled: String,
    /// `active` while waiting for the next run.
    pub active: String,
    /// Next run (Unix seconds), when the timer is on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_run: Option<i64>,
}

impl ScheduleState {
    pub fn on(&self) -> bool {
        self.enabled == "enabled"
    }
}

fn word(r: Result<String>) -> String {
    let s = match r {
        Ok(s) => s,
        Err(Error::Io(s)) => s,
        Err(e) => e.to_string(),
    };
    s.lines()
        .next()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .unwrap_or("unknown")
        .to_owned()
}

/// The state of a job's timer.
pub fn schedule_state(name: &str) -> ScheduleState {
    let timer = format!("{}.timer", unit_base(name));
    let installed = units_dir().join(&timer).exists();
    if !installed {
        return ScheduleState::default();
    }
    let enabled = word(systemctl(&["is-enabled", &timer]));
    let active = word(systemctl(&["is-active", &timer]));
    let next_run = systemctl(&[
        "show",
        "-P",
        "NextElapseUSecRealtime",
        "--timestamp=unix",
        &timer,
    ])
    .ok()
    .and_then(|s| s.trim().trim_start_matches('@').parse::<i64>().ok());
    ScheduleState {
        installed,
        enabled,
        active,
        next_run,
    }
}

/// Writes the job's units (its `schedule`, else daily) and reloads systemd.
/// The timer stays off unless `enable`.
pub fn install(job: &Job, exe: &Path, enable: bool) -> Result<PathBuf> {
    check_name(&job.name)?;
    let cal = job.schedule.clone().unwrap_or_else(|| "daily".into());
    check_calendar(&cal)?;
    let dir = units_dir();
    fs::create_dir_all(&dir).map_err(|e| crate::io_err(dir.display(), e))?;
    let base = unit_base(&job.name);
    let svc = dir.join(format!("{base}.service"));
    let tim = dir.join(format!("{base}.timer"));
    fs::write(&svc, service_text(&job.name, exe)).map_err(|e| crate::io_err(svc.display(), e))?;
    fs::write(&tim, timer_text(&job.name, &cal)).map_err(|e| crate::io_err(tim.display(), e))?;
    systemctl(&["daemon-reload"])?;
    if enable {
        set_enabled(&job.name, true)?;
    }
    Ok(tim)
}

/// Switches a job's timer on (`enable --now`) or off (`disable --now`).
pub fn set_enabled(name: &str, on: bool) -> Result<()> {
    check_name(name)?;
    let timer = format!("{}.timer", unit_base(name));
    if !units_dir().join(&timer).exists() {
        return Err(Error::NotFound(format!(
            "job '{name}' has no schedule; install one with `backup schedule install {name}`"
        )));
    }
    let verb = if on { "enable" } else { "disable" };
    systemctl(&[verb, "--now", &timer])
        .map(|_| ())
        .map_err(|e| Error::Io(format!("systemctl --user {verb} --now {timer}: {e}")))
}

/// Switches the timer off and removes the job's units.
pub fn uninstall(name: &str) -> Result<bool> {
    check_name(name)?;
    let base = unit_base(name);
    let dir = units_dir();
    let timer = format!("{base}.timer");
    if !dir.join(&timer).exists() && !dir.join(format!("{base}.service")).exists() {
        return Ok(false);
    }
    let _ = systemctl(&["disable", "--now", &timer]);
    for ext in ["timer", "service"] {
        let p = dir.join(format!("{base}.{ext}"));
        if p.exists() {
            fs::remove_file(&p).map_err(|e| crate::io_err(p.display(), e))?;
        }
    }
    let _ = systemctl(&["daemon-reload"]);
    Ok(true)
}

// ------------------------------------------------------------------- health

/// How a job is doing, for people and the app.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Health {
    /// `never` (not run yet), `ok`, `partial`, `failed`, `stopped`,
    /// `missed` (scheduled, but no good backup for too long) or `running`.
    pub state: &'static str,
    pub message: String,
}

/// The health of a job (pure; `now` in ns).
pub fn health(job: &Job, st: &Status, sched: &ScheduleState, now: i64) -> Health {
    let pid_alive = st
        .running_pid
        .is_some_and(|p| Path::new(&format!("/proc/{p}")).exists());
    if pid_alive {
        return Health {
            state: "running",
            message: "a backup is running".into(),
        };
    }
    if sched.on() {
        let cal = job.schedule.as_deref().unwrap_or("daily");
        // Two runs missed, plus an hour of slack.
        let late = (2 * interval_secs(cal) + 3600) * 1_000_000_000;
        let since = st.last_ok_ns.unwrap_or(job.created_ns);
        if since > 0 && now - since > late {
            return Health {
                state: "missed",
                message: format!(
                    "no successful backup since {} (schedule: {cal}); is the backup disk connected?",
                    if st.last_ok_ns.is_some() {
                        crate::format::local_time(since)
                    } else {
                        "the job was created".into()
                    }
                ),
            };
        }
    }
    match st.last_result.as_deref() {
        None => Health {
            state: "never",
            message: "not run yet".into(),
        },
        Some("ok") => Health {
            state: "ok",
            message: format!(
                "last backup {}",
                crate::format::local_time(st.last_end_ns.unwrap_or(0))
            ),
        },
        Some("partial") => Health {
            state: "partial",
            message: st
                .last_error
                .clone()
                .unwrap_or_else(|| "some files could not be read".into()),
        },
        Some("stopped") => Health {
            state: "stopped",
            message: "the last backup was stopped before it finished".into(),
        },
        Some(_) => Health {
            state: "failed",
            message: st.last_error.clone().unwrap_or_else(|| "failed".into()),
        },
    }
}

// ---------------------------------------------------------------------- run

/// What a job run did.
#[derive(Debug, Clone, Serialize)]
pub struct RunOutcome {
    pub job: String,
    /// `ok`, `partial`, `failed` or `stopped`.
    pub result: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup: Option<backup::Report>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prune: Option<prune::Report>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verify: Option<verify::Report>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub alerts: Vec<drivesalvage_notify::Outcome>,
}

fn alert(
    event: drivesalvage_notify::Event,
    title: String,
    msg: String,
    repo: &Path,
) -> Vec<drivesalvage_notify::Outcome> {
    let a = drivesalvage_notify::Alert::new(event, title, msg).library(repo.display().to_string());
    drivesalvage_notify::send(&drivesalvage_notify::config::dir(), &a)
}

/// Runs a saved job: backup, then retention and a check if the job asks
/// for them; records the result; with `send_alerts`, alerts on failure or
/// an incomplete backup, and on other jobs that missed their schedule.
pub fn run_job(
    dir: &Path,
    job: &Job,
    send_alerts: bool,
    wait: bool,
    stop: &(dyn Fn() -> bool + Sync),
    progress: &mut dyn FnMut(&backup::Progress),
) -> RunOutcome {
    let mut st = load_status(dir, &job.name);
    st.last_start_ns = Some(now_ns());
    st.running_pid = Some(std::process::id());
    let _ = save_status(dir, &job.name, &st);
    let mut out = RunOutcome {
        job: job.name.clone(),
        result: "failed",
        backup: None,
        prune: None,
        verify: None,
        error: None,
        alerts: Vec::new(),
    };
    let r = (|| -> Result<()> {
        let repo = Repo::open(&job.repo).map_err(|e| match e {
            Error::NotFound(_) if !job.repo.exists() => Error::NotFound(format!(
                "the repository {} is not there; is the backup disk connected and mounted?",
                job.repo.display()
            )),
            e => e,
        })?;
        let o = job.options()?;
        let rep = backup::run(
            &repo,
            &o,
            &mut Hooks {
                stop,
                progress,
                source: &LocalFs,
            },
            wait,
        )?;
        let complete = rep.complete;
        out.backup = Some(rep);
        if let Some(p) = job.keep.filter(|p| !p.is_empty()) {
            let po = prune::Options {
                policy: p,
                job: Some(job.name.clone()),
                ..prune::Options::default()
            };
            out.prune = Some(prune::prune(&repo, &po, true, stop, &mut |_| {})?);
        }
        if job.verify != VerifyAfter::None {
            let vo = verify::Options {
                full: job.verify == VerifyAfter::Full,
                repair: false,
            };
            let v = verify::verify(&repo, vo, stop, &mut |_| {})?;
            let ok = v.ok();
            let first = v
                .problems
                .first()
                .map(|p| format!("{} {}: {}", p.what, p.object, p.detail));
            out.verify = Some(v);
            if !ok {
                return Err(Error::Corrupt(format!(
                    "the check after the backup found problems in the repository ({}); \
                     run `drivesalvage backup verify --full --repair {}`",
                    first.unwrap_or_default(),
                    job.repo.display()
                )));
            }
        }
        out.result = if complete { "ok" } else { "partial" };
        Ok(())
    })();
    let now = now_ns();
    st.last_end_ns = Some(now);
    st.running_pid = None;
    match &r {
        Ok(()) => {
            st.last_snapshot = out.backup.as_ref().map(|b| b.snapshot.hex());
            st.last_stats = out.backup.as_ref().map(|b| b.stats.clone());
            st.last_ok_ns = Some(now);
            st.missed_alert_ns = None;
            st.last_error = None;
            if out.result == "partial" {
                let b = out.backup.as_ref();
                st.last_error = Some(format!(
                    "{} file(s) or folder(s) could not be read completely (first: {})",
                    b.map_or(0, |b| b.errors_total),
                    b.and_then(|b| b.errors.first())
                        .map(|e| format!("{}: {}", e.path, e.error))
                        .unwrap_or_default()
                ));
            }
        }
        Err(Error::Cancelled) => {
            out.result = "stopped";
            st.last_error = Some("stopped".into());
        }
        Err(e) => {
            out.result = "failed";
            out.error = Some(e.to_string());
            st.last_error = Some(e.to_string());
        }
    }
    st.last_result = Some(out.result.into());
    let _ = save_status(dir, &job.name, &st);
    if send_alerts {
        use drivesalvage_notify::Event;
        match out.result {
            "failed" => out.alerts.extend(alert(
                Event::BackupFailed,
                format!("Backup '{}' failed", job.name),
                st.last_error.clone().unwrap_or_default(),
                &job.repo,
            )),
            "partial" => out.alerts.extend(alert(
                Event::BackupFailed,
                format!("Backup '{}' is incomplete", job.name),
                format!(
                    "{} Everything else was backed up. If the source disk is failing, \
                     rescue it with drivesalvage.",
                    st.last_error.clone().unwrap_or_default()
                ),
                &job.repo,
            )),
            _ => {}
        }
        out.alerts.extend(check_missed(dir, now, true));
    }
    out
}

/// Alerts once for each scheduled job that missed its backups (with
/// `send`); returns what the alert sinks did.
pub fn check_missed(dir: &Path, now: i64, send: bool) -> Vec<drivesalvage_notify::Outcome> {
    let mut out = Vec::new();
    for j in list(dir) {
        let mut st = load_status(dir, &j.name);
        let sched = schedule_state(&j.name);
        let h = health(&j, &st, &sched, now);
        if h.state != "missed" || st.missed_alert_ns.is_some() {
            continue;
        }
        if send {
            out.extend(alert(
                drivesalvage_notify::Event::BackupMissed,
                format!("Backup '{}' is overdue", j.name),
                h.message,
                &j.repo,
            ));
        }
        st.missed_alert_ns = Some(now);
        let _ = save_status(dir, &j.name, &st);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    fn job(name: &str) -> Job {
        Job {
            name: name.into(),
            repo: "/r".into(),
            paths: vec!["/src".into()],
            exclude: vec!["*.tmp".into()],
            include: Vec::new(),
            one_file_system: true,
            skip_unreadable: true,
            schedule: Some("daily".into()),
            keep: Some(Policy {
                daily: 7,
                ..Policy::default()
            }),
            verify: VerifyAfter::Quick,
            tags: Vec::new(),
            created_ns: 1,
        }
    }

    #[test]
    fn names_units_and_quoting() {
        assert!(valid_name("photos"));
        assert!(valid_name("Photos_2.x-y"));
        for bad in ["", ".x", "-x", "a b", "a/b", "æ", &"x".repeat(65)] {
            assert!(!valid_name(bad), "{bad}");
        }
        assert_eq!(exec_word("/usr/bin/drivesalvage"), "/usr/bin/drivesalvage");
        assert_eq!(exec_word("/opt/My Apps/ds"), "\"/opt/My Apps/ds\"");
        assert_eq!(exec_word("/x/100%"), "/x/100%%");
        let s = service_text("photos", Path::new("/usr/bin/drivesalvage"));
        assert!(s.contains("ExecStart=/usr/bin/drivesalvage backup job run photos --alert"));
        let t = timer_text("photos", "Mon..Fri 18:00");
        assert!(t.contains("OnCalendar=Mon..Fri 18:00\n"));
        assert!(t.contains("Persistent=true"));
        assert!(check_calendar("daily\nExecStart=x").is_err());
        assert_eq!(interval_secs("weekly"), 7 * 86_400);
    }

    #[test]
    fn save_load_list_status_health() {
        let d = TempDir::new("jobs");
        let j = job("photos");
        j.save(d.path(), false).unwrap();
        assert!(matches!(j.save(d.path(), false), Err(Error::Exists(_))));
        j.save(d.path(), true).unwrap();
        assert_eq!(Job::load(d.path(), "photos").unwrap(), j);
        let mut rel = job("rel");
        rel.paths = vec!["src".into()];
        assert!(rel.save(d.path(), false).is_err());
        let mut st = Status::default();
        save_status(d.path(), "photos", &st).unwrap();
        assert_eq!(list(d.path()).len(), 1);
        let off = ScheduleState::default();
        let on = ScheduleState {
            installed: true,
            enabled: "enabled".into(),
            active: "active".into(),
            next_run: None,
        };
        let day = 86_400_000_000_000i64;
        assert_eq!(health(&j, &st, &off, 10 * day).state, "never");
        assert_eq!(health(&j, &st, &on, 10 * day).state, "missed");
        st.last_result = Some("ok".into());
        st.last_ok_ns = Some(9 * day);
        st.last_end_ns = Some(9 * day);
        assert_eq!(health(&j, &st, &on, 10 * day).state, "ok");
        assert_eq!(health(&j, &st, &on, 12 * day).state, "missed");
        st.last_result = Some("failed".into());
        st.last_error = Some("disk full".into());
        let h = health(&j, &st, &off, 12 * day);
        assert_eq!((h.state, h.message.as_str()), ("failed", "disk full"));
        remove(d.path(), "photos").unwrap();
        assert!(list(d.path()).is_empty());
        assert!(matches!(
            remove(d.path(), "photos"),
            Err(Error::NotFound(_))
        ));
    }
}
