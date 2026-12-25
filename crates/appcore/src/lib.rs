// SPDX-License-Identifier: GPL-3.0-or-later
//! The toolkit-free core of the drivesalvage desktop apps: job orchestration
//! over the CLI library, the work log and job index, settings, and the models
//! and texts of every page. No GUI toolkit (not Slint, nor any other) and no
//! device commands of its own; the desktop app (`crates/gui`) drives it from
//! worker threads ([`task`]). See README.md.
//!
//! Provenance: original code; disc states per MMC-6 (READ DISC INFORMATION)
//! where cited.

pub mod acronis;
pub mod alerts;
pub mod archives;
pub mod audio;
pub mod audio_names;
pub mod backup;
pub mod burn;
pub mod clock;
pub mod damage;
pub mod datatape;
pub mod devices;
pub mod diagnose;
pub mod diagnostics;
pub mod diskfiles;
pub mod disks;
pub mod ecc;
pub mod encrypted;
pub mod filebackup;
pub mod human;
pub mod images;
pub mod jobs;
pub mod library;
pub mod library_check;
pub mod library_view;
pub mod rescue;
pub mod salvage;
pub mod sectormap;
pub mod service_client;
pub mod settings;
pub mod sources;
pub mod stall;
pub mod tape;
pub mod task;
pub mod udisks;
pub mod vdrives;
pub mod worklog;
pub mod xa;
pub mod zfs;

pub use settings::Settings;

use drivesalvage::{disc, dsr, optical, Done};
use drivesalvage_core::mmc::MediaFamily;
use drivesalvage_transport::Transport;
use sectormap::{Delta, OpticalFeed, SectorMap};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    time::Instant,
};

pub type Result<T> = std::result::Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

pub fn xdg(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(fallback)
        })
        .join("drivesalvage")
}

pub fn settings_path() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config").join("backup-folder.json")
}
pub fn load_folder(path: &Path) -> Option<PathBuf> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}
pub fn save_folder(path: &Path, folder: &Path) -> Result<()> {
    fs::create_dir_all(path.parent().ok_or("Invalid settings path")?).map_err(err)?;
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, serde_json::to_vec(folder).map_err(err)?).map_err(err)?;
    fs::rename(tmp, path).map_err(err)
}

pub fn safe_label(label: &str) -> String {
    let s: String = label
        .chars()
        .take(100)
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() {
        "disc".into()
    } else {
        s
    }
}
pub fn make_job(base: &Path, label: &str) -> Result<PathBuf> {
    let name = format!("{}-{}", safe_label(label), clock::stamp(&clock::now()));
    let p = base.join(name);
    fs::create_dir(&p).map_err(err)?;
    Ok(p)
}

thread_local! {
    /// The job folder of the job running on this thread, for the panic hook.
    static ACTIVE: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// Marks the job running on this thread until dropped.
pub struct Active(Option<PathBuf>);

impl Active {
    pub fn set(folder: &Path) -> Active {
        Active(ACTIVE.with(|a| a.replace(Some(folder.to_owned()))))
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        let old = self.0.take();
        ACTIVE.with(|a| *a.borrow_mut() = old);
    }
}

static LOG_LOCK: Mutex<()> = Mutex::new(());

fn append(path: &Path, text: &str) -> Result<()> {
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(err)?;
    writeln!(f, "{text}").map_err(err)
}
pub fn log(job: Option<&Path>, event: &str, data: Value) -> Result<()> {
    let _guard = LOG_LOCK.lock().map_err(err)?;
    let timestamp = clock::rfc3339(&clock::now());
    let v = json!({"timestamp":timestamp,"event":event,"data":data});
    if let Some(p) = job {
        append(&p.join("worklog.jsonl"), &v.to_string())?;
        append(
            &p.join("worklog.txt"),
            &format!("{timestamp} {event}: {data}"),
        )?;
    }
    if !cfg!(test)
        && (job.is_none() || matches!(event, "job-start" | "job-end" | "panic" | "error"))
    {
        let state = xdg("XDG_STATE_HOME", ".local/state");
        fs::create_dir_all(&state).map_err(err)?;
        append(
            &state.join("jobs.jsonl"),
            &json!({"timestamp":timestamp,"event":event,"path":job,"data":data}).to_string(),
        )?;
    }
    Ok(())
}
pub fn install_panic_hook() {
    let original = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let job = ACTIVE.with(|a| a.try_borrow().ok().and_then(|p| p.clone()));
        let _ = log(job.as_deref(), "panic", json!(info.to_string()));
        original(info);
    }));
}

pub fn medium(report: &optical::DriveReport) -> Result<&'static str> {
    if !report.ready {
        return Err("Insert a disc".into());
    }
    // READ DISC INFORMATION disc status 0 (MMC-6 6.22.3.1.4): nothing recorded.
    if report.disc.as_ref().is_some_and(|d| d.disc_status & 3 == 0) {
        return Err("Blank disc: nothing to back up".into());
    }
    // CDs are read raw (see `Job`), so their capacity block length does not
    // matter; DVD and BD are read in 2048-byte sectors.
    if report.summary.media != MediaFamily::Cd
        && !report.capacity.is_some_and(|c| c.block_len == 2048)
    {
        return Err("Disc has no readable 2048-byte capacity".into());
    }
    match report.summary.media {
        MediaFamily::Cd => Ok("cd"),
        MediaFamily::Dvd => Ok("dvd"),
        MediaFamily::Bd => Ok("bd"),
        _ => Err("Unsupported disc medium".into()),
    }
}

/// Readable range `[first track start, lead-out)` of each session, from the
/// drive's TOC (format 2 sessions, format 0 track starts). Empty when the
/// drive did not report them completely.
/// The ranges between sessions (from a session's lead-out to the next
/// session's first track: lead-out, lead-in and pregap), which hold no data.
pub fn session_gaps(sessions: &[(i64, i64)]) -> Vec<std::ops::Range<u64>> {
    sessions
        .windows(2)
        .filter(|w| w[0].1 >= 0 && w[0].1 < w[1].0)
        .map(|w| w[0].1 as u64..w[1].0 as u64)
        .collect()
}

pub fn drive_sessions(report: &optical::DriveReport) -> Vec<(i64, i64)> {
    let Some(toc) = report.toc.as_ref() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for s in &report.raw_toc_sessions {
        let start = s
            .first_track
            .and_then(|f| toc.tracks.iter().find(|t| t.number == f))
            .map(|t| t.start_lba);
        match (start, s.lead_out_lba) {
            (Some(a), Some(b)) if a < b => out.push((a, b)),
            _ => return Vec::new(),
        }
    }
    out
}

/// The same ranges from a project's recorded layout. The drive's own session
/// lead-outs (kept in the layout's raw TOC) win over the layout's, which older
/// projects recorded as the next session's start.
pub fn layout_sessions(l: &drivesalvage_dsr::manifest::Layout) -> Vec<(i64, i64)> {
    let raw_leadout = |n: u8| {
        l.raw
            .as_ref()?
            .get("raw_toc_sessions")?
            .as_array()?
            .iter()
            .find(|s| s.get("number").and_then(Value::as_u64) == Some(u64::from(n)))?
            .get("lead_out_lba")?
            .as_i64()
    };
    let mut out = Vec::new();
    for s in &l.sessions {
        let tracks = l.tracks.iter().filter(|t| t.session == s.number);
        let start = tracks.clone().map(|t| t.start).min();
        let end = raw_leadout(s.number)
            .filter(|&e| start.is_some_and(|a| a < e))
            .or(s.leadout)
            .or_else(|| tracks.map(|t| t.end).max());
        match (start, end) {
            (Some(a), Some(b)) if a < b => out.push((a, b)),
            _ => return Vec::new(),
        }
    }
    out
}

/// Only one worker operation can be outstanding at a time.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Idle,
    Probing,
    Running,
    Ejecting,
}

impl Phase {
    /// Whether the user can start an operation. A background drive check does
    /// not block one: the worker runs commands in order, so a backup or eject
    /// asked for during a check starts right after it.
    pub fn idle(self) -> bool {
        !self.busy()
    }

    pub fn busy(self) -> bool {
        matches!(self, Self::Running | Self::Ejecting)
    }

    pub fn begin(&mut self, next: Self) -> bool {
        let ok = match next {
            Self::Idle => false,
            Self::Probing => self == &Self::Idle,
            Self::Running | Self::Ejecting => !self.busy(),
        };
        if ok {
            *self = next;
        }
        ok
    }

    /// A drive check returned. Ends the check only, not an operation the user
    /// started while it ran.
    pub fn probed(&mut self) {
        if *self == Self::Probing {
            *self = Self::Idle;
        }
    }

    pub fn finish(&mut self) {
        *self = Self::Idle;
    }
}

#[derive(Debug, Clone)]
pub enum Update {
    /// A new step started.
    Step(String),
    /// Sector progress of a disc read.
    Progress {
        done: u64,
        total: u64,
        failed: u64,
        speed: f64,
        eta: f64,
    },
    /// Progress of other jobs: fraction done (when known) and a status line.
    Fraction(Option<f64>, String),
    /// A new sector map (the job's medium, or a fresh copy of its mapfile).
    MapReset(Box<SectorMap>),
    /// Changes to the current sector map.
    Map(Vec<Delta>),
    /// Per-track state of an audio rip.
    Audio(Box<audio::Live>),
}

pub struct Job {
    pub project: PathBuf,
    pub label: String,
    pub device: PathBuf,
    pub extract: bool,
    pub read: bool,
    /// Passes, drive-state and grey options.
    pub settings: Settings,
}
#[derive(Debug)]
pub struct Outcome {
    pub failed: u64,
    /// Every file intact (or, without data tracks, every sector read): safe to
    /// eject. Unreadable sectors outside all files (a CD-R's run-out blocks,
    /// for example) do not count.
    pub clean: bool,
    pub verdict: String,
    pub files: String,
    pub folder: PathBuf,
    /// The image the file list was read from and its mapfile, for
    /// extracting damaged files (`disc extract --include-damaged`).
    pub data_view: Option<(PathBuf, PathBuf)>,
    /// `--session-start` of the last session (multi-session CDs).
    pub session_start: Option<i64>,
    /// The data view is a raw image of 2352-byte sectors starting at this
    /// LBA (`disc files --raw --first-lba N`).
    pub raw_first_lba: Option<i64>,
    /// The `disc files --json` output, when a file list was made.
    pub file_report: Option<PathBuf>,
    /// Video CD / XA files (stored in Form 2 sectors).
    pub xa_files: Vec<String>,
    /// The main image's mapfile and its sector size, for the final map.
    pub map: Option<(PathBuf, u64)>,
    /// Sectors between sessions (multi-session CDs): no data, never read.
    pub between_sessions: Vec<std::ops::Range<u64>>,
    /// The error-correction data written for the image (Settings).
    pub ecc: Option<PathBuf>,
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The unreadable sectors in plain words: "66 unreadable sectors", or, when a
/// retry changed the count, "66 → 12 unreadable sectors after retries".
pub fn sectors_note(failed: u64, previous: Option<u64>) -> Option<String> {
    let sectors = |n| plural(n, "unreadable sector", "unreadable sectors");
    match previous {
        Some(b) if b != failed && failed == 0 => Some(format!("all {} read on retry", sectors(b))),
        Some(b) if b != failed => Some(format!("{b} → {} after retries", sectors(failed))),
        _ if failed > 0 => Some(sectors(failed)),
        _ => None,
    }
}

/// What a backup found, for [`damage_verdict`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tally {
    pub damaged: u64,
    pub missing_bytes: u64,
    pub unknown: u64,
    pub lost_areas: u64,
    pub failed: u64,
    pub previous: Option<u64>,
}

/// The result line of a backup with damage, in plain language; zero counts
/// are left out.
pub fn damage_verdict(t: &Tally) -> String {
    let mut parts = Vec::new();
    if t.damaged > 0 {
        parts.push(format!(
            "{} ({} missing)",
            plural(t.damaged, "file damaged", "files damaged"),
            human::bytes(t.missing_bytes)
        ));
    }
    if t.unknown > 0 {
        parts.push(format!(
            "{} of unknown state",
            plural(t.unknown, "file", "files")
        ));
    }
    if t.lost_areas > 0 {
        parts.push(plural(
            t.lost_areas,
            "file system area lost",
            "file system areas lost",
        ));
    }
    parts.extend(sectors_note(t.failed, t.previous));
    if parts.is_empty() {
        "No damage found".into()
    } else {
        parts.join(", ")
    }
}

/// The note after "All N files intact" about unreadable sectors outside all
/// files and what retries changed.
pub fn clean_note(failed: u64, previous: Option<u64>) -> String {
    match sectors_note(failed, previous) {
        None => String::new(),
        Some(n) if failed == 0 => format!(" · {n}"),
        Some(n) => format!(" · {n}, all outside the files"),
    }
}

/// The disc row keeps showing a disc through one failed background probe (a
/// drive busy spinning up, a probe racing a read); the second failure in a
/// row clears it. Returns whether to clear it.
pub fn probe_failed(misses: &mut u32, showing_disc: bool) -> bool {
    *misses += 1;
    *misses >= 2 || !showing_disc
}

/// The newest mapfile of an earlier export in a backup job folder (not the
/// data view's), for the map of a retry.
pub fn previous_map(folder: &Path) -> Option<PathBuf> {
    let mut found: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    let mut dirs = vec![folder.to_owned()];
    if let Ok(rd) = fs::read_dir(folder) {
        dirs.extend(
            rd.flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("export-"))
                .map(|e| e.path()),
        );
    }
    for d in dirs {
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.ends_with(".map") && !n.ends_with("-data.map") {
                if let Ok(t) = e.metadata().and_then(|m| m.modified()) {
                    found.push((t, e.path()));
                }
            }
        }
    }
    found.into_iter().max().map(|(_, p)| p)
}

fn checked(done: Done) -> Result<Value> {
    if done.code != 0 {
        return Err(format!("{}\n{}", done.err, done.out));
    }
    serde_json::from_str(&done.out).map_err(err)
}
impl Job {
    pub fn run<T: Transport + ?Sized>(
        &self,
        drive: Option<(&mut T, Option<usize>)>,
        stop: &AtomicBool,
        update: &mut dyn FnMut(Update),
    ) -> Result<Outcome> {
        let folder = self.project.parent().ok_or("Project has no parent")?;
        let _active = Active::set(folder);
        let result = (|| {
            log(
                Some(folder),
                "job-start",
                json!({"kind":"disc-backup","label":self.label,"device":self.device,"project":self.project,"extract":self.extract,"read":self.read,"version":env!("CARGO_PKG_VERSION"),"host":std::env::var("HOSTNAME").unwrap_or_else(|_| fs::read_to_string("/etc/hostname").unwrap_or_default().trim().to_owned()),"commit":option_env!("DRIVESALVAGE_GIT_COMMIT"),"passes":self.settings.passes,"read_options":self.settings.read_args(),"init_options":self.settings.init_args()}),
            )?;
            self.run_inner(folder, drive, stop, update)
        })();
        let event = match &result {
            Ok(r) => {
                json!({"label":self.label,"result":r.verdict,"failed":r.failed,"clean":r.clean})
            }
            Err(e) => {
                json!({"label":self.label,"error":e,"cancelled":stop.load(Ordering::Relaxed)})
            }
        };
        let logged = (|| {
            if result.is_err() {
                log(Some(folder), "error", event.clone())?;
            }
            log(Some(folder), "job-end", event)
        })();
        logged?;
        result
    }

    fn run_inner<T: Transport + ?Sized>(
        &self,
        folder: &Path,
        drive: Option<(&mut T, Option<usize>)>,
        stop: &AtomicBool,
        update: &mut dyn FnMut(Update),
    ) -> Result<Outcome> {
        let cancel = || stop.load(Ordering::Relaxed);
        let check = || -> Result<()> {
            if cancel() {
                Err("Cancelled; project kept".into())
            } else {
                Ok(())
            }
        };
        let step = |name: &str,
                    args: &[String],
                    update: &mut dyn FnMut(Update)|
         -> Result<Instant> {
            check()?;
            update(Update::Step(name.into()));
            log(
                Some(folder),
                "step-start",
                json!({"step":name,"command": if name == "SHA-256" { args.to_vec() } else { let group = match name { "Read disc" => "optical", n if n.starts_with("Read session") => "optical", "File report" | "Extract intact files" => "disc", "Error-correction data" => "ecc", _ => "dsr" }; let mut command = vec!["drivesalvage".to_owned(),group.to_owned()]; command.extend_from_slice(args); command }}),
            )?;
            Ok(Instant::now())
        };
        let end = |name: &str, start: Instant, result: &Value| {
            log(
                Some(folder),
                "step-end",
                json!({"step":name,"seconds":start.elapsed().as_secs_f64(),"result":result}),
            )
        };
        let project = self.project.to_string_lossy().into_owned();
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        if let Some((dev, max)) = drive {
            let report = optical::probe::probe(dev)?;
            let kind = medium(&report)?;
            log(Some(folder), "disc", json!(report))?;
            // CDs raw (2352-byte sectors, READ CD): Mode 2 Form 2 sectors
            // (Video CD, Picture CD) and audio have no 2048-byte form, and a
            // cooked read of them fails with ILLEGAL MODE FOR THIS TRACK, which
            // would count as damage (seen with a Kodak Picture CD in testing).
            let (sector_size, mode) = if kind == "cd" {
                (2352u32, "raw")
            } else {
                (2048, "cooked")
            };
            let size_arg = sector_size.to_string();
            log(
                Some(folder),
                "plan",
                json!({"medium":kind,"sector_size":sector_size,"mode":mode,"passes":self.settings.passes}),
            )?;
            if !self.project.exists() {
                let mut a = args(&[
                    "init",
                    &project,
                    "--sector-size",
                    &size_arg,
                    "--medium",
                    kind,
                ]);
                a.extend(self.settings.init_args());
                a.push("--json".into());
                let t = step("Initialize project", &a, update)?;
                let v = checked(dsr::run(&a))?;
                end("Initialize project", t, &v)?;
            } else {
                let p = drivesalvage_dsr::Project::open_read_only(&self.project).map_err(err)?;
                let m = p.manifest();
                if m.medium.kind != kind
                    || m.medium.sector_size != sector_size
                    || m.medium.lba_range != report.blocks().map(|n| [0, n as i64])
                {
                    return Err(
                        "Inserted disc does not match the project's medium and capacity".into(),
                    );
                }
                let current = json!(report);
                if let Some(original) = m.drives.iter().find_map(|d| d.identify.as_ref()) {
                    for key in ["toc", "sessions", "disc"] {
                        if original[key] != current[key] {
                            return Err(format!("Inserted disc differs from project ({key})"));
                        }
                    }
                }
            }
            let device = self.device.to_string_lossy();
            // A multi-session CD is read session by session: between a
            // session's lead-out and the next session's first track lie
            // thousands of sectors (lead-out, lead-in, run-in) that hold no
            // data and fail every read (Kodak Picture CD, 2026-12-21: 11,400).
            let sessions = if kind == "cd" {
                drive_sessions(&report)
            } else {
                Vec::new()
            };
            let reads: Vec<Option<String>> = if sessions.len() > 1 {
                log(
                    Some(folder),
                    "sessions",
                    json!({"read_ranges":sessions,"note":"gaps between sessions are not read"}),
                )?;
                sessions
                    .iter()
                    .map(|(a, b)| Some(format!("{a}..{b}")))
                    .collect()
            } else {
                vec![None]
            };
            // The live map: the whole medium, seeded from an earlier export.
            let total = report.blocks().unwrap_or(0);
            let mut map = SectorMap::new(0..total, u64::from(sector_size), "sector");
            if let Some(m) =
                previous_map(folder).and_then(|p| drivesalvage_image::Mapfile::load(&p).ok())
            {
                let old = SectorMap::from_mapfile(&m, Some(u64::from(sector_size)));
                for c in sectormap::Cell::ALL {
                    for r in old.ranges(c) {
                        map.set(r, c);
                    }
                }
            }
            if sessions.len() > 1 {
                for g in session_gaps(&sessions) {
                    map.set(g, sectormap::Cell::Gap);
                }
            }
            update(Update::MapReset(Box::new(map.clone())));
            for (n, range) in reads.iter().enumerate() {
                let mut a = args(&["read", &device, "--project", &project, "--mode", mode]);
                a.extend(self.settings.read_args());
                if let Some(r) = range {
                    a.extend(args(&["--range", r]));
                }
                a.push("--json".into());
                let name = if reads.len() > 1 {
                    format!("Read session {} of {}", n + 1, reads.len())
                } else {
                    "Read disc".to_owned()
                };
                let t = step(&name, &a, update)?;
                let Some(optical::OpticalCmd::Read(parsed)) = optical::parse(&a)? else {
                    return Err("Invalid read settings".into());
                };
                let start = sessions.get(n).map_or(0, |s| s.0);
                let mut feed = OpticalFeed::new(
                    self.settings.passes,
                    parsed.chunk.unwrap_or(optical::DEFAULT_CHUNK),
                    start,
                );
                feed.seed(&map);
                let mut deltas: Vec<Delta> = Vec::new();
                let mut milestone = 0;
                let mut pass_id = 0;
                let mut pass_start = Instant::now();
                let mut last_update = Instant::now();
                let mut log_error = None;
                let done = optical::read_with(dev, &parsed, max, &cancel, &mut |e| {
                    deltas.extend(feed.event(&e));
                    let record = match e {
                        optical::Event::PassStart {
                            pass,
                            forward,
                            retries,
                        } => {
                            pass_id = pass;
                            milestone = 0;
                            pass_start = Instant::now();
                            Some((
                                "pass-start",
                                json!({"pass":pass,"forward":forward,"retries":retries}),
                            ))
                        }
                        optical::Event::Progress {
                            done,
                            total,
                            failed,
                            ..
                        } => {
                            let speed = done as f64 / pass_start.elapsed().as_secs_f64().max(0.001);
                            if last_update.elapsed().as_millis() >= 150 || done == total {
                                if !deltas.is_empty() {
                                    map.apply(&deltas);
                                    update(Update::Map(std::mem::take(&mut deltas)));
                                }
                                update(Update::Progress {
                                    done,
                                    total,
                                    failed,
                                    speed: speed * f64::from(sector_size),
                                    eta: total.saturating_sub(done) as f64 / speed.max(0.001),
                                });
                                last_update = Instant::now();
                            }
                            let pct = done.saturating_mul(20) / total.max(1);
                            if pct > milestone {
                                milestone = pct;
                                Some((
                                    "progress",
                                    json!({"pass":pass_id,"done":done,"total":total,"failed":failed}),
                                ))
                            } else {
                                None
                            }
                        }
                        optical::Event::Failed { pass, lba, sense } => Some((
                            "failure-range",
                            json!({"pass":pass,"start":lba,"end":lba+1,"sense":sense}),
                        )),
                        optical::Event::PassEnd(r) => Some(("pass-end", json!(r))),
                    };
                    if let Some((event, data)) = record {
                        if let Err(e) = log(Some(folder), event, data) {
                            log_error = Some(e);
                        }
                    }
                });
                deltas.extend(feed.finish());
                map.apply(&deltas);
                update(Update::Map(deltas));
                if let Some(e) = log_error {
                    return Err(e);
                }
                if !done.err.is_empty() {
                    log(Some(folder), "read-message", json!(done.err))?;
                }
                let v = checked(done)?;
                end(&name, t, &v)?;
            }
        }
        let p = drivesalvage_dsr::Project::open_read_only(&self.project).map_err(err)?;
        let raw = match (p.manifest().medium.kind.as_str(), p.sector_size()) {
            ("cd", 2352) => true,
            ("cd" | "dvd" | "bd", 2048) => false,
            _ => {
                return Err("Only CD (2352- or 2048-byte), DVD and Blu-ray (2048-byte) \
                            projects are supported"
                    .into())
            }
        };
        let previous = p
            .manifest()
            .resolved
            .as_ref()
            .and_then(|r| {
                r.summary["sectors"]
                    .as_u64()
                    .zip(r.summary["recovered"].as_u64())
            })
            .map(|(n, r)| n.saturating_sub(r));
        let sessions = p
            .manifest()
            .layout
            .as_ref()
            .map(layout_sessions)
            .unwrap_or_default();
        let multi = raw && sessions.len() > 1;
        let sector = p.sector_size() as u64;
        drop(p);
        let a = args(&["merge", &project, "--json"]);
        let t = step("Merge samples", &a, update)?;
        let v = checked(dsr::run(&a))?;
        end("Merge samples", t, &v)?;
        let label = safe_label(&self.label);
        let taken = [
            format!("{label}.iso"),
            format!("{label}.map"),
            format!("{label}.cue"),
            format!("{label}.bin"),
            format!("{label}.bin.map"),
            format!("{label}.img"),
            format!("{label}.img.map"),
            format!("{label}.ccd"),
            format!("{label}.sub"),
            format!("{label}-data.iso"),
            "files".to_owned(),
        ];
        let output = if taken.iter().any(|n| folder.join(n).exists()) {
            let p = folder.join(format!("export-{}", clock::stamp_ms(&clock::now())));
            fs::create_dir(&p).map_err(err)?;
            p
        } else {
            folder.to_owned()
        };
        // The main image: BIN/CUE for a raw CD project, CloneCD (every LBA
        // from 0, so all sessions and the gaps between them) for a
        // multi-session CD, an ISO otherwise. A multi-session project whose
        // merge does not cover LBA 0..end falls back to a raw image of the
        // sessions.
        let ccd = (
            output.join(format!("{label}.ccd")),
            output.join(format!("{label}.img.map")),
            "Export CloneCD image",
        );
        let (mut image, mut image_map, mut export_step) = if multi {
            ccd.clone()
        } else if raw {
            (
                output.join(format!("{label}.cue")),
                output.join(format!("{label}.bin.map")),
                "Export BIN/CUE",
            )
        } else {
            (
                output.join(format!("{label}.iso")),
                output.join(format!("{label}.map")),
                "Export ISO",
            )
        };
        let export_args = |image: &Path, map: &Path, format: Option<&str>| {
            let mut a = args(&[
                "export",
                &project,
                "-o",
                &image.to_string_lossy(),
                "--map",
                &map.to_string_lossy(),
            ]);
            if let Some(f) = format {
                a.extend(args(&["--format", f]));
            }
            a.push("--json".into());
            a
        };
        let format = if multi {
            Some("ccd")
        } else if raw {
            Some("cue")
        } else {
            None
        };
        let mut a = export_args(&image, &image_map, format);
        let mut t = step(export_step, &a, update)?;
        let mut d = dsr::run(&a);
        if multi && d.code != 0 {
            log(
                Some(folder),
                "export-fallback",
                json!({"format":"ccd","error":d.err,"next":"image"}),
            )?;
            for f in [&image, &output.join(format!("{label}.img")), &image_map] {
                let _ = fs::remove_file(f);
            }
            image = output.join(format!("{label}.img"));
            image_map = output.join(format!("{label}.img.map"));
            export_step = "Export raw image";
            a = export_args(&image, &image_map, Some("image"));
            t = step(export_step, &a, update)?;
            d = dsr::run(&a);
        }
        let v = checked(d)?;
        end(export_step, t, &v)?;
        // The raw sectors: the BIN of a cue sheet, the IMG of a CloneCD image.
        let bin = if multi {
            output.join(format!("{label}.img"))
        } else {
            output.join(format!("{label}.bin"))
        };
        let r = &v["result"];
        let failed_all = r["not_recovered"]
            .as_u64()
            .ok_or("Missing export statistics")?;
        let sectors = r["sectors"].as_u64().ok_or("Missing sector count")?;
        let not_user_data = r["not_user_data"].as_u64().unwrap_or(0);
        let first_lba = r["first_lba"].as_i64().unwrap_or(0);
        // Multi-session: only sectors inside the sessions count; the gaps
        // between them hold no data.
        let failed = if multi {
            let f = xa::unrecovered_in(&image_map, first_lba, &sessions)?;
            log(
                Some(folder),
                "sessions",
                json!({"sessions":sessions,"unrecovered_in_sessions":f,"not_data_between_sessions":failed_all.saturating_sub(f)}),
            )?;
            f
        } else {
            failed_all
        };
        log(
            Some(folder),
            "sectors",
            json!({"recovered": sectors.saturating_sub(failed), "failed": failed, "previous_failed": previous, "without_2048_byte_user_data": not_user_data}),
        )?;
        let hashed = if raw { bin.clone() } else { image.clone() };
        let hashed_name = hashed
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let t = step(
            "SHA-256",
            &args(&["sha256sum", &hashed.to_string_lossy()]),
            update,
        )?;
        let mut f = File::open(&hashed).map_err(err)?;
        let mut hash = Sha256::new();
        let mut buffer = vec![0; 1024 * 1024];
        loop {
            check()?;
            let n = f.read(&mut buffer).map_err(err)?;
            if n == 0 {
                break;
            }
            hash.update(&buffer[..n]);
        }
        let digest = format!("{:x}", hash.finalize());
        fs::write(
            output.join(format!("{label}.sha256")),
            format!("{digest}  {hashed_name}\n"),
        )
        .map_err(err)?;
        end("SHA-256", t, &json!(digest))?;
        // Error-correction data for the image (Settings): only for an image
        // without unreadable sectors, else it would protect the holes.
        let make_ecc = |failed: u64,
                        update: &mut dyn FnMut(Update)|
         -> Result<(Option<PathBuf>, String)> {
            if !self.settings.ecc_after_backup {
                return Ok((None, String::new()));
            }
            if failed > 0 {
                log(
                    Some(folder),
                    "ecc-skipped",
                    json!({"reason":"the image has unreadable sectors; error-correction data would protect the holes"}),
                )?;
                return Ok((
                    None,
                    " · no error-correction data (the image has unreadable sectors)".into(),
                ));
            }
            let out = ecc::default_ecc_path(&hashed);
            let a = vec![
                "create".to_owned(),
                hashed.to_string_lossy().into_owned(),
                "-o".into(),
                out.to_string_lossy().into_owned(),
                "--redundancy".into(),
                self.settings.ecc_redundancy.clone(),
                "--json".into(),
            ];
            let t = step("Error-correction data", &a, update)?;
            let v = checked(drivesalvage::api::ecc(&a, stop, &|_| {}))?;
            end("Error-correction data", t, &v)?;
            Ok((Some(out), " · error-correction data saved".into()))
        };
        // The 2048-byte view `disc files` reads: the ISO itself, or for a raw CD
        // the user data of its data sectors (none on an audio CD).
        let data_sectors = sectors
            .saturating_sub(failed_all)
            .saturating_sub(not_user_data);
        // The last session's descriptors describe a multi-session disc.
        let session_args: Vec<String> = match sessions.last() {
            Some((start, _)) if multi => args(&["--session-start", &start.to_string()]),
            _ => Vec::new(),
        };
        // The file systems are read from the raw sectors themselves (CD-ROM
        // XA Form 2 files included), or from the ISO.
        let (iso, map, raw_first_lba) = if !raw {
            (image.clone(), image_map.clone(), None)
        } else if data_sectors > 0 {
            (bin.clone(), image_map.clone(), Some(first_lba))
        } else {
            log(Some(folder), "no-data-sectors", json!({"sectors":sectors}))?;
            let mut verdict = if failed == 0 {
                format!("All {sectors} sectors read (no data tracks; saved as BIN/CUE)")
            } else {
                format!(
                    "{failed} of {sectors} sectors unreadable (no data tracks; saved as BIN/CUE)"
                )
            };
            if let Some(before) = previous.filter(|b| *b != failed) {
                verdict.push_str(&format!(" · {before} before the retries"));
            }
            let (ecc, note) = make_ecc(failed, update)?;
            verdict.push_str(&note);
            check()?;
            return Ok(Outcome {
                failed,
                clean: failed == 0,
                verdict,
                files: String::new(),
                folder: output,
                data_view: None,
                session_start: None,
                raw_first_lba: None,
                file_report: None,
                xa_files: Vec::new(),
                map: Some((image_map, sector)),
                between_sessions: if multi {
                    session_gaps(&sessions)
                } else {
                    Vec::new()
                },
                ecc,
            });
        };
        let i = iso.to_string_lossy().into_owned();
        let m = map.to_string_lossy().into_owned();
        let mut view_args = session_args.clone();
        if let Some(l) = raw_first_lba {
            view_args.extend(args(&["--raw", "--first-lba", &l.to_string()]));
        }
        let mut a = args(&["files", &i, "--map", &m]);
        a.extend(view_args.iter().cloned());
        a.push("--json".into());
        let t = step("File report", &a, update)?;
        let d = disc::run(&a);
        if d.code != 0 {
            log(
                Some(folder),
                "file-report-warning",
                json!({"error":d.err,"code":d.code}),
            )?;
        }
        let v: Value = serde_json::from_str(&d.out).map_err(|e| format!("{e}: {}", d.err))?;
        fs::write(output.join("file-report.json"), &d.out).map_err(err)?;
        end("File report", t, &v)?;
        let report = &v["report"];
        let s = &report["summary"];
        let n = |k: &str| s[k].as_u64().unwrap_or(0);
        let entries: Vec<&Value> = report["entries"].as_array().into_iter().flatten().collect();
        // Video CD / CD-ROM XA files: read from their Form 2 sectors.
        let form2: Vec<&Value> = entries
            .iter()
            .copied()
            .filter(|e| {
                e["kind"] == "file"
                    && e["status"] == "intact"
                    && e["xa"]["form2_sectors"].as_u64().unwrap_or(0) > 0
            })
            .collect();
        if !form2.is_empty() {
            let paths: Vec<_> = form2.iter().map(|e| &e["path"]).collect();
            log(
                Some(folder),
                "form2-files",
                json!({"count":form2.len(),"note":"Form 2 sectors, read from the raw image","paths":paths}),
            )?;
        }
        let damaged = n("damaged_files");
        let has_listing = !report["listing"].is_null();
        let clean = has_listing
            && damaged == 0
            && ["unknown_files", "lost_areas", "unreadable_directories"]
                .iter()
                .all(|k| n(k) == 0);
        let mut verdict = if !has_listing {
            "Filesystem unreadable; file integrity unknown".into()
        } else if clean {
            let mut v = format!("All {} files intact", n("intact_files"));
            if !form2.is_empty() {
                v.push_str(&format!(
                    " ({} Video CD/XA files are complete in the BIN/CUE)",
                    form2.len()
                ));
            }
            v.push_str(&clean_note(failed, previous));
            v
        } else {
            damage_verdict(&Tally {
                damaged,
                missing_bytes: n("bad_bytes_in_files"),
                unknown: n("unknown_files"),
                lost_areas: n("lost_areas"),
                failed,
                previous,
            })
        };
        if multi {
            verdict.push_str(&format!(" · {} sessions", sessions.len()));
        }
        let files = entries
            .iter()
            .map(|e| {
                let status = if form2.iter().any(|f| std::ptr::eq(*f, *e)) {
                    "intact (XA)"
                } else {
                    e["status"].as_str().unwrap_or("unknown")
                };
                format!("{status}   {}", e["path"].as_str().unwrap_or("?"))
            })
            .collect::<Vec<_>>()
            .join("\n");
        if self.extract && !report["listing"].is_null() {
            let dest = output.join("files");
            let mut a = args(&["extract", &i, "--map", &m, "-o", &dest.to_string_lossy()]);
            a.extend(view_args.iter().cloned());
            a.push("--json".into());
            let t = step("Extract intact files", &a, update)?;
            let v = checked(disc::run(&a))?;
            end("Extract intact files", t, &v)?;
        }
        check()?;
        let xa_files = form2
            .iter()
            .filter_map(|e| e["path"].as_str().map(str::to_owned))
            .collect();
        let (ecc, note) = make_ecc(failed, update)?;
        verdict.push_str(&note);
        Ok(Outcome {
            failed,
            clean,
            verdict,
            files,
            data_view: Some((iso, map)),
            session_start: sessions.last().filter(|_| multi).map(|s| s.0),
            raw_first_lba,
            file_report: Some(output.join("file-report.json")),
            xa_files,
            map: Some((image_map, sector)),
            between_sessions: if multi {
                session_gaps(&sessions)
            } else {
                Vec::new()
            },
            folder: output,
            ecc,
        })
    }
}

/// Run a CLI command in-process (`drivesalvage::api::run`) and return its
/// output, or the human wording of its error when it printed nothing.
pub fn run_text(argv: &[&str]) -> String {
    let a: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    let d = drivesalvage::api::run(&a);
    if d.code == 0 || !d.out.is_empty() {
        d.out
    } else {
        human::error(&d.err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_of_older_projects_end_at_the_drives_leadout() {
        // The layout a Kodak Picture CD project recorded before the fix.
        let l: drivesalvage_dsr::manifest::Layout = serde_json::from_value(json!({
            "source": "toc",
            "sessions": [
                {"number": 1, "leadout": 199_067, "disc_type": 32},
                {"number": 2, "leadout": 206_417, "disc_type": 32}
            ],
            "tracks": [
                {"number": 1, "session": 1, "mode": "mode2", "control": 4, "start": 0, "end": 199_067},
                {"number": 2, "session": 2, "mode": "mode2", "control": 4, "start": 199_067, "end": 206_417}
            ],
            "raw": {"raw_toc_sessions": [
                {"number": 1, "first_track": 1, "last_track": 1, "lead_out_lba": 187_667},
                {"number": 2, "first_track": 2, "last_track": 2, "lead_out_lba": 206_417}
            ]}
        }))
        .unwrap();
        assert_eq!(layout_sessions(&l), vec![(0, 187_667), (199_067, 206_417)]);
        let mut bare = l.clone();
        bare.raw = None;
        assert_eq!(
            layout_sessions(&bare),
            vec![(0, 199_067), (199_067, 206_417)]
        );
    }
    use drivesalvage_master::{plan, Options, ScanOptions, Time, Tree};
    use drivesalvage_vdrive::{in_process, DriveConfig, MediaKind, Medium, Replay, VirtualDrive};

    #[test]
    fn backup_and_retry() {
        let tmp = std::env::temp_dir().join(format!("ds-ui-test-{}", std::process::id()));
        fs::create_dir(&tmp).unwrap();
        let source = tmp.join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("photo.txt"), "photo contents").unwrap();
        let mut tree = Tree::from_dir(&source, &ScanOptions::default())
            .unwrap()
            .tree;
        let time = Time::parse("2024-01-01T00:00:00Z").unwrap();
        tree.set_times(time);
        let image = tmp.join("original.iso");
        plan(&tree, &Options::new(time))
            .unwrap()
            .write_iso(&image, false, &mut |_| {})
            .unwrap();
        let mut medium = Medium::open(&image, Some(MediaKind::DvdRom)).unwrap();
        medium
            .set_replay(Replay::from_bad_ranges(
                std::iter::once(0..1).collect(),
                "damage",
            ))
            .unwrap();
        let mut bad = in_process(VirtualDrive::with_medium(DriveConfig::default(), medium));
        let folder = make_job(&tmp, "Test disc").unwrap();
        let job = Job {
            project: folder.join("disc.dsr"),
            label: "Test disc".into(),
            device: "/dev/sr0".into(),
            extract: true,
            read: true,
            settings: Settings::default(),
        };
        let cancel = AtomicBool::new(false);
        let first = job
            .run(Some((&mut bad, Some(65536))), &cancel, &mut |_| {})
            .unwrap();
        assert_eq!(first.failed, 1);
        let medium = Medium::open(&image, Some(MediaKind::DvdRom)).unwrap();
        let mut good = in_process(VirtualDrive::with_medium(DriveConfig::default(), medium));
        let second = job
            .run(Some((&mut good, Some(65536))), &cancel, &mut |_| {})
            .unwrap();
        assert_eq!(second.failed, 0);
        assert_eq!(
            fs::read(second.folder.join("Test_disc.iso")).unwrap(),
            fs::read(&image).unwrap()
        );
        assert_eq!(medium_kind_check(&mut good), "dvd");
        for line in fs::read_to_string(folder.join("worklog.jsonl"))
            .unwrap()
            .lines()
        {
            assert!(serde_json::from_str::<Value>(line).unwrap()["event"].is_string());
        }
        let settings = tmp.join("settings.json");
        save_folder(&settings, &folder).unwrap();
        assert_eq!(load_folder(&settings), Some(folder));
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn cds_are_backed_up_raw_as_bin_cue() {
        let tmp = std::env::temp_dir().join(format!("ds-ui-cd-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("source")).unwrap();
        fs::write(tmp.join("source/a.txt"), "a").unwrap();
        let mut tree = Tree::from_dir(&tmp.join("source"), &ScanOptions::default())
            .unwrap()
            .tree;
        let time = Time::parse("2024-01-01T00:00:00Z").unwrap();
        tree.set_times(time);
        let image = tmp.join("cd.iso");
        plan(&tree, &Options::new(time))
            .unwrap()
            .write_iso(&image, false, &mut |_| {})
            .unwrap();
        let m = Medium::open(&image, Some(MediaKind::CdR)).unwrap();
        let mut dev = in_process(VirtualDrive::with_medium(DriveConfig::default(), m));
        assert_eq!(medium_kind_check(&mut dev), "cd");
        let folder = make_job(&tmp, "Photo CD").unwrap();
        let job = Job {
            project: folder.join("disc.dsr"),
            label: "Photo CD".into(),
            device: "/dev/sr0".into(),
            extract: true,
            read: true,
            settings: Settings::default(),
        };
        let out = job
            .run(
                Some((&mut dev, Some(65536))),
                &AtomicBool::new(false),
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(out.failed, 0, "{}", out.verdict);
        assert!(out.clean, "{}", out.verdict);
        assert!(out.verdict.contains("files intact"), "{}", out.verdict);
        // Files are read straight from the raw image; no separate ISO.
        assert!(!folder.join("Photo_CD-data.iso").exists());
        assert!(out.raw_first_lba.is_some());
        let (view, _) = out.data_view.clone().unwrap();
        assert_eq!(view, folder.join("Photo_CD.bin"));
        let bin = fs::metadata(folder.join("Photo_CD.bin")).unwrap().len();
        assert!(bin > 0 && bin.is_multiple_of(2352), "{bin}");
        let cue = fs::read_to_string(folder.join("Photo_CD.cue")).unwrap();
        assert!(cue.contains("/2352"), "{cue}");
        assert!(fs::read_to_string(folder.join("Photo_CD.sha256"))
            .unwrap()
            .ends_with("  Photo_CD.bin\n"));
        // Plain ISO 9660 names (no Joliet on this test disc): check by content.
        let extracted: Vec<Vec<u8>> = fs::read_dir(folder.join("files"))
            .unwrap()
            .map(|e| fs::read(e.unwrap().path()).unwrap())
            .collect();
        assert_eq!(extracted, vec![b"a".to_vec()]);
        let log = fs::read_to_string(folder.join("worklog.jsonl")).unwrap();
        assert!(log.contains("\"mode\":\"raw\""));
        assert!(log.contains("\"--format\",\"cue\""));
        assert!(log.contains("\"--raw\",\"--first-lba\""));
        fs::remove_dir_all(tmp).unwrap();
    }

    fn medium_kind_check(dev: &mut impl Transport) -> &'static str {
        medium(&optical::probe::probe(dev).unwrap()).unwrap()
    }

    #[test]
    fn state_machine_serializes_worker_operations() {
        let mut phase = Phase::default();
        assert!(phase.begin(Phase::Probing));
        assert!(!phase.begin(Phase::Probing));
        // A background check never blocks the buttons.
        assert!(phase.idle());
        assert!(phase.begin(Phase::Running));
        // The check's late answer does not end the backup.
        phase.probed();
        assert_eq!(phase, Phase::Running);
        assert!(!phase.begin(Phase::Probing));
        phase.finish();
        assert!(phase.begin(Phase::Probing));
        phase.probed();
        assert!(phase.begin(Phase::Running));
        assert!(phase.busy());
        assert!(!phase.begin(Phase::Ejecting));
        phase.finish();
        assert!(phase.begin(Phase::Ejecting));
        phase.finish();
        assert!(phase.idle());
    }

    #[test]
    fn names_are_safe() {
        assert_eq!(safe_label("../Pictures/2024"), "___Pictures_2024");
        assert_eq!(safe_label(""), "disc");
    }

    #[test]
    fn verdicts_are_plain_language() {
        let t = Tally {
            damaged: 3,
            missing_bytes: 135_168,
            failed: 66,
            previous: Some(66),
            ..Tally::default()
        };
        assert_eq!(
            damage_verdict(&t),
            "3 files damaged (135.2 kB missing), 66 unreadable sectors"
        );
        let t = Tally {
            previous: Some(80),
            failed: 12,
            ..t
        };
        assert_eq!(
            damage_verdict(&t),
            "3 files damaged (135.2 kB missing), 80 → 12 unreadable sectors after retries"
        );
        let t = Tally {
            damaged: 1,
            missing_bytes: 2048,
            unknown: 2,
            lost_areas: 1,
            failed: 1,
            previous: None,
        };
        assert_eq!(
            damage_verdict(&t),
            "1 file damaged (2.0 kB missing), 2 files of unknown state, 1 file system area lost, 1 unreadable sector"
        );
        assert_eq!(damage_verdict(&Tally::default()), "No damage found");
        assert_eq!(clean_note(0, None), "");
        assert_eq!(clean_note(0, Some(0)), "");
        assert_eq!(
            clean_note(0, Some(66)),
            " · all 66 unreadable sectors read on retry"
        );
        assert_eq!(
            clean_note(2, Some(2)),
            " · 2 unreadable sectors, all outside the files"
        );
        assert_eq!(
            clean_note(2, Some(9)),
            " · 9 → 2 unreadable sectors after retries, all outside the files"
        );
    }

    #[test]
    fn a_failed_background_probe_keeps_the_disc_once() {
        let mut misses = 0;
        assert!(!probe_failed(&mut misses, true), "one miss keeps the disc");
        assert!(probe_failed(&mut misses, true), "two in a row clear it");
        let mut misses = 0;
        assert!(
            probe_failed(&mut misses, false),
            "nothing shown: show the error"
        );
    }

    #[test]
    fn blank_and_empty_drives_and_sessions_from_the_drive() {
        let m = Medium::open(&mini_iso("blank"), Some(MediaKind::CdR)).unwrap();
        let mut dev = in_process(VirtualDrive::with_medium(DriveConfig::default(), m));
        let report = optical::probe::probe(&mut dev).unwrap();
        assert_eq!(medium(&report), Ok("cd"));
        let mut blank = report.clone();
        if let Some(d) = blank.disc.as_mut() {
            d.disc_status = 0;
        }
        assert_eq!(
            medium(&blank).unwrap_err(),
            "Blank disc: nothing to back up"
        );
        let mut empty = report.clone();
        empty.ready = false;
        assert_eq!(medium(&empty).unwrap_err(), "Insert a disc");
        // Two sessions as a multi-session CD's drive reports them: each read
        // from its first track to its own lead-out.
        let mut multi = report.clone();
        let toc = multi.toc.as_mut().unwrap();
        let mut t2 = toc.tracks[0];
        t2.number = 2;
        t2.start_lba = 11_400;
        toc.tracks.push(t2);
        multi.raw_toc_sessions = vec![
            drivesalvage_core::mmc::RawSession {
                number: 1,
                first_track: Some(1),
                last_track: Some(1),
                disc_type: Some(0x20),
                lead_out_lba: Some(4_000),
            },
            drivesalvage_core::mmc::RawSession {
                number: 2,
                first_track: Some(2),
                last_track: Some(2),
                disc_type: Some(0x20),
                lead_out_lba: Some(12_000),
            },
        ];
        assert_eq!(drive_sessions(&multi), vec![(0, 4_000), (11_400, 12_000)]);
        multi.raw_toc_sessions[1].lead_out_lba = None;
        assert!(
            drive_sessions(&multi).is_empty(),
            "incomplete: no session reads"
        );
        let _ = fs::remove_dir_all(
            std::env::temp_dir().join(format!("ds-ui-mini-blank-{}", std::process::id())),
        );
    }

    fn mini_iso(tag: &str) -> PathBuf {
        let tmp = std::env::temp_dir().join(format!("ds-ui-mini-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("source/sub")).unwrap();
        for i in 0..6u8 {
            fs::write(tmp.join(format!("source/sub/f{i}.dat")), vec![i; 40_000]).unwrap();
        }
        let mut tree = Tree::from_dir(&tmp.join("source"), &ScanOptions::default())
            .unwrap()
            .tree;
        let time = Time::parse("2024-01-01T00:00:00Z").unwrap();
        tree.set_times(time);
        let image = tmp.join("disc.iso");
        plan(&tree, &Options::new(time))
            .unwrap()
            .write_iso(&image, false, &mut |_| {})
            .unwrap();
        image
    }

    #[test]
    fn error_correction_after_a_backup_and_repair_of_a_damaged_project() {
        let image = mini_iso("ecc");
        let tmp = image.parent().unwrap().to_owned();
        let sectors = fs::metadata(&image).unwrap().len() / 2048;
        let stop = AtomicBool::new(false);
        // A clean backup with the option on writes IMAGE.ecc.
        let mut settings = Settings {
            ecc_after_backup: true,
            ..Settings::default()
        };
        settings.passes = 1;
        let good_medium = Medium::open(&image, Some(MediaKind::DvdRom)).unwrap();
        let mut good = in_process(VirtualDrive::with_medium(
            DriveConfig::default(),
            good_medium,
        ));
        let folder = make_job(&tmp, "Good").unwrap();
        let job = Job {
            project: folder.join("disc.dsr"),
            label: "Good".into(),
            device: "/dev/sr0".into(),
            extract: false,
            read: true,
            settings: settings.clone(),
        };
        let out = job
            .run(Some((&mut good, Some(65536))), &stop, &mut |_| {})
            .unwrap();
        assert!(
            out.clean && out.verdict.ends_with("error-correction data saved"),
            "{}",
            out.verdict
        );
        let ecc_file = out.ecc.clone().unwrap();
        assert_eq!(ecc_file, folder.join("Good.iso.ecc"));
        // A damaged backup: no ECC of the holes, but the good disc's ECC
        // rebuilds the unreadable sectors in the project.
        let mut medium = Medium::open(&image, Some(MediaKind::DvdRom)).unwrap();
        let s = sectors as i64;
        medium
            .set_replay(Replay::from_bad_ranges(
                [20..24, s - 30..s - 26].into_iter().collect(),
                "damage",
            ))
            .unwrap();
        let mut bad = in_process(VirtualDrive::with_medium(DriveConfig::default(), medium));
        let folder = make_job(&tmp, "Bad").unwrap();
        let job = Job {
            project: folder.join("disc.dsr"),
            label: "Bad".into(),
            device: "/dev/sr0".into(),
            extract: false,
            read: true,
            settings,
        };
        let out = job
            .run(Some((&mut bad, Some(65536))), &stop, &mut |_| {})
            .unwrap();
        assert_eq!(out.failed, 8, "{}", out.verdict);
        assert!(out.ecc.is_none());
        assert!(
            out.verdict.contains("no error-correction data"),
            "{}",
            out.verdict
        );
        let r = ecc::repair_project(&job.project, Some(&ecc_file), &stop, &mut |_| {}).unwrap();
        assert!(r.ok, "{} {}", r.verdict, r.details);
        assert!(
            r.verdict.starts_with("8 unreadable sectors rebuilt"),
            "{}",
            r.verdict
        );
        // Re-export without a disc: nothing unreadable left, the original image.
        let again = Job { read: false, ..job };
        let out = again
            .run::<drivesalvage_transport::linux::LinuxDevice>(None, &stop, &mut |_| {})
            .unwrap();
        assert_eq!(out.failed, 0, "{}", out.verdict);
        assert_eq!(
            fs::read(out.folder.join("Bad.iso")).unwrap(),
            fs::read(&image).unwrap()
        );
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn run_text_gives_output_or_a_human_error() {
        assert!(!run_text(&["no-such-command"]).is_empty());
    }
}
