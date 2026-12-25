// SPDX-License-Identifier: GPL-3.0-or-later
//! The Error correction page's state machine, free of any toolkit: protect
//! an image with error-correction data (a sidecar `IMAGE.ecc`, or a copy of
//! the image with the data built in, sized for a disc), verify an image
//! with it, write a repaired copy, and fill a recovery project's unreadable
//! sectors from it. Files only: no device is opened, the image itself is
//! never changed and new files never replace old ones without asking.
//!
//! Provenance: original code over appcore's `ecc`; the feature set is that
//! of the 1.0.0-rc2 desktop app's Error correction page.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use drivesalvage_appcore::ecc::{self, Report, REDUNDANCY};

use crate::backend::pages_b::JobEvent;
use crate::backup::Tone;

/// What the page does (the action chooser, in its order).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Action {
    #[default]
    Verify,
    Repair,
    Create,
    Augment,
    Project,
}

impl Action {
    pub const ALL: [Action; 5] = [
        Action::Verify,
        Action::Repair,
        Action::Create,
        Action::Augment,
        Action::Project,
    ];

    /// The chooser's word.
    pub fn label(self) -> &'static str {
        match self {
            Action::Verify => "Verify",
            Action::Repair => "Repair",
            Action::Create => "Protect",
            Action::Augment => "For a disc",
            Action::Project => "Project",
        }
    }

    /// The start button.
    pub fn button(self) -> &'static str {
        match self {
            Action::Verify => "Verify",
            Action::Repair => "Repair",
            Action::Create => "Create ECC data",
            Action::Augment => "Make image",
            Action::Project => "Repair project",
        }
    }

    /// What it does, in a sentence.
    pub fn explain(self) -> &'static str {
        match self {
            Action::Verify => "Check every block of the image against its error-correction data.",
            Action::Repair => "Write a repaired copy of the image; the image itself is not changed.",
            Action::Create => "Save error-correction data next to the image (IMAGE.ecc): keep it with the image, on another disk.",
            Action::Augment => "Write a copy of the image with error correction built in, sized for the chosen disc; burn that copy.",
            Action::Project => "Fill a backup's unreadable sectors from the error-correction data as a new pass; re-export it on Disc backup afterwards.",
        }
    }
}

/// One job of the page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EccJob {
    Create {
        image: PathBuf,
        out: PathBuf,
        redundancy: String,
        /// Replace an existing file (asked first).
        force: bool,
    },
    Augment {
        image: PathBuf,
        out: PathBuf,
        medium: String,
    },
    Verify {
        image: PathBuf,
        ecc: Option<PathBuf>,
        map: Option<PathBuf>,
    },
    Repair {
        image: PathBuf,
        ecc: Option<PathBuf>,
        map: Option<PathBuf>,
        out: PathBuf,
    },
    Project {
        project: PathBuf,
        ecc: Option<PathBuf>,
    },
}

impl EccJob {
    /// The job in a few words (log and headline).
    pub fn title(&self) -> &'static str {
        match self {
            EccJob::Create { .. } => "Creating error-correction data",
            EccJob::Augment { .. } => "Making the image for burning",
            EccJob::Verify { .. } => "Verifying",
            EccJob::Repair { .. } => "Repairing",
            EccJob::Project { .. } => "Repairing the project",
        }
    }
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

/// The first name `STEM-SUFFIX.EXT`, `STEM-SUFFIX-2.EXT`, ... next to
/// `image` for which `exists` says no.
pub fn free_sibling(image: &Path, suffix: &str, exists: &dyn Fn(&Path) -> bool) -> PathBuf {
    let dir = image.parent().unwrap_or(Path::new(""));
    let first = dir.join(ecc::sibling(image, suffix));
    if !exists(&first) {
        return first;
    }
    (2..1000)
        .map(|n| dir.join(ecc::sibling(image, &format!("{suffix}-{n}"))))
        .find(|p| !exists(p))
        .unwrap_or(first)
}

#[derive(Debug, Clone, Default)]
pub struct Ecc {
    pub image: Option<PathBuf>,
    /// The error-correction data; `None`: inside the image, if any.
    pub ecc: Option<PathBuf>,
    /// The ECC file was found next to the image (not chosen).
    pub ecc_found: bool,
    pub map: Option<PathBuf>,
    /// A backup's `disc.dsr` folder (Project).
    pub project: Option<PathBuf>,
    pub action: Action,
    /// Index into `REDUNDANCY`.
    pub redundancy: usize,
    /// Index into `ecc::media()`.
    pub medium: usize,
    pub phase: Phase,
    pub fraction: Option<f64>,
    pub progress: String,
    /// The job's steps: (time, text).
    pub log: Vec<(String, String)>,
    pub job: Option<EccJob>,
    pub result: Option<Report>,
    pub error: Option<String>,
}

/// `normal` and the like to an index of `REDUNDANCY` (normal when unknown).
pub fn redundancy_index(level: &str) -> usize {
    REDUNDANCY.iter().position(|r| r.0 == level).unwrap_or(1)
}

/// The colour of a line in the steps: "error-correction" is no error.
pub fn line_tone(text: &str) -> Tone {
    let l = text.to_ascii_lowercase().replace("error-correction", "");
    if l.contains("error") || l.contains("failed") || l.contains("cannot") {
        Tone::Bad
    } else if l.contains("damaged") || l.contains("cancelled") || l.contains("warning") {
        Tone::Warn
    } else {
        Tone::Neutral
    }
}

impl Ecc {
    pub fn new(redundancy: &str) -> Ecc {
        let mut e = Ecc {
            redundancy: redundancy_index(redundancy),
            ..Ecc::default()
        };
        e.medium = ecc::media().iter().position(|m| m.0 == "dvd").unwrap_or(0);
        e
    }

    pub fn busy(&self) -> bool {
        matches!(self.phase, Phase::Working | Phase::Stopping)
    }

    /// A new image and the ECC file found next to it.
    pub fn set_image(&mut self, p: PathBuf, found: Option<PathBuf>) {
        if self.busy() {
            return;
        }
        self.image = Some(p);
        self.ecc_found = found.is_some();
        self.ecc = found;
        self.map = None;
        self.clear_result();
    }

    pub fn set_ecc(&mut self, p: Option<PathBuf>) {
        if !self.busy() {
            self.ecc = p;
            self.ecc_found = false;
        }
    }

    pub fn set_map(&mut self, p: Option<PathBuf>) {
        if !self.busy() {
            self.map = p;
        }
    }

    /// The `disc.dsr` folder of a backup; anything else is refused.
    pub fn set_project(&mut self, p: PathBuf) -> Result<(), String> {
        if p.extension().and_then(|x| x.to_str()) != Some("dsr") {
            return Err("Choose the disc.dsr folder inside a backup's job folder".into());
        }
        if !self.busy() {
            self.project = Some(p);
            self.action = Action::Project;
        }
        Ok(())
    }

    pub fn set_action(&mut self, i: usize) {
        if let (false, Some(a)) = (self.busy(), Action::ALL.get(i)) {
            self.action = *a;
        }
    }

    pub fn set_redundancy(&mut self, i: usize) {
        if i < REDUNDANCY.len() && !self.busy() {
            self.redundancy = i;
        }
    }

    pub fn set_medium(&mut self, i: usize) {
        if i < ecc::media().len() && !self.busy() {
            self.medium = i;
        }
    }

    pub fn level(&self) -> &'static str {
        REDUNDANCY.get(self.redundancy).map_or("normal", |r| r.0)
    }

    fn clear_result(&mut self) {
        self.result = None;
        self.error = None;
        self.phase = Phase::Idle;
        self.log.clear();
    }

    /// Why the action cannot start now.
    pub fn blocker(&self) -> Option<String> {
        if self.busy() {
            return Some("A job is running".into());
        }
        match self.action {
            Action::Project if self.project.is_none() => {
                Some("Choose the disc.dsr folder of a backup".into())
            }
            Action::Project => None,
            _ if self.image.is_none() => Some("Choose an image".into()),
            _ => None,
        }
    }

    /// Where the action writes (the image is never written): Create
    /// replaces `IMAGE.ecc` only when `force` (asked first); the others
    /// take the first free name next to the image.
    pub fn output(&self, exists: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
        let image = self.image.as_deref()?;
        match self.action {
            Action::Create => Some(ecc::default_ecc_path(image)),
            Action::Augment => Some(free_sibling(image, "ecc", exists)),
            Action::Repair => Some(free_sibling(image, "repaired", exists)),
            Action::Verify | Action::Project => None,
        }
    }

    /// The job of the chosen action (nothing changes yet).
    pub fn job(&self, exists: &dyn Fn(&Path) -> bool, force: bool) -> Option<EccJob> {
        if self.blocker().is_some() {
            return None;
        }
        let out = self.output(exists);
        Some(match self.action {
            Action::Verify => EccJob::Verify {
                image: self.image.clone()?,
                ecc: self.ecc.clone(),
                map: self.map.clone(),
            },
            Action::Repair => EccJob::Repair {
                image: self.image.clone()?,
                ecc: self.ecc.clone(),
                map: self.map.clone(),
                out: out?,
            },
            Action::Create => EccJob::Create {
                image: self.image.clone()?,
                out: out?,
                redundancy: self.level().into(),
                force,
            },
            Action::Augment => EccJob::Augment {
                image: self.image.clone()?,
                out: out?,
                medium: ecc::media().get(self.medium)?.0.into(),
            },
            Action::Project => EccJob::Project {
                project: self.project.clone()?,
                ecc: self.ecc.clone(),
            },
        })
    }

    /// Start `job` (from [`Ecc::job`]).
    pub fn start(&mut self, job: EccJob, time: &str) -> EccJob {
        self.phase = Phase::Working;
        self.fraction = None;
        self.progress = format!("{}…", job.title());
        self.result = None;
        self.error = None;
        self.log = vec![(time.to_owned(), self.progress.clone())];
        self.job = Some(job.clone());
        job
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
                self.fraction = f.map(|f| f.clamp(0.0, 1.0));
                if !s.is_empty() {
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

    pub fn finish(&mut self, time: &str, r: Result<Report, String>) {
        let stopping = self.phase == Phase::Stopping;
        match r {
            Ok(rep) => {
                self.phase = if rep.ok { Phase::Done } else { Phase::Problems };
                self.log.push((time.to_owned(), rep.verdict.clone()));
                if let Some(o) = &rep.output {
                    self.log
                        .push((time.to_owned(), format!("Saved as {}", o.display())));
                }
                // A new file next to the image may be the ECC data now.
                if let (Some(EccJob::Create { out, .. }), true) = (&self.job, rep.ok) {
                    self.ecc = Some(out.clone());
                    self.ecc_found = true;
                }
                self.result = Some(rep);
            }
            Err(e) => {
                self.phase = if stopping {
                    Phase::Stopped
                } else {
                    Phase::Failed
                };
                self.log.push((time.to_owned(), e.clone()));
                self.error = Some(e);
            }
        }
    }

    pub fn headline(&self) -> (String, Tone) {
        match self.phase {
            Phase::Working => (self.progress.clone(), Tone::Accent),
            Phase::Stopping => ("Stopping…".into(), Tone::Warn),
            Phase::Done | Phase::Problems => (
                self.result
                    .as_ref()
                    .map(|r| r.verdict.clone())
                    .unwrap_or_default(),
                if self.phase == Phase::Done {
                    Tone::Good
                } else {
                    Tone::Warn
                },
            ),
            Phase::Stopped => (
                "Stopped; nothing was changed and no partial file was kept".into(),
                Tone::Unknown,
            ),
            Phase::Failed => (
                self.error
                    .clone()
                    .unwrap_or_else(|| "The job failed".into()),
                Tone::Bad,
            ),
            Phase::Idle => (
                self.blocker()
                    .unwrap_or_else(|| self.action.explain().to_owned()),
                Tone::Neutral,
            ),
        }
    }

    pub fn status(&self) -> crate::status::Status {
        use crate::status::Status;
        match self.phase {
            Phase::Idle => Status::idle(false, self.blocker().is_none()),
            Phase::Working => Status::Working,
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

    /// The ECC data line.
    pub fn ecc_text(&self) -> String {
        match (&self.ecc, self.ecc_found) {
            (Some(p), true) => format!("Found next to the image: {}", name(p)),
            (Some(p), false) => p.display().to_string(),
            (None, _) => "Inside the image (built-in error correction), if it has some".into(),
        }
    }

    pub fn map_text(&self) -> String {
        match &self.map {
            Some(p) => p.display().to_string(),
            None => {
                "No map: a rescue or backup map's unread areas would count as known damage".into()
            }
        }
    }

    /// The result's details and where the output went.
    pub fn details(&self) -> String {
        match &self.result {
            Some(r) => r.details.clone(),
            None => String::new(),
        }
    }

    pub fn output_folder(&self) -> Option<PathBuf> {
        let r = self.result.as_ref()?;
        r.output
            .as_ref()
            .and_then(|o| o.parent())
            .map(Path::to_owned)
            .or_else(|| match &self.job {
                Some(EccJob::Project { project, .. }) => project.parent().map(Path::to_owned),
                _ => None,
            })
    }
}

fn name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn report(ok: bool, out: Option<&str>) -> Report {
        Report {
            ok,
            verdict: if ok {
                "Every block checks out"
            } else {
                "12 of 300 blocks damaged"
            }
            .into(),
            details: "Image: /img/a.iso".into(),
            output: out.map(PathBuf::from),
            result: Value::Null,
        }
    }

    #[test]
    fn actions_jobs_and_new_names() {
        let mut e = Ecc::new("high");
        assert_eq!(e.level(), "high");
        assert_eq!(e.blocker().unwrap(), "Choose an image");
        assert!(e.job(&|_| false, false).is_none());
        e.set_image("/img/a.iso".into(), Some("/img/a.iso.ecc".into()));
        assert!(e.ecc_text().starts_with("Found next to the image"));
        let j = e.job(&|_| false, false).unwrap();
        assert_eq!(
            j,
            EccJob::Verify {
                image: "/img/a.iso".into(),
                ecc: Some("/img/a.iso.ecc".into()),
                map: None
            }
        );
        e.set_action(1);
        // Never over an existing file: the next free name.
        let taken = |p: &Path| p == Path::new("/img/a-repaired.iso");
        match e.job(&taken, false).unwrap() {
            EccJob::Repair { out, .. } => assert_eq!(out, Path::new("/img/a-repaired-2.iso")),
            j => panic!("{j:?}"),
        }
        e.set_action(2);
        match e.job(&|_| false, false).unwrap() {
            EccJob::Create {
                out, redundancy, ..
            } => {
                assert_eq!(out, Path::new("/img/a.iso.ecc"));
                assert_eq!(redundancy, "high");
            }
            j => panic!("{j:?}"),
        }
        e.set_action(3);
        assert!(matches!(
            e.job(&|_| false, false),
            Some(EccJob::Augment { .. })
        ));
        e.set_action(4);
        assert!(e.blocker().unwrap().contains("disc.dsr"));
        assert!(e.set_project("/b/job/x".into()).is_err());
        e.set_project("/b/job/disc.dsr".into()).unwrap();
        assert!(matches!(
            e.job(&|_| false, false),
            Some(EccJob::Project { .. })
        ));
    }

    #[test]
    fn step_lines_are_not_errors() {
        assert_eq!(
            line_tone("Verify with error-correction data"),
            Tone::Neutral
        );
        assert_eq!(line_tone("12 of 312 blocks damaged"), Tone::Warn);
        assert_eq!(line_tone("Read error in block 5"), Tone::Bad);
    }

    #[test]
    fn a_job_runs_to_its_verdict() {
        let mut e = Ecc::new("normal");
        e.set_image("/img/a.iso".into(), None);
        e.set_action(2);
        let j = e.job(&|_| false, false).unwrap();
        e.start(j, "10:00:00");
        assert!(e.busy());
        assert!(e.blocker().is_some());
        e.event(
            "10:00:01",
            JobEvent::Fraction(Some(0.5), "Computing".into()),
        );
        assert_eq!(e.headline().0, "Computing");
        e.event("10:00:01", JobEvent::Step("Create".into()));
        e.finish("10:00:02", Ok(report(true, Some("/img/a.iso.ecc"))));
        assert_eq!(e.phase, Phase::Done);
        // The new file is the ECC data from now on.
        assert_eq!(e.ecc, Some(PathBuf::from("/img/a.iso.ecc")));
        assert_eq!(e.output_folder(), Some(PathBuf::from("/img")));
        assert!(e.log.iter().any(|l| l.1.starts_with("Saved as")));
        e.set_action(0);
        let j = e.job(&|_| false, false).unwrap();
        e.start(j, "t");
        e.finish("t", Ok(report(false, None)));
        assert_eq!(e.word().0, "DAMAGED");
        let j = e.job(&|_| false, false).unwrap();
        e.start(j, "t");
        assert!(e.stop());
        e.finish("t", Err("Cancelled".into()));
        assert_eq!(e.phase, Phase::Stopped);
        let j = e.job(&|_| false, false).unwrap();
        e.start(j, "t");
        e.finish("t", Err("no error-correction data".into()));
        assert_eq!(e.word().0, "FAILED");
        assert_eq!(e.headline().1, Tone::Bad);
    }
}
