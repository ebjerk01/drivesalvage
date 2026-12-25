// SPDX-License-Identifier: GPL-3.0-or-later
//! The Disk rescue page's state machine, free of any toolkit: image a
//! failing disk (or an image file), ddrescue-style, into a job folder with
//! its mapfile; the safety checks before (same disk, ZFS member, system
//! disk: appcore's dry run, the CLI's own gates), resume, the live sector
//! map, SMART health, and the summary at the end.
//!
//! Provenance: original code over appcore's `rescue` and `disks`; the
//! feature set is that of the 1.0.0-rc2 desktop app's Disk rescue page.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use drivesalvage_appcore::disks::{Bus, Disk, Level};
use drivesalvage_appcore::rescue::{job_name, Options, Outcome, Preflight};

use crate::backend::pages_b::JobEvent;
use crate::backup::Tone;
use crate::drives::{level_tone, level_word};
use crate::human;
use crate::map::{Cell, SectorMap};

/// Bytes per cell unit of the rescue map.
pub const SECTOR: u64 = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Idle,
    Running,
    Stopping,
    /// Everything rescued.
    Done,
    /// Finished with unreadable areas.
    Problems,
    /// Stopped by the user (the map is saved: start again to resume).
    Stopped,
    Failed,
}

/// What is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Src {
    Disk(PathBuf),
    File(PathBuf),
}

impl Src {
    pub fn path(&self) -> &Path {
        match self {
            Src::Disk(p) | Src::File(p) => p,
        }
    }
}

/// The switches of a rescue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flag {
    Wait,
    Timeout,
    Reverse,
    NoScrape,
    Direct,
    AllowDevice,
    AllowZfs,
    AllowPlacement,
}

impl Flag {
    pub fn from_id(s: &str) -> Option<Flag> {
        Some(match s {
            "wait" => Flag::Wait,
            "timeout" => Flag::Timeout,
            "reverse" => Flag::Reverse,
            "no-scrape" => Flag::NoScrape,
            "direct" => Flag::Direct,
            "allow-device" => Flag::AllowDevice,
            "allow-zfs" => Flag::AllowZfs,
            "allow-placement" => Flag::AllowPlacement,
            _ => return None,
        })
    }
}

/// A disk's SMART answer: the verdict and its reasons, or why there is none.
pub type Health = Result<(Level, String), String>;

/// One row of the checks list: title, detail, tone, word.
pub type CheckLine = (String, String, Tone, &'static str);

#[derive(Debug, Clone)]
pub struct Rescue {
    pub disks: Vec<Disk>,
    pub loaded: bool,
    pub source: Option<Src>,
    /// SMART of the selected disk: node and (level, text) or why not.
    pub health: Option<(PathBuf, Health)>,
    pub health_busy: Option<PathBuf>,
    pub folder: Option<PathBuf>,
    pub name: String,
    /// An earlier rescue's folder and name: the run continues there.
    pub resume: Option<(PathBuf, String)>,
    /// `YYYY-MM-DD` of new job folders.
    pub today: String,
    pub wait: bool,
    pub wait_s: u64,
    pub timeout: bool,
    pub timeout_s: u32,
    /// Extra passes over bad areas (0: none).
    pub retries: i32,
    pub reverse: bool,
    pub no_scrape: bool,
    pub direct: bool,
    pub allow_device: bool,
    pub allow_zfs: bool,
    pub allow_placement: bool,
    /// Bumped by every change; answers of older checks are dropped.
    pub generation: u64,
    pub checking: bool,
    pub preflight: Option<Result<Preflight, String>>,
    pub phase: Phase,
    pub fraction: Option<f64>,
    pub progress: String,
    /// The job's events: (time, text).
    pub events: Vec<(String, String)>,
    pub map: Option<SectorMap>,
    pub outcome: Option<Outcome>,
    pub error: Option<String>,
    /// The folder of the last run (Open folder).
    pub last_folder: Option<PathBuf>,
    pub seconds: f64,
}

impl Default for Rescue {
    fn default() -> Self {
        Rescue {
            disks: Vec::new(),
            loaded: false,
            source: None,
            health: None,
            health_busy: None,
            folder: None,
            name: "disk".into(),
            resume: None,
            today: String::new(),
            wait: false,
            wait_s: 600,
            timeout: false,
            timeout_s: 10,
            retries: 0,
            reverse: false,
            no_scrape: false,
            direct: false,
            allow_device: false,
            allow_zfs: false,
            allow_placement: false,
            generation: 0,
            checking: false,
            preflight: None,
            phase: Phase::Idle,
            fraction: None,
            progress: String::new(),
            events: Vec::new(),
            map: None,
            outcome: None,
            error: None,
            last_folder: None,
            seconds: 0.0,
        }
    }
}

/// "Model (sdb)" for a disk.
pub fn disk_title(d: &Disk) -> String {
    let m = format!("{} {}", d.vendor.trim(), d.model.trim());
    let m = m.trim();
    if m.is_empty() {
        d.name.clone()
    } else {
        m.to_owned()
    }
}

/// "/dev/sdb · USB · serial X · mounted at /media/x".
pub fn disk_subtitle(d: &Disk) -> String {
    let mut p = vec![d.node.display().to_string(), d.bus.name().to_owned()];
    if let Some(s) = &d.serial {
        p.push(format!("serial {s}"));
    }
    if d.system {
        p.push("used by the running system".into());
    } else if !d.mounts.is_empty() {
        p.push(format!("mounted at {}", d.mounts.join(", ")));
    }
    p.join(" · ")
}

impl Rescue {
    pub fn busy(&self) -> bool {
        matches!(self.phase, Phase::Running | Phase::Stopping)
    }

    /// The selected disk.
    pub fn disk(&self) -> Option<&Disk> {
        match &self.source {
            Some(Src::Disk(n)) => self.disks.iter().find(|d| &d.node == n),
            _ => None,
        }
    }

    /// The selected disk's row.
    pub fn current(&self) -> Option<usize> {
        match &self.source {
            Some(Src::Disk(n)) => self.disks.iter().position(|d| &d.node == n),
            _ => None,
        }
    }

    /// A new disk list. Keeps the selection while the disk is there; a disk
    /// that is gone is unselected. Returns the disk whose health to read.
    pub fn set_disks(&mut self, list: Vec<Disk>) -> Option<PathBuf> {
        self.loaded = true;
        self.disks = list;
        if let Some(Src::Disk(n)) = &self.source {
            if !self.disks.iter().any(|d| &d.node == n) && !self.busy() {
                self.source = None;
                self.health = None;
                self.changed();
            }
        }
        let n = self.disk()?.node.clone();
        if self.health.as_ref().is_some_and(|(h, _)| h == &n) || self.health_busy.is_some() {
            return None;
        }
        self.health_busy = Some(n.clone());
        Some(n)
    }

    /// Choose disk `i` as the source; returns it when its health is to be
    /// read.
    pub fn select(&mut self, i: usize) -> Option<PathBuf> {
        if self.busy() {
            return None;
        }
        let d = self.disks.get(i)?.clone();
        if self.source == Some(Src::Disk(d.node.clone())) {
            return None;
        }
        self.source = Some(Src::Disk(d.node.clone()));
        let mut n = format!(
            "{} {}",
            d.model.trim(),
            d.serial.clone().unwrap_or_default()
        );
        if n.trim().is_empty() {
            n = d.name.clone();
        }
        self.name = job_name(&n);
        self.allow_device = false;
        self.health = None;
        self.health_busy = Some(d.node.clone());
        self.changed();
        Some(d.node)
    }

    /// Read an image file instead of a disk.
    pub fn set_file(&mut self, p: PathBuf) {
        if self.busy() {
            return;
        }
        self.name = job_name(
            &p.file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default(),
        );
        self.source = Some(Src::File(p));
        self.health = None;
        self.changed();
    }

    /// SMART of `node` arrived; dropped unless it is still the source.
    pub fn set_health(&mut self, node: &Path, r: Result<(Level, String), String>) -> bool {
        if self.health_busy.as_deref() == Some(node) {
            self.health_busy = None;
        }
        if self.disk().map(|d| d.node.as_path()) != Some(node) {
            return false;
        }
        self.health = Some((node.to_owned(), r));
        true
    }

    pub fn set_folder(&mut self, p: PathBuf) {
        self.folder = Some(p);
        self.changed();
    }

    pub fn set_name(&mut self, s: &str) {
        if self.name != s {
            self.name = s.to_owned();
            self.changed();
        }
    }

    /// Continue an earlier rescue in `folder` (its map's name).
    pub fn set_resume(&mut self, r: Option<(PathBuf, String)>) {
        self.resume = r;
        self.changed();
    }

    pub fn set_flag(&mut self, f: Flag, v: bool) {
        let slot = match f {
            Flag::Wait => &mut self.wait,
            Flag::Timeout => &mut self.timeout,
            Flag::Reverse => &mut self.reverse,
            Flag::NoScrape => &mut self.no_scrape,
            Flag::Direct => &mut self.direct,
            Flag::AllowDevice => &mut self.allow_device,
            Flag::AllowZfs => &mut self.allow_zfs,
            Flag::AllowPlacement => &mut self.allow_placement,
        };
        if *slot != v {
            *slot = v;
            self.changed();
        }
    }

    pub fn set_wait_s(&mut self, s: i32) {
        self.wait_s = s.clamp(10, 86_400) as u64;
        self.changed();
    }

    pub fn set_timeout_s(&mut self, s: i32) {
        self.timeout_s = s.clamp(1, 300) as u32;
        self.changed();
    }

    pub fn set_retries(&mut self, n: i32) {
        self.retries = n.clamp(0, 99);
        self.changed();
    }

    /// Something the checks depend on changed: the old answer is void.
    pub fn changed(&mut self) {
        self.generation += 1;
        self.preflight = None;
    }

    /// The job folder and the name inside it.
    pub fn target(&self) -> Option<(PathBuf, String)> {
        if let Some(r) = &self.resume {
            return Some(r.clone());
        }
        let base = self.folder.as_ref()?;
        let name = job_name(&self.name);
        let folder = if self.today.is_empty() {
            base.join(&name)
        } else {
            base.join(format!("{name}-{}", self.today))
        };
        Some((folder, name))
    }

    /// The rescue's options, when a source and a folder are chosen.
    pub fn options(&self) -> Option<Options> {
        let src = self.source.as_ref()?;
        let (folder, name) = self.target()?;
        let mut o = Options::new(src.path(), &folder, &name);
        o.allow_device = self.allow_device && matches!(src, Src::Disk(_));
        o.allow_zfs_member = self.allow_zfs;
        o.allow_unverified_placement = self.allow_placement;
        o.wait_reconnect = self.wait.then_some(self.wait_s);
        o.read_timeout = self.timeout.then_some(self.timeout_s);
        o.retry_passes = (self.retries > 0).then_some(self.retries);
        o.reverse = self.reverse;
        o.no_scrape = self.no_scrape;
        o.idirect = self.direct;
        Some(o)
    }

    /// Start the checks: the generation and the options to check.
    pub fn check(&mut self) -> Option<(u64, Options)> {
        let o = self.options()?;
        self.checking = true;
        Some((self.generation, o))
    }

    /// The checks' answer; dropped when anything changed since.
    pub fn set_preflight(&mut self, generation: u64, r: Result<Preflight, String>) -> bool {
        if generation != self.generation {
            return false;
        }
        self.checking = false;
        self.preflight = Some(r);
        true
    }

    fn is_disk(&self) -> bool {
        matches!(self.source, Some(Src::Disk(_)))
    }

    /// Why the rescue cannot start now, in plain words.
    pub fn blocker(&self) -> Option<String> {
        if self.busy() {
            return Some("A rescue is running".into());
        }
        if self.source.is_none() {
            return Some("Pick a disk or an image file".into());
        }
        if self.folder.is_none() && self.resume.is_none() {
            return Some("Choose a rescue folder (on another disk than the source)".into());
        }
        if self.is_disk() && !self.allow_device {
            return Some("Allow reading this disk first".into());
        }
        match &self.preflight {
            None => Some("Checking…".into()),
            Some(Err(_)) => Some("The safety checks could not run".into()),
            Some(Ok(p)) if p.refused => Some("A safety check refuses this rescue".into()),
            Some(Ok(_)) => None,
        }
    }

    /// What the first refusing check says (or why the checks failed).
    pub fn refusal(&self) -> Option<String> {
        match &self.preflight {
            Some(Ok(p)) if p.refused => Some(
                p.checks
                    .iter()
                    .find(|c| c.outcome != "pass" && c.outcome != "warn")
                    .map(|c| c.detail.clone())
                    .unwrap_or_else(|| "a safety check failed".into()),
            ),
            Some(Err(e)) => Some(format!("the safety checks could not run: {e}")),
            _ => None,
        }
    }

    /// The checks, as list rows (the resume note first, the run notes last).
    pub fn check_lines(&self) -> Vec<CheckLine> {
        let mut v = Vec::new();
        match &self.preflight {
            Some(Ok(p)) => {
                if p.resume {
                    v.push((
                        "Resume".into(),
                        "An image and map exist here: the rescue continues where it stopped".into(),
                        Tone::Accent,
                        "RESUME",
                    ));
                }
                for c in &p.checks {
                    let (t, w) = match c.outcome.as_str() {
                        "pass" => (Tone::Good, "PASS"),
                        "warn" => (Tone::Warn, "WARN"),
                        _ => (Tone::Bad, "REFUSE"),
                    };
                    let mut name = c.name.replace(['-', '_'], " ");
                    if let Some(f) = name.get(..1) {
                        name = f.to_uppercase() + &name[1..];
                    }
                    v.push((name, c.detail.clone(), t, w));
                }
                for n in &p.notes {
                    v.push(("Note".into(), n.clone(), Tone::Neutral, "NOTE"));
                }
            }
            Some(Err(e)) => v.push((
                "The checks could not run".into(),
                e.clone(),
                Tone::Bad,
                "ERROR",
            )),
            None => {}
        }
        v
    }

    /// What the checks list says when it has no rows.
    pub fn checks_note(&self) -> String {
        if self.source.is_none() || (self.folder.is_none() && self.resume.is_none()) {
            "Pick a source and a rescue folder to run the checks: same disk, ZFS pool member, system disk, free space.".into()
        } else if self.preflight.is_none() {
            "Checking (nothing is read or written)…".into()
        } else {
            String::new()
        }
    }

    /// Start: the options for the worker.
    pub fn start(&mut self) -> Option<Options> {
        if self.blocker().is_some() {
            return None;
        }
        let o = self.options()?;
        self.phase = Phase::Running;
        self.fraction = None;
        self.progress = "Starting…".into();
        self.events.clear();
        self.outcome = None;
        self.error = None;
        self.map = None;
        self.seconds = 0.0;
        self.last_folder = Some(o.folder.clone());
        Some(o)
    }

    /// Ask the rescue to stop (the map is saved).
    pub fn stop(&mut self) -> bool {
        if self.phase != Phase::Running {
            return false;
        }
        self.phase = Phase::Stopping;
        true
    }

    /// One event of the running job.
    pub fn event(&mut self, time: &str, e: JobEvent) {
        match e {
            JobEvent::Step(s) => {
                if self.events.len() < 5000 {
                    self.events.push((time.to_owned(), s));
                }
            }
            JobEvent::Fraction(f, s) => {
                self.fraction = f.map(|f| f.clamp(0.0, 1.0));
                self.progress = s;
            }
            JobEvent::MapReset(m) => self.map = Some(m),
            JobEvent::Map(d) => {
                if let Some(m) = self.map.as_mut() {
                    for (r, c) in d {
                        m.set(r, c);
                    }
                }
            }
        }
    }

    pub fn finish(&mut self, r: Result<Outcome, String>, seconds: f64) {
        self.seconds = seconds;
        match r {
            Ok(o) => {
                self.phase = match o.end.as_str() {
                    "finished" if o.bad == 0 && o.rescued >= o.domain => Phase::Done,
                    "finished" => Phase::Problems,
                    "interrupted" => Phase::Stopped,
                    _ => Phase::Failed,
                };
                if let Some(d) = o.image.parent() {
                    self.last_folder = Some(d.to_owned());
                }
                self.fraction = (o.domain > 0).then_some(o.rescued as f64 / o.domain as f64);
                self.outcome = Some(o);
                // The next run of the same options resumes: check again.
                self.changed();
            }
            Err(e) => {
                self.phase = Phase::Failed;
                self.error = Some(e);
                self.changed();
            }
        }
    }

    /// The finished image (Browse the files).
    pub fn image(&self) -> Option<&Path> {
        self.outcome.as_ref().map(|o| o.image.as_path())
    }

    /// The headline and its tone.
    pub fn headline(&self) -> (String, Tone) {
        match self.phase {
            Phase::Running => (
                if self.progress.is_empty() {
                    "Reading the disk…".into()
                } else {
                    self.progress.clone()
                },
                Tone::Accent,
            ),
            Phase::Stopping => (
                "Stopping: saving the map so the rescue can resume…".into(),
                Tone::Warn,
            ),
            Phase::Done | Phase::Problems | Phase::Stopped => {
                let v = self
                    .outcome
                    .as_ref()
                    .map(|o| o.verdict.clone())
                    .unwrap_or_default();
                let t = match self.phase {
                    Phase::Done => Tone::Good,
                    Phase::Problems => Tone::Warn,
                    _ => Tone::Unknown,
                };
                (v, t)
            }
            Phase::Failed => (
                self.error
                    .clone()
                    .or_else(|| self.outcome.as_ref().map(|o| o.verdict.clone()))
                    .unwrap_or_else(|| "The rescue failed".into()),
                Tone::Bad,
            ),
            Phase::Idle => match (self.blocker(), self.refusal()) {
                (None, _) => (
                    "Ready: the checks pass. Start copies every readable byte first, then goes back for the hard parts.".into(),
                    Tone::Good,
                ),
                (Some(_), Some(r)) => (format!("Refused: {r}"), Tone::Bad),
                (Some(b), None) => (b, Tone::Neutral),
            },
        }
    }

    /// The phase word for the badge.
    pub fn status(&self) -> crate::status::Status {
        use crate::status::Status;
        match self.phase {
            // The safety checks refuse this disk: blocked until a choice changes.
            Phase::Idle => Status::idle(self.refusal().is_some(), self.blocker().is_none()),
            Phase::Running => Status::Working,
            Phase::Stopping => Status::Stopping,
            Phase::Done => Status::Complete,
            Phase::Problems => Status::Damaged,
            Phase::Stopped => Status::Stopped,
            Phase::Failed => Status::Failed,
        }
    }

    pub fn word(&self) -> (&'static str, Tone) {
        self.status().pair()
    }

    /// Figures of the map, live or final: bytes per state.
    pub fn stats(&self) -> Vec<(String, String, Tone)> {
        let Some(m) = &self.map else {
            return Vec::new();
        };
        let c = m.counts();
        let b = |cell: Cell| c[cell.index()] * SECTOR;
        let total = m.len() * SECTOR;
        let read = b(Cell::Good) + b(Cell::Recovered);
        let pct = if total == 0 {
            0.0
        } else {
            read as f64 * 100.0 / total as f64
        };
        let bad = b(Cell::Bad);
        let pending = b(Cell::Pending);
        vec![
            (
                "Rescued".into(),
                format!("{} ({pct:.2} %)", human::bytes(read)),
                // Live: the share so far (accent); once finished, as the
                // summary says it: good only when nothing is missing.
                if self.busy() {
                    Tone::Accent
                } else {
                    crate::status::outcome_tone(read < total)
                },
            ),
            (
                "Unreadable".into(),
                human::bytes(bad),
                if bad > 0 { Tone::Warn } else { Tone::Neutral },
            ),
            (
                "To retry".into(),
                human::bytes(pending),
                if pending > 0 {
                    Tone::Warn
                } else {
                    Tone::Neutral
                },
            ),
            (
                "Not tried".into(),
                human::bytes(b(Cell::Untried)),
                Tone::Neutral,
            ),
            ("Size".into(), human::bytes(total), Tone::Neutral),
        ]
    }

    /// The summary at the end.
    pub fn result_stats(&self) -> Vec<(String, String, Tone)> {
        let Some(o) = &self.outcome else {
            return Vec::new();
        };
        let mut v = vec![
            (
                "Rescued".into(),
                format!("{} of {}", human::bytes(o.rescued), human::bytes(o.domain)),
                crate::status::outcome_tone(o.rescued < o.domain),
            ),
            (
                "Unreadable".into(),
                human::bytes(o.bad),
                if o.bad > 0 { Tone::Warn } else { Tone::Good },
            ),
        ];
        if self.seconds > 0.0 {
            v.push(("Time".into(), human::duration(self.seconds), Tone::Neutral));
        }
        v.push(("Image".into(), o.image.display().to_string(), Tone::Neutral));
        v.push(("Map".into(), o.mapfile.display().to_string(), Tone::Neutral));
        v
    }

    /// What the source panel says about the source.
    pub fn source_lines(&self) -> (String, String) {
        match &self.source {
            Some(Src::Disk(_)) => match self.disk() {
                Some(d) => (
                    format!("{} · {}", disk_title(d), human::bytes(d.size)),
                    disk_subtitle(d),
                ),
                None => ("Disk".into(), String::new()),
            },
            Some(Src::File(p)) => (
                p.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                format!("Image file · {}", p.display()),
            ),
            None => ("No source chosen".into(), String::new()),
        }
    }

    /// One disk list row: title, subtitle, meta, tone, badge, badge tone.
    pub fn row(&self, i: usize) -> Option<(String, String, String, Tone, String, Tone)> {
        let d = self.disks.get(i)?;
        let health = self
            .health
            .as_ref()
            .filter(|(n, _)| n == &d.node)
            .and_then(|(_, r)| r.as_ref().ok());
        let (tone, badge, bt) = match (health, d.system) {
            (Some((l, _)), _) => (level_tone(*l), level_word(*l).to_owned(), level_tone(*l)),
            (None, true) => (Tone::Unknown, "SYSTEM".to_owned(), Tone::Accent),
            (None, false) => (
                Tone::Unknown,
                if d.bus == Bus::Usb { "USB" } else { d.kind() }.to_owned(),
                Tone::Neutral,
            ),
        };
        Some((
            disk_title(d),
            disk_subtitle(d),
            human::bytes(d.size),
            tone,
            badge,
            bt,
        ))
    }

    /// The SMART panel: word, tone, text (none before an answer).
    pub fn health_view(&self) -> Option<(String, Tone, String)> {
        let (n, r) = self.health.as_ref()?;
        if self.disk().map(|d| &d.node) != Some(n) {
            return None;
        }
        Some(match r {
            Ok((l, t)) => (level_word(*l).to_owned(), level_tone(*l), t.clone()),
            Err(e) => ("UNKNOWN".into(), Tone::Unknown, e.clone()),
        })
    }

    pub fn disks_note(&self) -> &'static str {
        if self.loaded {
            "No disks found. Connect the disk and press F5, or rescue an image file."
        } else {
            "Looking for disks…"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivesalvage_appcore::rescue::CheckRow;

    pub fn disk(node: &str, system: bool) -> Disk {
        Disk {
            name: node.trim_start_matches("/dev/").into(),
            node: node.into(),
            model: "Virtual Disk".into(),
            vendor: "DSTEST".into(),
            serial: Some("S1".into()),
            size: 1 << 30,
            logical_block: 512,
            rotational: true,
            removable: false,
            bus: Bus::Usb,
            mounts: Vec::new(),
            system,
            transport: None,
        }
    }

    fn pre(refuse: bool, resume: bool) -> Preflight {
        Preflight {
            checks: vec![
                CheckRow {
                    name: "same-disk".into(),
                    outcome: if refuse { "refuse" } else { "pass" }.into(),
                    detail: "the destination is on another disk".into(),
                },
                CheckRow {
                    name: "zfs-member".into(),
                    outcome: "warn".into(),
                    detail: "a ZFS pool member".into(),
                },
            ],
            refused: refuse,
            resume,
            ..Preflight::default()
        }
    }

    #[test]
    fn gates_in_order_and_stale_checks_are_dropped() {
        let mut r = Rescue {
            today: "2026-12-23".into(),
            ..Rescue::default()
        };
        assert_eq!(r.blocker().unwrap(), "Pick a disk or an image file");
        assert!(r
            .set_disks(vec![disk("/dev/sdx", false), disk("/dev/sdy", true)])
            .is_none());
        assert_eq!(r.select(0).unwrap(), PathBuf::from("/dev/sdx"));
        assert_eq!(r.name, "Virtual_Disk_S1");
        assert!(r.blocker().unwrap().contains("rescue folder"));
        r.set_folder("/rescue".into());
        assert_eq!(r.blocker().unwrap(), "Allow reading this disk first");
        r.set_flag(Flag::AllowDevice, true);
        assert_eq!(r.blocker().unwrap(), "Checking…");
        let (g, o) = r.check().unwrap();
        assert!(o.allow_device);
        assert_eq!(
            o.folder,
            PathBuf::from("/rescue/Virtual_Disk_S1-2026-12-23")
        );
        // A change before the answer: the answer is dropped.
        r.set_retries(2);
        assert!(!r.set_preflight(g, Ok(pre(false, false))));
        let (g, o) = r.check().unwrap();
        assert_eq!(o.retry_passes, Some(2));
        assert!(r.set_preflight(g, Ok(pre(true, false))));
        assert_eq!(r.blocker().unwrap(), "A safety check refuses this rescue");
        let lines = r.check_lines();
        assert_eq!(lines[0].0, "Same disk");
        assert_eq!(lines[0].3, "REFUSE");
        assert!(r.start().is_none());
        r.set_flag(Flag::AllowPlacement, true);
        let (g, _) = r.check().unwrap();
        r.set_preflight(g, Ok(pre(false, true)));
        assert!(r.blocker().is_none());
        assert_eq!(r.check_lines()[0].3, "RESUME");
        // The disk is gone: no source.
        r.set_disks(vec![disk("/dev/sdy", true)]);
        assert!(r.source.is_none());
        assert_eq!(r.row(0).unwrap().4, "SYSTEM");
    }

    #[test]
    fn a_run_with_a_live_map_ends_with_a_summary() {
        let mut r = Rescue::default();
        r.set_file("/images/old disk.img".into());
        assert_eq!(r.name, "old_disk");
        r.set_folder("/rescue".into());
        let (g, o) = r.check().unwrap();
        assert!(!o.allow_device);
        r.set_preflight(g, Ok(pre(false, false)));
        let o = r.start().unwrap();
        assert!(r.busy());
        assert!(r.start().is_none());
        r.event(
            "10:00:00",
            JobEvent::MapReset(SectorMap::new(0..1000, SECTOR)),
        );
        r.event(
            "10:00:01",
            JobEvent::Map(vec![(0..600, Cell::Good), (600..610, Cell::Bad)]),
        );
        r.event("10:00:01", JobEvent::Fraction(Some(0.6), "copying".into()));
        r.event("10:00:02", JobEvent::Step("read error at 0x4b000".into()));
        assert_eq!(r.headline().0, "copying");
        let s = r.stats();
        assert_eq!(s[1].1, human::bytes(10 * 512));
        assert!(r.stop());
        assert!(!r.stop());
        r.finish(
            Ok(Outcome {
                end: "finished".into(),
                verdict: "X of Y rescued".into(),
                rescued: 900,
                domain: 1000,
                bad: 100,
                notes: Vec::new(),
                image: o.image(),
                mapfile: o.mapfile(),
            }),
            12.0,
        );
        assert_eq!(r.phase, Phase::Problems);
        assert_eq!(r.word().0, "DAMAGED");
        assert_eq!(r.image(), Some(Path::new("/rescue/old_disk/old_disk.img")));
        assert!(r.result_stats().iter().any(|s| s.0 == "Map"));
        // Checked again before the next run (it resumes).
        assert!(r.preflight.is_none());
        r.finish(Err("boom".into()), 0.0);
        assert_eq!(r.headline(), ("boom".into(), Tone::Bad));
    }
}
