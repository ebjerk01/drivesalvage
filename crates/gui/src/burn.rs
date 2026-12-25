// SPDX-License-Identifier: GPL-3.0-or-later
//! The Burn page's state machine, free of any toolkit: write an image or a
//! folder to an optical disc (a data disc, or an audio CD from a CUE/BIN
//! with audio tracks), or an image to a USB stick or memory card. A dry run
//! always comes first (drive and medium checks, what would be written);
//! the write needs the Writing setting (off by default), the identity of
//! the drive and disc (or the stick) typed exactly as the dry run shows it,
//! and one more confirmation. Any change of a setting throws the dry run
//! away.
//!
//! Provenance: original code over appcore's `burn`; the feature set
//! is that of the 1.0.0-rc2 desktop app's Burn page.
#![forbid(unsafe_code)]

use std::path::PathBuf;

use drivesalvage_appcore::burn::{confirmed, Plan, Request, Written};

use crate::backend::pages_c::JobEvent;
use crate::backup::Tone;

/// A drive or stick the page can write to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub node: PathBuf,
    /// "DSTEST Virtual BD-RE (/dev/sr1)".
    pub title: String,
    /// The drive database's write offset in samples and the entry's name
    /// (optical drives in the database only).
    pub db_offset: Option<(i32, String)>,
}

/// The speed choices: (label, `--speed` value; `None`: the drive's own).
pub const SPEEDS: [(&str, Option<&str>); 8] = [
    ("Drive's choice", None),
    ("Fastest", Some("max")),
    ("1x", Some("1x")),
    ("2x", Some("2x")),
    ("4x", Some("4x")),
    ("8x", Some("8x")),
    ("16x", Some("16x")),
    ("24x", Some("24x")),
];

/// Write offset correction (audio tracks).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Offset {
    /// No correction.
    #[default]
    None,
    /// The drive database's value (`--write-offset auto`).
    Database,
    /// A number of samples.
    Manual,
}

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

#[derive(Debug, Clone)]
pub struct Burn {
    pub loaded: bool,
    /// Listing the targets.
    pub loading: bool,
    /// To a USB stick or memory card (else an optical disc).
    pub usb: bool,
    pub targets: Vec<Target>,
    pub target: usize,
    pub source: Option<PathBuf>,
    /// The source is a folder (mastered on the fly; discs only).
    pub source_dir: bool,
    pub simulate: bool,
    pub erase: bool,
    pub multisession: bool,
    pub verify: bool,
    pub unmount: bool,
    /// Index into [`SPEEDS`].
    pub speed: usize,
    pub offset: Offset,
    pub offset_samples: i32,
    /// The dry run running.
    pub checking: bool,
    /// The last dry run and the request it was for.
    pub plan: Option<(Request, Plan)>,
    /// The dry run could not run at all.
    pub plan_error: Option<String>,
    /// What the user typed to confirm.
    pub typed: String,
    /// The Writing setting.
    pub allowed: bool,
    pub phase: Phase,
    pub fraction: Option<f64>,
    pub progress: String,
    /// The job's steps: (time, text).
    pub log: Vec<(String, String)>,
    pub result: Option<Written>,
    pub error: Option<String>,
    /// What the running (or last) write did: "Write", "Test-write"...
    pub what: String,
}

impl Default for Burn {
    fn default() -> Self {
        Burn {
            loaded: false,
            loading: false,
            usb: false,
            targets: Vec::new(),
            target: 0,
            source: None,
            source_dir: false,
            simulate: false,
            erase: false,
            multisession: false,
            verify: true,
            unmount: false,
            speed: 0,
            offset: Offset::None,
            offset_samples: 0,
            checking: false,
            plan: None,
            plan_error: None,
            typed: String::new(),
            allowed: false,
            phase: Phase::Idle,
            fraction: None,
            progress: String::new(),
            log: Vec::new(),
            result: None,
            error: None,
            what: String::new(),
        }
    }
}

impl Burn {
    pub fn busy(&self) -> bool {
        matches!(self.phase, Phase::Working | Phase::Stopping)
    }

    /// Settings can change (no write running, no dry run running).
    pub fn editable(&self) -> bool {
        !self.busy() && !self.checking
    }

    /// Any change of what or where: the dry run no longer applies.
    pub fn invalidate(&mut self) {
        self.plan = None;
        self.plan_error = None;
        self.typed.clear();
    }

    /// Disc or USB stick; returns whether the target list must be read
    /// again.
    pub fn set_usb(&mut self, usb: bool) -> bool {
        if !self.editable() || usb == self.usb {
            return false;
        }
        self.usb = usb;
        self.targets.clear();
        self.target = 0;
        if usb && self.source_dir {
            // A folder cannot go to a stick.
            self.source = None;
            self.source_dir = false;
        }
        self.invalidate();
        true
    }

    /// A new target list; keeps the chosen one when it is still there.
    pub fn set_targets(&mut self, usb: bool, list: Vec<Target>) {
        self.loading = false;
        if usb != self.usb {
            return;
        }
        self.loaded = true;
        let old = self.current_target().map(|t| t.node.clone());
        self.targets = list;
        self.target = old
            .as_ref()
            .and_then(|o| self.targets.iter().position(|t| &t.node == o))
            .unwrap_or(0);
        if old.as_ref() != self.current_target().map(|t| &t.node) {
            self.invalidate();
        }
    }

    pub fn current_target(&self) -> Option<&Target> {
        self.targets.get(self.target)
    }

    pub fn select_target(&mut self, i: usize) {
        if self.editable() && i < self.targets.len() && i != self.target {
            self.target = i;
            self.invalidate();
        }
    }

    /// The image (or, for a disc, the folder) to write.
    pub fn set_source(&mut self, p: PathBuf, dir: bool) {
        if !self.editable() || (dir && self.usb) {
            return;
        }
        self.source = Some(p);
        self.source_dir = dir;
        self.invalidate();
    }

    /// A switch by name (`simulate`, `erase`, `multisession`, `verify`,
    /// `unmount`).
    pub fn set_flag(&mut self, name: &str, v: bool) {
        if !self.editable() {
            return;
        }
        let f = match name {
            "simulate" => &mut self.simulate,
            "erase" => &mut self.erase,
            "multisession" => &mut self.multisession,
            "verify" => &mut self.verify,
            "unmount" => &mut self.unmount,
            _ => return,
        };
        if *f != v {
            *f = v;
            self.invalidate();
        }
    }

    pub fn set_speed(&mut self, i: usize) {
        if self.editable() && i < SPEEDS.len() && i != self.speed {
            self.speed = i;
            self.invalidate();
        }
    }

    pub fn set_offset(&mut self, o: Offset) {
        if self.editable() && o != self.offset {
            self.offset = o;
            self.invalidate();
        }
    }

    pub fn set_offset_samples(&mut self, n: i32) {
        let n = n.clamp(-5000, 5000);
        if self.editable() && n != self.offset_samples {
            self.offset_samples = n;
            if self.offset == Offset::Manual {
                self.invalidate();
            }
        }
    }

    /// What the dry run and the write are for.
    pub fn request(&self) -> Option<Request> {
        let source = self.source.clone()?;
        let t = self.current_target()?.node.clone();
        Some(if self.usb {
            Request::Usb {
                image: source,
                target: t,
                unmount: self.unmount,
                verify: self.verify,
            }
        } else {
            Request::Disc {
                device: t,
                source,
                simulate: self.simulate,
                erase: self.erase,
                multisession: self.multisession,
                verify: self.verify,
                speed: SPEEDS[self.speed.min(SPEEDS.len() - 1)]
                    .1
                    .map(str::to_owned),
                write_offset: match self.offset {
                    Offset::None => None,
                    Offset::Database => Some("auto".into()),
                    Offset::Manual => Some(self.offset_samples.to_string()),
                },
            }
        })
    }

    /// Why the dry run cannot run now.
    pub fn check_blocker(&self) -> Option<String> {
        if self.busy() {
            return Some("A write is running".into());
        }
        if self.checking {
            return Some("The dry run is running".into());
        }
        if self.targets.is_empty() {
            return Some(if self.usb {
                "Plug in a USB stick or memory card".into()
            } else {
                "Connect an optical drive that can write".into()
            });
        }
        if self.source.is_none() {
            return Some(if self.usb {
                "Choose the image to write".into()
            } else {
                "Choose the image or folder to burn".into()
            });
        }
        None
    }

    /// Start the dry run (nothing is written).
    pub fn start_check(&mut self) -> Option<Request> {
        if self.check_blocker().is_some() {
            return None;
        }
        let r = self.request()?;
        self.invalidate();
        self.checking = true;
        Some(r)
    }

    /// The dry run's answer for `r` (dropped when the settings changed
    /// meanwhile).
    pub fn checked(&mut self, r: Request, p: Result<Plan, String>) {
        self.checking = false;
        if self.request().as_ref() != Some(&r) {
            return;
        }
        match p {
            Ok(p) => self.plan = Some((r, p)),
            Err(e) => self.plan_error = Some(e),
        }
    }

    /// The identity of a dry run that passed.
    pub fn identity(&self) -> Option<&str> {
        let (_, p) = self.plan.as_ref()?;
        p.identity.as_deref().filter(|_| p.ok)
    }

    pub fn set_typed(&mut self, t: &str) {
        if !self.busy() {
            self.typed = t.to_owned();
        }
    }

    /// Why the write cannot start now.
    pub fn write_blocker(&self) -> Option<String> {
        if self.busy() {
            return Some("A write is running".into());
        }
        if self.checking {
            return Some("The dry run is running".into());
        }
        let Some((_, p)) = &self.plan else {
            return Some("Run the dry run first (Ctrl+Return)".into());
        };
        if !p.ok {
            return Some("The dry run refused this write".into());
        }
        if !self.allowed {
            return Some(
                "Writing is off in Settings: this page only shows what would be written".into(),
            );
        }
        let id = self.identity().unwrap_or_default();
        if !confirmed(id, &self.typed) {
            return Some(format!("Type {id} to confirm"));
        }
        None
    }

    /// The confirmation question: (title, body, confirm button).
    pub fn question(&self) -> Option<(String, String, String)> {
        let (r, p) = self.plan.as_ref()?;
        let id = self.identity()?;
        let what = what(r);
        let warn = match r {
            Request::Usb { .. } => "Everything at the start of the stick is lost.",
            Request::Disc { simulate: true, .. } => "Nothing is recorded in a test write.",
            Request::Disc { .. } => {
                "A disc that is written cannot be unwritten. A stopped burn can leave it unusable."
            }
        };
        Some((
            format!("{what} {id}?"),
            format!("{}\n\n{warn}", p.target),
            what.to_owned(),
        ))
    }

    /// The confirmed write: (request, identity, typed). Checks everything
    /// once more; the command checks the identity again.
    pub fn start_write(&mut self, time: &str) -> Option<(Request, String, String)> {
        if self.write_blocker().is_some() {
            return None;
        }
        let (r, _) = self.plan.clone()?;
        let id = self.identity()?.to_owned();
        self.what = what(&r).to_owned();
        self.phase = Phase::Working;
        self.fraction = None;
        self.progress = format!("{}…", self.what);
        self.log.clear();
        self.log
            .push((time.to_owned(), format!("{} {id}", self.what)));
        self.result = None;
        self.error = None;
        Some((r, id, self.typed.clone()))
    }

    pub fn stop(&mut self) -> bool {
        if self.phase != Phase::Working {
            return false;
        }
        self.phase = Phase::Stopping;
        true
    }

    pub fn event(&mut self, time: &str, e: JobEvent) {
        match e {
            JobEvent::Fraction(f, s) => {
                if f.is_some() {
                    self.fraction = f.map(|f| f.clamp(0.0, 1.0));
                }
                if !s.is_empty() && s != self.progress {
                    // One log line per phase, not per block count.
                    let head = |x: &str| x.split(':').next().unwrap_or_default().to_owned();
                    if head(&s) != head(&self.progress) {
                        self.log.push((time.to_owned(), s.clone()));
                    }
                    self.progress = s;
                }
            }
            JobEvent::Step(s) => {
                self.log.push((time.to_owned(), s.clone()));
                self.progress = s;
            }
            _ => {}
        }
    }

    /// The write ended. The disc (or stick) changed: a new write needs a
    /// new dry run.
    pub fn finish(&mut self, time: &str, r: Result<Written, String>) {
        self.invalidate();
        match r {
            Ok(w) => {
                self.phase = if w.stopped {
                    Phase::Stopped
                } else if w.ok {
                    Phase::Done
                } else {
                    Phase::Problems
                };
                self.log.push((time.to_owned(), w.verdict.clone()));
                self.result = Some(w);
            }
            Err(e) => {
                self.log.push((time.to_owned(), format!("Failed: {e}")));
                self.phase = Phase::Failed;
                self.error = Some(e);
            }
        }
    }

    /// The dry run in rows: (title, detail, tone, word).
    pub fn plan_rows(&self) -> Vec<(String, String, Tone, &'static str)> {
        let mut v = Vec::new();
        if let Some(e) = &self.plan_error {
            v.push(("No dry run".into(), e.clone(), Tone::Bad, "ERROR"));
        }
        let Some((_, p)) = &self.plan else {
            return v;
        };
        if let Some(e) = &p.error {
            let text = if p.needs_erase {
                "The disc holds data: turn on “Erase a rewritable disc” to overwrite it".into()
            } else {
                drivesalvage_appcore::human::error(e)
            };
            v.push((text, String::new(), Tone::Bad, "REFUSED"));
        }
        for l in &p.lines {
            v.push((l.clone(), String::new(), Tone::Neutral, ""));
        }
        for (pass, warn, text) in &p.checks {
            let (name, detail) = text
                .split_once(": ")
                .map_or((text.clone(), String::new()), |(a, b)| (a.into(), b.into()));
            let (t, w) = match (pass, warn) {
                (false, _) => (Tone::Bad, "FAIL"),
                (true, true) => (Tone::Warn, "WARNING"),
                _ => (Tone::Good, "OK"),
            };
            v.push((name, detail, t, w));
        }
        v
    }

    /// The dry run's heading and the target in words.
    pub fn plan_title(&self) -> (String, Tone) {
        match (&self.plan, &self.plan_error) {
            _ if self.checking => (
                "Asking the drive about itself and its disc (read-only)…".into(),
                Tone::Accent,
            ),
            (Some((_, p)), _) if p.ok => ("Dry run: nothing was written".into(), Tone::Good),
            (Some(_), _) | (None, Some(_)) => ("Dry run: this cannot be written".into(), Tone::Bad),
            (None, None) => (
                "No dry run yet: it shows what would be written and where, and writes nothing"
                    .into(),
                Tone::Neutral,
            ),
        }
    }

    pub fn plan_target(&self) -> String {
        self.plan
            .as_ref()
            .map(|(_, p)| p.target.clone())
            .unwrap_or_default()
    }

    /// The write offset line under the switch.
    pub fn offset_note(&self) -> String {
        let db = match self.current_target().and_then(|t| t.db_offset.as_ref()) {
            Some((n, name)) => format!("The drive database lists {n:+} samples for {name}."),
            None => {
                "This drive is not in the drive database, or it has no write offset there.".into()
            }
        };
        let what = match self.offset {
            Offset::None => "Audio is written as it is.",
            Offset::Database => "Audio is shifted by the database's value.",
            Offset::Manual => "Audio is shifted by the number of samples below.",
        };
        format!("{db} {what} Data tracks are never shifted.")
    }

    pub fn headline(&self) -> (String, Tone) {
        match self.phase {
            Phase::Working => (self.progress.clone(), Tone::Accent),
            Phase::Stopping => (
                "Stopping between writes… a stopped burn can leave the disc unusable".into(),
                Tone::Warn,
            ),
            Phase::Done | Phase::Problems | Phase::Stopped => {
                let v = self
                    .result
                    .as_ref()
                    .map(|r| r.verdict.clone())
                    .unwrap_or_default();
                let t = match self.phase {
                    Phase::Done => Tone::Good,
                    Phase::Problems => Tone::Bad,
                    _ => Tone::Warn,
                };
                (v, t)
            }
            Phase::Failed => (
                self.error
                    .clone()
                    .unwrap_or_else(|| "The write failed".into()),
                Tone::Bad,
            ),
            Phase::Idle => {
                if let Some(b) = self.check_blocker() {
                    return (b, Tone::Neutral);
                }
                match self.write_blocker() {
                    None => (format!("Ready: press {}", self.write_label()), Tone::Accent),
                    Some(b) => (b, Tone::Neutral),
                }
            }
        }
    }

    /// What the write destroys, for a red warning row: (what, in bold:
    /// the device and its size; what happens to it). `None` when nothing
    /// that is there now is lost (a blank disc, a test write).
    pub fn danger_row(&self) -> Option<(String, String)> {
        let (r, p) = self.plan.as_ref().filter(|(_, p)| p.ok)?;
        match r {
            Request::Usb { .. } => {
                let o = p.overwrite.as_ref()?;
                let head = format!(
                    "{} · {}{}",
                    o.device,
                    crate::human::bytes(o.size_bytes),
                    if o.name.is_empty() {
                        String::new()
                    } else {
                        format!(" · {}", o.name)
                    }
                );
                Some((
                    head,
                    format!(
                        "Everything in its first {} is overwritten and lost.",
                        crate::human::bytes(o.write_bytes)
                    ),
                ))
            }
            Request::Disc {
                device,
                erase: true,
                simulate: false,
                ..
            } => Some((
                format!("{} · {}", device.display(), p.target),
                "The disc is erased first: everything on it now is lost.".into(),
            )),
            Request::Disc { .. } => None,
        }
    }

    /// The write button: the write, the device and, for a stick, its size
    /// ("Overwrite /dev/sdx (16.0 GB)…").
    pub fn write_label(&self) -> String {
        let what = self.next_what();
        let Some(t) = self.current_target() else {
            return format!("{what}…");
        };
        let size = self
            .plan
            .as_ref()
            .and_then(|(_, p)| p.overwrite.as_ref())
            .map(|o| format!(" ({})", crate::human::bytes(o.size_bytes)))
            .unwrap_or_default();
        format!("{what} {}{size}…", t.node.display())
    }

    /// The typed identity against the dry run's: `None` while nothing is
    /// typed, else whether it matches exactly.
    pub fn typed_matches(&self) -> Option<bool> {
        let id = self.identity()?;
        (!self.typed.is_empty()).then(|| confirmed(id, &self.typed))
    }

    /// The write the current settings would do.
    pub fn next_what(&self) -> &'static str {
        self.request().as_ref().map_or("Write", what)
    }

    /// The page's state. Before a dry run the dry run is the main action;
    /// after one, the write: Ready only once Writing is on and the typed
    /// identity matches. No drive or stick, a refused dry run or Writing
    /// off is Blocked.
    pub fn status(&self) -> crate::status::Status {
        use crate::status::Status;
        match self.phase {
            Phase::Idle if self.checking => Status::Working,
            Phase::Idle if self.targets.is_empty() && self.loaded => Status::Blocked,
            // The page's purpose is the write: Blocked while writing is
            // off, Needs input until the dry run and the typed identity
            // allow it, Ready only then (the dry run alone is not Ready).
            Phase::Idle => match &self.plan {
                _ if self.plan_error.is_some() || !self.allowed => Status::Blocked,
                None => Status::NeedsInput,
                Some((_, p)) if !p.ok => Status::Blocked,
                Some(_) => Status::idle(false, self.write_blocker().is_none()),
            },
            Phase::Working => Status::Working,
            Phase::Stopping => Status::Stopping,
            Phase::Done => Status::Complete,
            // The read-back found differences: the copy is not usable.
            Phase::Problems => Status::Failed,
            Phase::Stopped => Status::Stopped,
            Phase::Failed => Status::Failed,
        }
    }

    pub fn word(&self) -> (&'static str, Tone) {
        self.status().pair()
    }
}

/// The write a request does, in one word or two.
pub fn what(r: &Request) -> &'static str {
    match r {
        Request::Disc { simulate: true, .. } => "Test-write",
        Request::Disc { erase: true, .. } => "Erase and write",
        Request::Disc { .. } => "Write",
        Request::Usb { .. } => "Overwrite",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn targets() -> Vec<Target> {
        vec![
            Target {
                node: "/dev/sr1".into(),
                title: "Recorder (/dev/sr1)".into(),
                db_offset: Some((6, "Recorder".into())),
            },
            Target {
                node: "/dev/sr2".into(),
                title: "Other (/dev/sr2)".into(),
                db_offset: None,
            },
        ]
    }

    fn plan(ok: bool) -> Plan {
        Plan {
            ok,
            identity: Some("VR1:CD-R".into()),
            target: "DSTEST Recorder · CD-R, blank".into(),
            lines: vec!["Track 1: data, 1 MB".into()],
            checks: Vec::new(),
            needs_erase: false,
            error: (!ok).then(|| "this erases the disc: add --erase".into()),
            overwrite: None,
        }
    }

    #[test]
    fn dry_run_then_the_gated_write() {
        let mut b = Burn::default();
        assert!(b.start_check().is_none());
        b.set_targets(false, targets());
        assert!(b.check_blocker().unwrap().contains("image or folder"));
        b.set_source("/img/a.cue".into(), false);
        b.set_speed(5);
        b.set_offset(Offset::Database);
        let r = b.start_check().unwrap();
        match &r {
            Request::Disc {
                speed,
                write_offset,
                verify,
                ..
            } => {
                assert_eq!(speed.as_deref(), Some("8x"));
                assert_eq!(write_offset.as_deref(), Some("auto"));
                assert!(verify);
            }
            _ => panic!("not a disc"),
        }
        // Settings cannot change while the dry run runs.
        b.set_flag("simulate", true);
        assert!(!b.simulate);
        b.checked(r, Ok(plan(true)));
        assert_eq!(b.identity(), Some("VR1:CD-R"));
        // Writing off: never.
        assert!(b.write_blocker().unwrap().contains("off in Settings"));
        assert_eq!(b.word().0, "BLOCKED");
        b.allowed = true;
        assert!(b.write_blocker().unwrap().contains("Type VR1:CD-R"));
        b.set_typed("VR1:CD-RW");
        assert!(b.start_write("t").is_none());
        b.set_typed(" VR1:CD-R ");
        assert!(b.write_blocker().is_none());
        let q = b.question().unwrap();
        assert_eq!(q.0, "Write VR1:CD-R?");
        assert!(q.1.contains("cannot be unwritten"));
        let (r, id, typed) = b.start_write("t").unwrap();
        assert_eq!(id, "VR1:CD-R");
        assert_eq!(typed, " VR1:CD-R ");
        assert!(matches!(r, Request::Disc { .. }));
        b.event(
            "t",
            JobEvent::Fraction(Some(0.5), "Writing: 5 of 10 blocks".into()),
        );
        b.event(
            "t",
            JobEvent::Fraction(Some(0.6), "Writing: 6 of 10 blocks".into()),
        );
        assert_eq!(b.log.len(), 2, "{:?}", b.log);
        assert!(b.stop());
        b.finish(
            "t",
            Ok(Written {
                ok: false,
                stopped: true,
                verdict: "Stopped after 1 MB".into(),
                result: serde_json::Value::Null,
            }),
        );
        assert_eq!(b.phase, Phase::Stopped);
        // A new write needs a new dry run.
        assert!(b.plan.is_none());
        assert!(b.write_blocker().unwrap().contains("dry run first"));
    }

    #[test]
    fn changes_throw_the_dry_run_away() {
        let mut b = Burn::default();
        b.set_targets(false, targets());
        b.set_source("/img/folder".into(), true);
        let r = b.start_check().unwrap();
        // An answer for other settings is dropped.
        b.checking = false;
        b.set_flag("erase", true);
        b.checked(r, Ok(plan(true)));
        assert!(b.plan.is_none());
        let r = b.start_check().unwrap();
        b.checked(r, Ok(plan(false)));
        assert!(b.plan_rows()[0].2 == Tone::Bad);
        assert!(b.write_blocker().unwrap().contains("refused"));
        b.select_target(1);
        assert!(b.plan.is_none());
        assert!(b.offset_note().contains("not in the drive database"));
        b.select_target(0);
        assert!(b.offset_note().contains("+6 samples"));
        // A folder cannot go to a stick.
        assert!(b.set_usb(true));
        assert!(b.source.is_none());
        b.set_source("/img/folder".into(), true);
        assert!(b.source.is_none());
        b.set_targets(true, vec![targets().remove(0)]);
        b.set_source("/img/a.iso".into(), false);
        assert!(matches!(b.request(), Some(Request::Usb { .. })));
        assert_eq!(b.next_what(), "Overwrite");
        // A list for the other kind arrives late: ignored.
        b.set_targets(false, targets());
        assert_eq!(b.targets.len(), 1);
        let r = b.start_check().unwrap();
        b.checked(r, Err("no report".into()));
        assert_eq!(b.plan_rows()[0].3, "ERROR");
    }

    #[test]
    fn a_failed_write() {
        let mut b = Burn {
            allowed: true,
            ..Default::default()
        };
        b.set_targets(false, targets());
        b.set_source("/img/a.iso".into(), false);
        b.set_flag("simulate", true);
        let r = b.start_check().unwrap();
        b.checked(r, Ok(plan(true)));
        b.set_typed("VR1:CD-R");
        assert_eq!(b.question().unwrap().2, "Test-write");
        b.start_write("t").unwrap();
        b.finish("t", Err("the drive went away".into()));
        assert_eq!(b.word().0, "FAILED");
        assert_eq!(b.headline().0, "the drive went away");
    }
}
