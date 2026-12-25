// SPDX-License-Identifier: GPL-3.0-or-later
//! The "Data tapes & archives" page's state machine, free of any toolkit.
//! Two tabs: Read a tape (the SCSI tape drives, a drive's identity,
//! cartridge and TapeAlert flags, the read options, tape motion behind its
//! opt-in, the live read and the tape files it made) and Archives (open an
//! archive, a `.bkf`, a tape read folder or one of its tape files, the
//! backup sets of an MTF backup and its further media, the members with
//! what was recovered, extraction into a new folder). Nothing is ever
//! written to a tape; new folders always get new names.
//!
//! Provenance: original code over appcore's `datatape` and `archives`.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use drivesalvage_appcore::archives::{
    status_explain, ExtractRequest, Extracted, Opened, SetFlags, Source,
};
use drivesalvage_appcore::datatape::{
    motion_name, Drive, DriveView, Motion, ReadOptions, ReadOutcome, ReadProgress, TapeEvent,
    BUFFERS,
};

use crate::archtree::{ArchTree, Filter};
use crate::backend::pages_b::JobEvent;
use crate::backup::Tone;
use crate::human;
use crate::images::free_name;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Idle,
    Working,
    Stopping,
    Done,
    Problems,
    Stopped,
    Failed,
}

impl Phase {
    pub fn busy(self) -> bool {
        matches!(self, Phase::Working | Phase::Stopping)
    }

    /// The badge word.
    /// The state of a job that runs or ran (`Idle`: none ran; the page
    /// decides between Needs input and Ready).
    pub fn status(self) -> crate::status::Status {
        use crate::status::Status;
        match self {
            Phase::Idle => Status::NeedsInput,
            Phase::Working => Status::Working,
            Phase::Stopping => Status::Stopping,
            Phase::Done => Status::Complete,
            Phase::Problems => Status::Damaged,
            Phase::Stopped => Status::Stopped,
            Phase::Failed => Status::Failed,
        }
    }

    pub fn word(self) -> (&'static str, Tone) {
        self.status().pair()
    }
}

fn log_push(log: &mut Vec<(String, String)>, time: &str, s: impl Into<String>) {
    log.push((time.to_owned(), s.into()));
    if log.len() > 2000 {
        log.drain(..500);
    }
}

// ---- Read a tape --------------------------------------------------------------

/// The Read a tape tab.
#[derive(Debug, Clone, Default)]
pub struct TapeTab {
    pub drives: Vec<Drive>,
    /// The drive list was read.
    pub listed: bool,
    pub current: usize,
    /// The current drive's identity (`None`: not asked yet).
    pub view: Option<Result<DriveView, String>>,
    pub identifying: bool,
    /// Where new tape reads go (a new folder inside).
    pub parent: Option<PathBuf>,
    pub opts: ReadOptions,
    /// Index into [`BUFFERS`].
    pub buffer: usize,
    pub phase: Phase,
    pub progress: Option<ReadProgress>,
    pub log: Vec<(String, String)>,
    pub outcome: Option<ReadOutcome>,
    pub error: Option<String>,
    /// The folder being read into.
    pub out: Option<PathBuf>,
    pub moving: Option<Motion>,
    pub moved: Option<Result<String, String>>,
}

impl TapeTab {
    pub fn busy(&self) -> bool {
        self.phase.busy() || self.moving.is_some()
    }

    pub fn drive(&self) -> Option<&Drive> {
        self.drives.get(self.current)
    }

    /// A new drive list; returns the drive to identify when the current
    /// one changed.
    pub fn set_drives(&mut self, v: Vec<Drive>) -> Option<PathBuf> {
        let before = self.drive().map(|d| d.node.clone());
        self.drives = v;
        self.listed = true;
        self.current = before
            .as_ref()
            .and_then(|b| self.drives.iter().position(|d| &d.node == b))
            .unwrap_or(0);
        let now = self.drive().map(|d| d.node.clone());
        if now != before || self.view.is_none() {
            self.view = None;
            now
        } else {
            None
        }
    }

    /// Choose drive `i`; returns its node to identify.
    pub fn select(&mut self, i: usize) -> Option<PathBuf> {
        if i >= self.drives.len() || self.busy() {
            return None;
        }
        self.current = i;
        self.view = None;
        self.drive().map(|d| d.node.clone())
    }

    /// Identify `node` (again).
    pub fn identify(&mut self) -> Option<PathBuf> {
        if self.identifying || self.busy() {
            return None;
        }
        let n = self.drive()?.node.clone();
        self.identifying = true;
        Some(n)
    }

    pub fn set_view(&mut self, node: &Path, r: Result<DriveView, String>) {
        self.identifying = false;
        if self.drive().is_some_and(|d| d.node == node) {
            self.view = Some(r);
        }
    }

    pub fn set_buffer(&mut self, i: usize) {
        self.buffer = i.min(BUFFERS.len() - 1);
        self.opts.buffer = BUFFERS[self.buffer].0;
    }

    /// The new folder a read would go into: `PARENT/tape-DATE`, or `-2`,
    /// `-3`, ... when that exists.
    pub fn output(&self, today: &str, exists: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
        let p = self.parent.as_ref()?;
        Some(free_name(exists, &|n| {
            p.join(if n == 0 {
                format!("tape-{today}")
            } else {
                format!("tape-{today}-{n}")
            })
        }))
    }

    /// Why a read cannot start now.
    pub fn blocker(&self, today: &str, exists: &dyn Fn(&Path) -> bool) -> Option<String> {
        if self.busy() {
            return Some("A job is running".into());
        }
        if self.drives.is_empty() {
            return Some("No tape drive was found".into());
        }
        if let Some(Ok(v)) = &self.view {
            if !v.loaded {
                return Some(format!("The drive is not ready: {}", v.ready));
            }
        }
        let Some(out) = self.output(today, exists) else {
            return Some("Choose where the tape files go".into());
        };
        ReadOptions {
            out,
            ..self.opts.clone()
        }
        .blocker()
    }

    /// Start a read: the drive and the options.
    pub fn start(
        &mut self,
        time: &str,
        today: &str,
        exists: &dyn Fn(&Path) -> bool,
    ) -> Option<(PathBuf, ReadOptions)> {
        if self.blocker(today, exists).is_some() {
            return None;
        }
        let node = self.drive()?.node.clone();
        let out = self.output(today, exists)?;
        let o = ReadOptions {
            out: out.clone(),
            ..self.opts.clone()
        };
        self.phase = Phase::Working;
        self.progress = None;
        self.outcome = None;
        self.error = None;
        self.out = Some(out.clone());
        self.log.clear();
        log_push(
            &mut self.log,
            time,
            format!("Reading {} into {}", node.display(), out.display()),
        );
        Some((node, o))
    }

    pub fn event(&mut self, time: &str, e: TapeEvent) {
        match e {
            TapeEvent::Step(s) | TapeEvent::Line(s) => log_push(&mut self.log, time, s),
            TapeEvent::Progress(p) => self.progress = Some(p),
        }
    }

    pub fn stop(&mut self) -> bool {
        if self.phase != Phase::Working {
            return false;
        }
        self.phase = Phase::Stopping;
        true
    }

    pub fn finish(&mut self, time: &str, r: Result<ReadOutcome, String>) {
        let stopping = self.phase == Phase::Stopping;
        match r {
            Ok(o) => {
                log_push(&mut self.log, time, o.verdict());
                for n in &o.notes {
                    log_push(&mut self.log, time, n.clone());
                }
                self.phase = if stopping && o.end == "interrupted" {
                    Phase::Stopped
                } else if o.bad_blocks > 0 || o.stopped_on_error {
                    Phase::Problems
                } else {
                    Phase::Done
                };
                self.outcome = Some(o);
            }
            Err(e) => {
                log_push(&mut self.log, time, e.clone());
                self.phase = if stopping {
                    Phase::Stopped
                } else {
                    Phase::Failed
                };
                self.error = Some(e);
            }
        }
    }

    /// Move the tape: the drive, the movement and the opt-in.
    pub fn motion(&mut self, m: Motion) -> Option<(PathBuf, Motion, bool)> {
        if self.busy() || !self.opts.allow_motion {
            return None;
        }
        let node = self.drive()?.node.clone();
        self.moving = Some(m);
        self.moved = None;
        Some((node, m, self.opts.allow_motion))
    }

    pub fn motion_done(&mut self, time: &str, r: Result<String, String>) {
        let what = self.moving.take().map_or("Tape motion", motion_name);
        log_push(
            &mut self.log,
            time,
            match &r {
                Ok(s) => s.clone(),
                Err(e) => format!("{what}: {e}"),
            },
        );
        self.moved = Some(r);
        // The position changed: what identify showed is stale.
        self.view = None;
    }

    /// The headline and its tone.
    pub fn headline(&self) -> (String, Tone) {
        if let Some(m) = self.moving {
            return (format!("{}…", motion_name(m)), Tone::Accent);
        }
        match self.phase {
            Phase::Working => (
                match &self.progress {
                    Some(p) => format!(
                        "Reading tape file {} · {} so far",
                        p.file + 1,
                        human::bytes(p.bytes)
                    ),
                    None => "Reading the tape…".into(),
                },
                Tone::Accent,
            ),
            Phase::Stopping => ("Stopping after the current block…".into(), Tone::Warn),
            Phase::Done | Phase::Problems => (
                self.outcome
                    .as_ref()
                    .map(|o| o.verdict())
                    .unwrap_or_default(),
                if self.phase == Phase::Done {
                    Tone::Good
                } else {
                    Tone::Warn
                },
            ),
            Phase::Stopped => (
                "Stopped: the tape files read so far, the map and the report are kept".into(),
                Tone::Unknown,
            ),
            Phase::Failed => (
                self.error
                    .clone()
                    .unwrap_or_else(|| "The read failed".into()),
                Tone::Bad,
            ),
            Phase::Idle => match &self.moved {
                Some(Ok(s)) => (s.clone(), Tone::Good),
                Some(Err(e)) => (e.clone(), Tone::Bad),
                None if self.drives.is_empty() && self.listed => (
                    "No SCSI tape drive was found. Connect the drive (SAS or SCSI) and press F5."
                        .into(),
                    Tone::Neutral,
                ),
                None => (
                    "Choose a drive and a folder, then Read tape. The tape is only read.".into(),
                    Tone::Neutral,
                ),
            },
        }
    }

    /// Counts: tape files, blocks, data, bad blocks.
    pub fn stats(&self) -> Vec<(String, String, Tone)> {
        let (files, blocks, bytes, bad) = match (&self.outcome, &self.progress) {
            (Some(o), _) => (o.files.len() as u64, o.blocks, o.bytes, o.bad_blocks),
            (None, Some(p)) => (
                u64::from(p.files_done) + u64::from(p.file_blocks > 0),
                p.blocks,
                p.bytes,
                p.bad_blocks,
            ),
            (None, None) => (0, 0, 0, 0),
        };
        vec![
            ("Tape files".into(), human::count(files), Tone::Neutral),
            ("Blocks".into(), human::count(blocks), Tone::Neutral),
            ("Data".into(), human::bytes(bytes), Tone::Neutral),
            (
                "Bad blocks".into(),
                human::count(bad),
                if bad > 0 { Tone::Bad } else { Tone::Good },
            ),
        ]
    }

    /// The tape files of the last read: title, subtitle, badge, tone, and
    /// whether the Archives tab can open it.
    pub fn files(&self) -> Vec<(String, String, String, Tone, bool)> {
        let Some(o) = &self.outcome else {
            return Vec::new();
        };
        o.files
            .iter()
            .map(|f| {
                let tone = if f.bad_blocks > 0 {
                    Tone::Warn
                } else {
                    Tone::Good
                };
                let mut sub = format!(
                    "{} · {} · {} blocks",
                    f.detail,
                    human::bytes(f.bytes),
                    human::count(f.blocks)
                );
                if f.bad_blocks > 0 {
                    sub.push_str(&format!(" · {} bad", human::count(f.bad_blocks)));
                }
                sub.push_str(&format!(" · ended by {}", f.ended_by));
                (
                    format!("Tape file {} ({})", f.index, f.image),
                    sub,
                    f.format.to_uppercase(),
                    tone,
                    f.opens() && o.whole.is_none(),
                )
            })
            .collect()
    }

    /// The archive to open for tape file `i` (or the whole folder of an
    /// MTF or LTFS tape).
    pub fn open_target(&self, i: Option<usize>) -> Option<PathBuf> {
        let o = self.outcome.as_ref()?;
        match i {
            None => o.whole.map(|_| o.out.clone()),
            Some(i) => o.files.get(i).map(|f| o.out.join(&f.image)),
        }
    }

    /// Label/value pairs of the current drive.
    pub fn drive_props(&self) -> Vec<(String, String, Tone)> {
        let Some(d) = self.drive() else {
            return Vec::new();
        };
        let mut v = vec![(
            "Device".to_owned(),
            d.node.display().to_string(),
            Tone::Neutral,
        )];
        if let Some(sg) = &d.sg {
            v.push((
                "SCSI generic".into(),
                sg.display().to_string(),
                Tone::Neutral,
            ));
        }
        match &self.view {
            Some(Ok(view)) => {
                for (k, val) in &view.props {
                    let t = if k == "Status" {
                        if view.loaded {
                            Tone::Good
                        } else {
                            Tone::Warn
                        }
                    } else {
                        Tone::Neutral
                    };
                    v.push((k.clone(), val.clone(), t));
                }
            }
            Some(Err(e)) => v.push(("Problem".into(), e.clone(), Tone::Bad)),
            None => {
                v.push(("Model".into(), d.name(), Tone::Neutral));
                v.push(("Revision".into(), d.revision.clone(), Tone::Neutral));
            }
        }
        v
    }

    /// TapeAlert: one line per flag set (text, tone), or why there is none.
    pub fn alerts(&self) -> (Vec<(String, Tone)>, String) {
        match &self.view {
            Some(Ok(v)) => match &v.alerts {
                Some(a) if a.is_empty() => (Vec::new(), "TapeAlert: no flags set".into()),
                Some(a) => (
                    a.iter()
                        .map(|f| {
                            (
                                format!("{:02X}h {} ({})", f.flag, f.name, f.severity),
                                match f.severity.as_str() {
                                    "critical" => Tone::Bad,
                                    "warning" => Tone::Warn,
                                    _ => Tone::Neutral,
                                },
                            )
                        })
                        .collect(),
                    format!("TapeAlert: {}", human::plural(a.len() as u64, "flag", "flags")),
                ),
                None => (
                    Vec::new(),
                    "TapeAlert: the drive has no log page 12h (page 2Eh is not read: reading it clears the drive's flags)".into(),
                ),
            },
            _ => (Vec::new(), String::new()),
        }
    }
}

// ---- Archives --------------------------------------------------------------------

/// The Archives tab.
#[derive(Debug, Clone, Default)]
pub struct ArchTab {
    pub source: Option<Source>,
    pub opening: bool,
    pub open_fraction: Option<f64>,
    pub open_status: String,
    pub opened: Option<Opened>,
    pub open_error: Option<String>,
    pub tree: ArchTree,
    pub current: usize,
    pub include_damaged: bool,
    /// Where new folders of extracted files go (default: next to the input).
    pub out_parent: Option<PathBuf>,
    pub phase: Phase,
    pub fraction: Option<f64>,
    pub progress: String,
    pub log: Vec<(String, String)>,
    pub extracted: Option<Extracted>,
    pub error: Option<String>,
}

impl ArchTab {
    pub fn busy(&self) -> bool {
        self.phase.busy() || self.opening
    }

    /// Open `src`; returns it when it is to be read.
    pub fn open(&mut self, src: Source) -> Option<Source> {
        if self.busy() {
            return None;
        }
        self.source = Some(src.clone());
        self.opening = true;
        self.open_fraction = None;
        self.open_status = String::new();
        self.opened = None;
        self.open_error = None;
        self.tree = ArchTree::default();
        self.current = 0;
        self.extracted = None;
        self.error = None;
        if !self.phase.busy() {
            self.phase = Phase::Idle;
        }
        Some(src)
    }

    /// Read the archive again with one more medium after the others.
    pub fn add_next(&mut self, p: PathBuf) -> Option<Source> {
        let mut src = self.source.clone()?;
        if src.path == p || src.next.contains(&p) {
            return None;
        }
        src.next.push(p);
        self.open(src)
    }

    pub fn open_event(&mut self, e: JobEvent) {
        if let JobEvent::Fraction(f, s) = e {
            self.open_fraction = f.map(|f| f.clamp(0.0, 1.0));
            self.open_status = s;
        }
    }

    /// The archive was read; false when it is no longer the one asked for.
    pub fn set_opened(&mut self, src: &Source, r: Result<Opened, String>) -> bool {
        if self.source.as_ref() != Some(src) {
            return false;
        }
        self.opening = false;
        match r {
            Ok(o) => {
                self.tree = ArchTree::from_members(&o.report.members);
                self.opened = Some(o);
            }
            Err(e) => self.open_error = Some(e),
        }
        true
    }

    pub fn set_filter(&mut self, f: Filter) {
        if self.tree.set_filter(f) {
            self.current = 0;
        }
    }

    /// The folder new folders go into.
    pub fn out_dir(&self) -> Option<PathBuf> {
        self.out_parent.clone().or_else(|| {
            let p = &self.source.as_ref()?.path;
            p.parent().map(Path::to_path_buf)
        })
    }

    /// The new folder an extraction would write into.
    pub fn output(&self, exists: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
        let dir = self.out_dir()?;
        let src = self.source.as_ref()?;
        let stem = src
            .path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "archive".into());
        Some(free_name(exists, &|n| {
            dir.join(if n == 0 {
                format!("{stem}-files")
            } else {
                format!("{stem}-files-{n}")
            })
        }))
    }

    /// The member paths "Extract chosen" takes (empty: nothing chosen).
    pub fn chosen(&self) -> Vec<String> {
        match &self.opened {
            Some(o) => self.tree.chosen(self.current, &o.report.members),
            None => Vec::new(),
        }
    }

    /// The request for all members (`all`) or the chosen ones.
    pub fn request(
        &self,
        all: bool,
        exists: &dyn Fn(&Path) -> bool,
    ) -> Result<ExtractRequest, String> {
        if self.busy() {
            return Err("A job is running".into());
        }
        let o = self.opened.as_ref().ok_or("Open an archive first")?;
        let paths = if all { Vec::new() } else { self.chosen() };
        if !all && paths.is_empty() {
            return Err("Choose members first (select a row, or mark rows with Space)".into());
        }
        let out = self.output(exists).ok_or("Choose a folder for the files")?;
        let req = ExtractRequest {
            source: o.source.clone(),
            map: o.map.clone(),
            out,
            paths,
            include_damaged: self.include_damaged,
        };
        match req.blocker() {
            Some(b) => Err(b),
            None => Ok(req),
        }
    }

    pub fn start(&mut self, time: &str, req: &ExtractRequest) {
        self.phase = Phase::Working;
        self.fraction = None;
        self.extracted = None;
        self.error = None;
        self.progress = "Extracting…".into();
        log_push(
            &mut self.log,
            time,
            format!(
                "Extracting {} into {}",
                if req.paths.is_empty() {
                    "every member".to_owned()
                } else {
                    human::plural(req.paths.len() as u64, "member", "members")
                },
                req.out.display()
            ),
        );
    }

    pub fn event(&mut self, time: &str, e: JobEvent) {
        match e {
            JobEvent::Fraction(f, s) => {
                self.fraction = f.map(|f| f.clamp(0.0, 1.0));
                if !s.is_empty() {
                    self.progress = s;
                }
            }
            JobEvent::Step(s) => log_push(&mut self.log, time, s),
            _ => {}
        }
    }

    pub fn stop(&mut self) -> bool {
        if self.phase != Phase::Working {
            return false;
        }
        self.phase = Phase::Stopping;
        true
    }

    pub fn finish(&mut self, time: &str, r: Result<Extracted, String>) {
        let stopping = self.phase == Phase::Stopping;
        match r {
            Ok(x) => {
                log_push(&mut self.log, time, x.verdict());
                self.phase = if x.damaged() > 0
                    || !x.report.errors.is_empty()
                    || !x.report.skipped.is_empty()
                    || !x.complete
                    || x.report.written.is_empty()
                {
                    Phase::Problems
                } else {
                    Phase::Done
                };
                self.extracted = Some(x);
            }
            Err(e) => {
                log_push(&mut self.log, time, e.clone());
                self.phase = if stopping {
                    Phase::Stopped
                } else {
                    Phase::Failed
                };
                self.error = Some(e);
            }
        }
    }

    pub fn headline(&self) -> (String, Tone) {
        if self.opening {
            return (
                if self.open_status.is_empty() {
                    "Reading the archive…".into()
                } else {
                    format!("Reading the archive: {}", self.open_status)
                },
                Tone::Accent,
            );
        }
        match self.phase {
            Phase::Working => (self.progress.clone(), Tone::Accent),
            Phase::Stopping => ("Stopping…".into(), Tone::Warn),
            Phase::Done | Phase::Problems => (
                self.extracted
                    .as_ref()
                    .map(|x| x.verdict())
                    .unwrap_or_default(),
                if self.phase == Phase::Done {
                    Tone::Good
                } else {
                    Tone::Warn
                },
            ),
            Phase::Stopped => (
                "Stopped: the files written so far are kept".into(),
                Tone::Unknown,
            ),
            Phase::Failed => (
                self.error
                    .clone()
                    .unwrap_or_else(|| "The extraction failed".into()),
                Tone::Bad,
            ),
            Phase::Idle => match (&self.opened, &self.open_error) {
                (_, Some(e)) => (e.clone(), Tone::Bad),
                (Some(o), _) => {
                    let s = &o.report.summary;
                    let bad = s.damaged + s.lost + s.encrypted + s.unsupported;
                    (
                        format!(
                            "{}: {}{}",
                            o.report.detail,
                            human::plural(s.members, "member", "members"),
                            if bad > 0 {
                                format!(", {} not intact", human::count(bad))
                            } else {
                                ", all intact".into()
                            }
                        ),
                        if bad > 0 { Tone::Warn } else { Tone::Good },
                    )
                }
                (None, None) => (
                    "Open an archive, an NTBackup or Backup Exec .bkf file, or a tape read folder."
                        .into(),
                    Tone::Neutral,
                ),
            },
        }
    }

    /// The detail pane: the selected member, or the archive's notes.
    pub fn detail(&self) -> String {
        let Some(o) = &self.opened else {
            return String::new();
        };
        if let Some(t) = self.tree.folder_text(self.current) {
            return t;
        }
        // No row (an empty archive, or the filter hides every member):
        // the archive's notes.
        self.tree
            .member(self.current)
            .and_then(|i| o.member_detail(i))
            .unwrap_or_else(|| o.notes())
    }

    /// An explanation of the selected member's state, if it is not intact.
    pub fn explain(&self) -> String {
        let Some(o) = &self.opened else {
            return String::new();
        };
        self.tree
            .member(self.current)
            .and_then(|i| o.report.members.get(i))
            .and_then(|m| status_explain(m.status))
            .unwrap_or_default()
            .to_owned()
    }

    /// MTF backup sets: title, details, badge, its tone and explanation.
    pub fn sets(&self) -> Vec<(String, String, String, Tone, String)> {
        let Some(o) = &self.opened else {
            return Vec::new();
        };
        o.sets()
            .into_iter()
            .map(|(t, d, f): (String, String, SetFlags)| {
                let (badge, why) = f.badge().unwrap_or(("", ""));
                let tone = if f.encrypted || f.password {
                    Tone::Unknown
                } else if badge.is_empty() {
                    Tone::Good
                } else {
                    Tone::Warn
                };
                (t, d, badge.to_owned(), tone, why.to_owned())
            })
            .collect()
    }

    /// Encrypted or password-protected members or sets are there: the
    /// banner that says they are never decrypted.
    pub fn locked_note(&self) -> Option<String> {
        let o = self.opened.as_ref()?;
        let s = &o.report.summary;
        let sets_locked = o
            .report
            .mtf
            .as_ref()
            .is_some_and(|m| m.sets.iter().any(|x| x.encrypted || x.password));
        if s.encrypted == 0 && !sets_locked {
            return None;
        }
        Some(format!(
            "{} encrypted or password-protected. drivesalvage lists them but never decrypts them or tries a password; restore them with the program that made the backup and its password.",
            if s.encrypted > 0 {
                format!("{} are", human::plural(s.encrypted, "member", "members"))
            } else {
                "Some backup sets are".into()
            }
        ))
    }

    /// What the opened input is, the mapfile and further media.
    pub fn props(&self) -> Vec<(String, String, Tone)> {
        self.opened
            .as_ref()
            .map(|o| {
                o.props()
                    .into_iter()
                    .map(|(k, v)| {
                        let t = if k == "Not recovered" || k == "Missing in the input" {
                            Tone::Warn
                        } else {
                            Tone::Neutral
                        };
                        (k, v, t)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// "12 files · 3 not intact".
    pub fn summary(&self) -> String {
        let Some(o) = &self.opened else {
            return String::new();
        };
        let s = &o.report.summary;
        let bad = s.damaged + s.lost + s.encrypted + s.unsupported;
        let mut t = human::plural(s.members, "member", "members");
        if bad > 0 {
            t.push_str(&format!(" · {} not intact", human::count(bad)));
        }
        if self.tree.marked() > 0 {
            t.push_str(&format!(
                " · {} marked",
                human::count(self.tree.marked() as u64)
            ));
        }
        t
    }
}

/// The page: its two tabs.
#[derive(Debug, Clone, Default)]
pub struct Archives {
    /// 0: Read a tape, 1: Archives.
    pub tab: i32,
    pub tape: TapeTab,
    pub arch: ArchTab,
}

impl Archives {
    pub fn busy(&self) -> bool {
        self.tape.busy() || self.arch.busy()
    }

    /// How the last job ended (the job-end notification): finished, and a
    /// line.
    pub fn job_end(&self) -> (bool, String) {
        let (p, e, v) = if self.tape.phase != Phase::Idle && !self.arch.phase.busy() {
            (
                self.tape.phase,
                &self.tape.error,
                self.tape.outcome.as_ref().map(|o| o.verdict()),
            )
        } else {
            (
                self.arch.phase,
                &self.arch.error,
                self.arch.extracted.as_ref().map(|x| x.verdict()),
            )
        };
        match p {
            Phase::Stopped | Phase::Failed => (
                false,
                e.as_deref()
                    .map(drivesalvage_appcore::human::error)
                    .unwrap_or_default(),
            ),
            _ => (true, v.unwrap_or_default()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivesalvage_appcore::archives::{Kind, Member, Report, Status, Summary, What};
    use drivesalvage_appcore::datatape::TapeFile;

    fn drive(n: u32) -> Drive {
        Drive {
            node: PathBuf::from(format!("/dev/nst{n}")),
            sg: None,
            vendor: "DSTEST".into(),
            model: format!("LTO {n}"),
            revision: "1".into(),
            address: format!("{n}:0:0:0"),
        }
    }

    fn none(_: &Path) -> bool {
        false
    }

    #[test]
    fn a_read_needs_a_drive_a_folder_and_the_opt_in_to_rewind() {
        let mut t = TapeTab::default();
        assert_eq!(
            t.blocker("2026-12-23", &none).unwrap(),
            "No tape drive was found"
        );
        assert_eq!(
            t.set_drives(vec![drive(0), drive(1)]),
            Some(PathBuf::from("/dev/nst0"))
        );
        assert_eq!(
            t.blocker("2026-12-23", &none).unwrap(),
            "Choose where the tape files go"
        );
        t.parent = Some(PathBuf::from("/nonexistent-ds/tapes"));
        assert_eq!(
            t.output("2026-12-23", &|p| p.ends_with("tape-2026-12-23")),
            Some(PathBuf::from("/nonexistent-ds/tapes/tape-2026-12-23-2"))
        );
        t.opts.rewind = true;
        assert!(t
            .blocker("2026-12-23", &none)
            .unwrap()
            .contains("Allow tape motion"));
        assert!(
            t.motion(Motion::Rewind).is_none(),
            "no motion without the opt-in"
        );
        t.opts.allow_motion = true;
        assert_eq!(t.blocker("2026-12-23", &none), None);
        let (node, m, ok) = t.motion(Motion::Rewind).unwrap();
        assert_eq!(
            (node, m, ok),
            (PathBuf::from("/dev/nst0"), Motion::Rewind, true)
        );
        assert!(t.busy());
        assert_eq!(t.headline().0, "Rewind…");
        t.motion_done("10:00:00", Ok("REWIND: done".into()));
        assert!(!t.busy());
        assert_eq!(t.select(1), Some(PathBuf::from("/dev/nst1")));
        // The same list again keeps the drive and its identity.
        t.set_view(Path::new("/dev/nst1"), Err("no cartridge".into()));
        assert_eq!(t.set_drives(vec![drive(0), drive(1)]), None);
        assert_eq!(t.current, 1);
        t.set_buffer(99);
        assert_eq!(t.opts.buffer, BUFFERS.last().unwrap().0);
        let (node, o) = t.start("10:00:01", "2026-12-23", &none).unwrap();
        assert_eq!(node, PathBuf::from("/dev/nst1"));
        assert!(o.rewind && o.allow_motion);
        assert!(
            t.start("10:00:01", "2026-12-23", &none).is_none(),
            "one at a time"
        );
        t.event(
            "10:00:02",
            TapeEvent::Progress(ReadProgress {
                file: 1,
                files_done: 1,
                blocks: 10,
                bytes: 5000,
                bad_blocks: 1,
                file_blocks: 3,
            }),
        );
        assert_eq!(t.stats()[0].1, "2");
        assert_eq!(t.stats()[3].2, Tone::Bad);
        assert!(t.headline().0.contains("tape file 2"));
        assert!(t.stop());
        t.finish(
            "10:00:03",
            Ok(ReadOutcome {
                out: o.out.clone(),
                drive: "DSTEST LTO 1".into(),
                files: vec![TapeFile {
                    index: 0,
                    image: "file-0000.bin".into(),
                    blocks: 10,
                    bytes: 5000,
                    bad_blocks: 1,
                    format: "tar".into(),
                    detail: "tar (POSIX ustar)".into(),
                    ended_by: "filemark".into(),
                }],
                blocks: 10,
                bytes: 5000,
                bad_blocks: 1,
                end: "interrupted".into(),
                stopped_on_error: true,
                notes: vec![],
                whole: None,
            }),
        );
        assert_eq!(t.phase, Phase::Stopped);
        let f = t.files();
        assert!(f[0].4, "a tar tape file opens");
        assert_eq!(t.open_target(Some(0)), Some(o.out.join("file-0000.bin")));
        assert_eq!(t.open_target(None), None);
    }

    fn opened(members: Vec<Member>) -> Opened {
        let report = Report {
            format: "tar".into(),
            detail: "tar".into(),
            summary: Summary::of(&members),
            members,
            complete: true,
            ..Report::default()
        };
        Opened {
            source: Source::new("/nonexistent-ds/a.tar"),
            what: What::File,
            map: None,
            report,
        }
    }

    #[test]
    fn the_archives_tab_opens_chooses_and_extracts() {
        let mut a = ArchTab::default();
        assert!(a.request(true, &none).is_err());
        let src = a.open(Source::new("/nonexistent-ds/a.tar")).unwrap();
        assert!(a.busy());
        assert!(a.open(Source::new("/x")).is_none(), "one at a time");
        let mut b = Member::new("d/b.bin", Kind::File);
        b.size = 10;
        b.status = Status::Encrypted;
        let mut c = Member::new("d/c.txt", Kind::File);
        c.size = 5;
        assert!(!a.set_opened(&Source::new("/other"), Err("x".into())));
        assert!(a.set_opened(&src, Ok(opened(vec![b, c]))));
        assert!(!a.busy());
        assert!(a.locked_note().unwrap().contains("never decrypts"));
        assert!(a.headline().0.contains("1 not intact"));
        assert_eq!(
            a.output(&|p| p.ends_with("a-files")),
            Some(PathBuf::from("/nonexistent-ds/a-files-2"))
        );
        // Row 0 is d/: everything under it.
        assert_eq!(a.chosen(), ["d/b.bin", "d/c.txt"]);
        a.current = 1;
        assert!(a.explain().contains("never decrypts"));
        assert!(a.detail().contains("d/b.bin"));
        let r = a.request(false, &none).unwrap();
        assert_eq!(r.paths, ["d/b.bin"]);
        a.start("10:00:00", &r);
        assert!(a.busy());
        assert!(a.stop());
        a.finish(
            "10:00:01",
            Err("Cancelled: the files written so far are kept".into()),
        );
        assert_eq!(a.phase, Phase::Stopped);
        // Add the next medium: read again with it.
        let again = a.add_next(PathBuf::from("/nonexistent-ds/b.bkf")).unwrap();
        assert_eq!(again.next, [PathBuf::from("/nonexistent-ds/b.bkf")]);
        assert!(a.opening);
    }
}
