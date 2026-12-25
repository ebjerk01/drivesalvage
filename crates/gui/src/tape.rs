// SPDX-License-Identifier: GPL-3.0-or-later
//! The Tape capture page's state machine, free of any toolkit: a DV
//! camcorder on FireWire (docs/DV-CAPTURE.md). Which camera is there and
//! what to do when none is (no FireWire card, no camera, no permission),
//! the tape's state and the transport buttons, the capture settings, the
//! capture into a new project folder with live progress and scenes, and
//! afterwards recovery of damaged frames and MP4 copies.
//!
//! Provenance: original code over appcore's `tape`; the feature set
//! is that of the 1.0.0-rc2 desktop app's Tape capture page.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use drivesalvage_appcore::human;
use drivesalvage_appcore::tape::{
    self, camera_text, project_dir, scene_subtitle, scene_title, Camera, CaptureSettings, Live,
    LiveScenes, Outcome, Prog, Project, SceneRow, Split,
};

use crate::backup::Tone;

/// What a running tape job reports: a step of its work log, or a live line
/// of the `dv` command (status, warning, progress, a new scene).
#[derive(Debug, Clone, PartialEq)]
pub enum TapeEvent {
    Step(String),
    Live(Live),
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

/// The job that runs (or ran last).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Job {
    Capture,
    Recover,
    Convert,
}

impl Job {
    pub fn title(self) -> &'static str {
        match self {
            Job::Capture => "capture",
            Job::Recover => "recovery",
            Job::Convert => "MP4 conversion",
        }
    }
}

/// The "Start" choices.
pub const STARTS: [&str; 2] = [
    "From the beginning (rewinds first)",
    "From where the tape is now",
];

#[derive(Debug, Default)]
pub struct Tape {
    pub loaded: bool,
    /// `dv list` is running.
    pub asking: bool,
    pub camera: Option<Camera>,
    /// The tape's state line, or why the camera does not answer.
    pub status: Option<Result<String, String>>,
    /// A transport button is being sent.
    pub transport_busy: bool,
    /// The FireWire node of the camera in use (none: the simulator, or the
    /// only camera).
    pub device: Option<String>,
    /// The simulator preset (for the note under the camera).
    pub sim: Option<String>,
    // The capture settings.
    pub parent: Option<PathBuf>,
    pub name: String,
    pub from_start: bool,
    pub max_blank_s: u32,
    pub split: usize,
    pub manual: bool,
    pub avi: bool,
    /// Recovery passes.
    pub passes: u32,
    /// Whether ffmpeg is installed (MP4 copies), once known.
    pub ffmpeg: Option<bool>,
    // The job.
    pub phase: Phase,
    pub job: Option<Job>,
    pub live: LiveScenes,
    pub prog: Option<Prog>,
    pub progress: String,
    pub fraction: Option<f64>,
    /// The job's events: (time, text).
    pub log: Vec<(String, String)>,
    pub outcome: Option<Outcome>,
    pub error: Option<String>,
    /// The project shown: the last capture's, or one opened.
    pub project: Option<Project>,
    pub current: usize,
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

impl Tape {
    pub fn new(parent: PathBuf, name: String, sim: Option<String>) -> Tape {
        Tape {
            parent: Some(parent),
            name,
            sim,
            from_start: true,
            max_blank_s: 10,
            passes: 3,
            ..Tape::default()
        }
    }

    pub fn busy(&self) -> bool {
        matches!(self.phase, Phase::Working | Phase::Stopping)
    }

    pub fn found(&self) -> bool {
        matches!(self.camera, Some(Camera::Found(_)))
    }

    /// `dv list` starts; returns false while a list or a job runs.
    pub fn ask(&mut self) -> bool {
        if self.asking || self.busy() {
            return false;
        }
        self.asking = true;
        true
    }

    /// What `dv list` found, and the tape's state when there is a camera.
    pub fn set_camera(&mut self, c: Camera, status: Option<Result<String, String>>) {
        self.asking = false;
        self.loaded = true;
        self.device = match &c {
            Camera::Found(f) if !f.simulated => Some(f.path.clone()),
            _ => None,
        };
        self.status = if matches!(c, Camera::Found(_)) {
            status
        } else {
            None
        };
        self.camera = Some(c);
    }

    /// The camera's title, what to do, and its tone.
    pub fn camera_line(&self) -> (String, String, Tone) {
        match &self.camera {
            None if self.asking => ("Looking for a camera…".into(), String::new(), Tone::Accent),
            None => ("Not looked yet".into(), String::new(), Tone::Unknown),
            Some(c) => {
                let (t, s) = camera_text(c);
                let tone = match c {
                    Camera::Found(_) => Tone::Good,
                    Camera::NoController { .. } => Tone::Unknown,
                    Camera::NoCamera { .. } | Camera::NoPermission { .. } => Tone::Warn,
                    Camera::Error(_) => Tone::Bad,
                };
                (t, s, tone)
            }
        }
    }

    /// The camera's state as one word.
    pub fn camera_word(&self) -> &'static str {
        match &self.camera {
            None => "…",
            Some(Camera::Found(f)) if f.simulated => "SIMULATED",
            Some(Camera::Found(_)) => "CONNECTED",
            Some(Camera::NoController { .. }) => "NO FIREWIRE",
            Some(Camera::NoCamera { .. }) => "NO CAMERA",
            Some(Camera::NoPermission { .. }) => "NO ACCESS",
            Some(Camera::Error(_)) => "ERROR",
        }
    }

    /// The details from the FireWire bus (hints, or the camera's subunits).
    pub fn hints(&self) -> String {
        match &self.camera {
            Some(
                Camera::NoController { hints }
                | Camera::NoCamera { hints }
                | Camera::NoPermission { hints, .. },
            ) => hints.join("\n\n"),
            Some(Camera::Found(f)) if !f.subunits.is_empty() => {
                format!("Subunits: {}", f.subunits.join(", "))
            }
            _ => String::new(),
        }
    }

    /// The commands that give this account access to the camera.
    pub fn fix(&self) -> String {
        match &self.camera {
            Some(Camera::NoPermission { udev_rule, .. }) => tape::permission_fix(udev_rule),
            _ => String::new(),
        }
    }

    /// The tape's state line.
    pub fn tape_line(&self) -> (String, Tone) {
        if !self.found() {
            return (String::new(), Tone::Unknown);
        }
        match &self.status {
            _ if self.transport_busy => ("Sending…".into(), Tone::Accent),
            None => ("Asking the camera…".into(), Tone::Accent),
            Some(Ok(s)) => (s.clone(), Tone::Neutral),
            Some(Err(e)) => (format!("The camera does not answer: {e}"), Tone::Warn),
        }
    }

    /// The transport buttons work: a camera, no job, no button pending.
    pub fn can_control(&self) -> bool {
        self.found() && !self.busy() && !self.transport_busy
    }

    /// A transport button is sent; returns false when it cannot be.
    pub fn control(&mut self) -> bool {
        if !self.can_control() {
            return false;
        }
        self.transport_busy = true;
        true
    }

    pub fn controlled(&mut self, r: Result<String, String>) {
        self.transport_busy = false;
        self.status = Some(r);
    }

    pub fn set_parent(&mut self, p: PathBuf, next: String) {
        if self.busy() {
            return;
        }
        self.parent = Some(p);
        self.name = next;
    }

    pub fn set_name(&mut self, n: &str) {
        self.name = n.to_owned();
    }

    /// The new project folder, or why there is none.
    pub fn target(&self) -> Result<PathBuf, String> {
        let p = self.parent.as_ref().ok_or("Choose where tapes are saved")?;
        project_dir(p, &self.name)
    }

    /// Why Capture is not possible now.
    pub fn capture_blocker(&self) -> Option<String> {
        if self.busy() {
            return Some(format!(
                "A {} is running",
                self.job.map_or("job", Job::title)
            ));
        }
        match &self.camera {
            None if self.asking => return Some("Looking for a camera…".into()),
            None => return Some("Press Refresh to look for a camera".into()),
            Some(Camera::Found(_)) => {}
            Some(Camera::NoController { .. }) => {
                return Some("Capture needs a FireWire card and a DV camcorder".into())
            }
            Some(c) => return Some(camera_text(c).0),
        }
        self.target().err()
    }

    pub fn settings(&self) -> Option<CaptureSettings> {
        let mut o = CaptureSettings::new(self.target().ok()?);
        o.from_start = self.from_start;
        o.max_blank_s = self.max_blank_s.clamp(3, 120);
        o.split = Split::ALL[self.split.min(Split::ALL.len() - 1)];
        o.manual = self.manual;
        o.avi = self.avi;
        Some(o)
    }

    fn begin(&mut self, job: Job, progress: &str) {
        self.phase = Phase::Working;
        self.job = Some(job);
        self.prog = None;
        self.progress = progress.into();
        self.fraction = None;
        self.log.clear();
        self.outcome = None;
        self.error = None;
    }

    /// Capture: the settings, when it may start.
    pub fn start_capture(&mut self) -> Option<CaptureSettings> {
        if self.capture_blocker().is_some() {
            return None;
        }
        let o = self.settings()?;
        self.begin(
            Job::Capture,
            if o.manual {
                "Waiting for the tape: press PLAY on the camera…"
            } else if o.from_start {
                "Rewinding the tape…"
            } else {
                "Starting the tape…"
            },
        );
        self.live = LiveScenes::default();
        self.project = None;
        self.current = 0;
        Some(o)
    }

    /// Why Recover is not possible now.
    pub fn recover_blocker(&self) -> Option<String> {
        if self.busy() {
            return Some("A job is running".into());
        }
        let Some(p) = self.project.as_ref() else {
            return Some("Capture or open a tape first".into());
        };
        if p.damaged == 0 {
            return Some("No frame is damaged".into());
        }
        if !self.found() {
            return Some(
                "Recovery plays the tape again: connect the camera with this cassette".into(),
            );
        }
        None
    }

    /// Recover: the project folder and passes.
    pub fn start_recover(&mut self) -> Option<(PathBuf, u32)> {
        if self.recover_blocker().is_some() {
            return None;
        }
        let dir = self.project.as_ref()?.dir.clone();
        self.begin(Job::Recover, "Playing the damaged stretches again…");
        Some((dir, self.passes.clamp(1, 10)))
    }

    /// Why MP4 copies cannot be made now.
    pub fn convert_blocker(&self) -> Option<String> {
        if self.busy() {
            return Some("A job is running".into());
        }
        if self.project.as_ref().is_none_or(|p| p.scenes.is_empty()) {
            return Some("Capture or open a tape first".into());
        }
        if self.ffmpeg == Some(false) {
            return Some(tape::FFMPEG_MISSING.into());
        }
        None
    }

    pub fn start_convert(&mut self) -> Option<PathBuf> {
        if self.convert_blocker().is_some() {
            return None;
        }
        let dir = self.project.as_ref()?.dir.clone();
        self.begin(Job::Convert, "Making MP4 copies…");
        self.fraction = Some(0.0);
        Some(dir)
    }

    /// Stop the job (asked first).
    pub fn stop(&mut self) -> bool {
        if self.phase != Phase::Working {
            return false;
        }
        self.phase = Phase::Stopping;
        true
    }

    /// An event of the running job at `time`.
    pub fn event(&mut self, time: &str, e: TapeEvent) {
        match e {
            TapeEvent::Step(s) => self.log.push((time.into(), s)),
            TapeEvent::Live(l) => match l {
                Live::Status(m) => {
                    self.progress = m.clone();
                    self.log.push((time.into(), m));
                }
                Live::Warning(m) => self.log.push((time.into(), format!("Warning: {m}"))),
                Live::Scene { n, file, date } => {
                    self.log.push((
                        time.into(),
                        format!(
                            "Scene {} started{}",
                            n + 1,
                            date.as_ref()
                                .map(|d| format!(" (recorded {d})"))
                                .unwrap_or_default()
                        ),
                    ));
                    self.live.scene(n, &file, date);
                    if self.job == Some(Job::Capture) {
                        self.current = self.live.rows.len().saturating_sub(1);
                    }
                }
                Live::Progress(p) => {
                    if self.job == Some(Job::Capture) {
                        self.live.progress(&p);
                    }
                    self.progress = self.prog_line(&p);
                    self.prog = Some(p);
                }
                Live::Convert {
                    job,
                    jobs,
                    file,
                    done,
                    total,
                } => {
                    self.fraction = Some(tape::convert_fraction(job, jobs, done, total));
                    self.progress = format!("MP4 copy {job} of {jobs}: {file}");
                }
            },
        }
    }

    fn prog_line(&self, p: &Prog) -> String {
        match self.job {
            Some(Job::Recover) => {
                format!("{} improved so far", plural(p.frames, "frame", "frames"))
            }
            _ => {
                let mut v = Vec::new();
                if let Some(t) = &p.timecode {
                    v.push(t.clone());
                }
                v.push(format!("{} captured", human::duration(p.seconds)));
                if p.damaged > 0 {
                    v.push(plural(p.damaged, "damaged frame", "damaged frames"));
                }
                v.join(" · ")
            }
        }
    }

    /// Live figures of a capture: (label, value, tone).
    pub fn live_stats(&self) -> Vec<(String, String, Tone)> {
        let Some(p) = &self.prog else {
            return Vec::new();
        };
        if self.job == Some(Job::Recover) {
            return vec![("Frames improved".into(), p.frames.to_string(), Tone::Good)];
        }
        vec![
            (
                "Timecode".into(),
                p.timecode.clone().unwrap_or_else(|| "–".into()),
                Tone::Neutral,
            ),
            (
                "Recorded".into(),
                p.date.clone().unwrap_or_else(|| "–".into()),
                Tone::Neutral,
            ),
            ("Scene".into(), (p.scene + 1).to_string(), Tone::Neutral),
            ("Captured".into(), human::duration(p.seconds), Tone::Neutral),
            ("Frames".into(), p.frames.to_string(), Tone::Neutral),
            (
                "Damaged frames".into(),
                p.damaged.to_string(),
                if p.damaged > 0 {
                    Tone::Warn
                } else {
                    Tone::Good
                },
            ),
        ]
    }

    /// The job ended.
    pub fn finish(&mut self, r: Result<Outcome, String>) {
        match r {
            Ok(o) => {
                self.phase = match o.tone {
                    tape::Tone::Clean => Phase::Done,
                    tape::Tone::Damaged => Phase::Problems,
                    tape::Tone::Stopped => Phase::Stopped,
                };
                if let Some(p) = &o.project {
                    self.project = Some(p.clone());
                    self.current = self.current.min(p.scenes.len().saturating_sub(1));
                }
                self.outcome = Some(o);
            }
            Err(e) => {
                if self.job == Some(Job::Convert) && e == tape::FFMPEG_MISSING {
                    self.ffmpeg = Some(false);
                }
                self.phase = Phase::Failed;
                self.error = Some(e);
            }
        }
        self.live = LiveScenes::default();
    }

    /// After a capture: the next free tape name.
    pub fn next_name(&mut self, n: String) {
        self.name = n;
    }

    /// A project opened from disk.
    pub fn opened(&mut self, r: Result<Project, String>) {
        if self.busy() {
            return;
        }
        match r {
            Ok(p) => {
                self.project = Some(p);
                self.current = 0;
                self.outcome = None;
                self.error = None;
                self.job = None;
                self.phase = Phase::Idle;
            }
            Err(e) => {
                self.error = Some(e);
                self.job = None;
                self.phase = Phase::Failed;
            }
        }
    }

    /// The scenes shown: the live ones while capturing, else the project's.
    pub fn scenes(&self) -> &[SceneRow] {
        if self.job == Some(Job::Capture) && self.busy() {
            &self.live.rows
        } else {
            self.project.as_ref().map_or(&[], |p| p.scenes.as_slice())
        }
    }

    /// Scene `i`: title, subtitle, file, tone, badge.
    pub fn row(&self, i: usize) -> Option<(String, String, String, Tone, String)> {
        let r = self.scenes().get(i)?;
        let (tone, badge) = if r.open {
            (Tone::Accent, "CAPTURING")
        } else if r.damaged > 0 {
            (Tone::Warn, "DAMAGED")
        } else {
            (Tone::Good, "CLEAN")
        };
        Some((
            scene_title(r),
            scene_subtitle(r),
            r.file.clone(),
            tone,
            badge.into(),
        ))
    }

    pub fn select(&mut self, i: usize) {
        if i < self.scenes().len() {
            self.current = i;
        }
    }

    /// The selected scene's file, in the project folder.
    pub fn selected_file(&self) -> Option<PathBuf> {
        let r = self.scenes().get(self.current)?;
        let dir = self.project.as_ref().map(|p| p.dir.as_path())?;
        Some(dir.join(&r.file))
    }

    /// The project line: "4 scenes, 1 min 20 s, 25 damaged frames · 2 passes".
    pub fn project_line(&self) -> String {
        self.project
            .as_ref()
            .map(tape::project_summary)
            .unwrap_or_default()
    }

    pub fn project_dir(&self) -> Option<&Path> {
        self.project.as_ref().map(|p| p.dir.as_path())
    }

    /// MP4 copies made so far.
    pub fn mp4_count(&self) -> usize {
        self.project.as_ref().map_or(0, Project::mp4_count)
    }

    pub fn headline(&self) -> (String, Tone) {
        match self.phase {
            Phase::Working => (self.progress.clone(), Tone::Accent),
            Phase::Stopping => (
                match self.job {
                    Some(Job::Capture) => "Stopping: the scenes so far are kept…",
                    _ => "Stopping…",
                }
                .into(),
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
                    .unwrap_or_else(|| "The job failed".into()),
                Tone::Bad,
            ),
            Phase::Idle if self.project.is_some() => (self.project_line(), Tone::Neutral),
            Phase::Idle => (
                self.capture_blocker().unwrap_or_else(|| {
                    "Ready: the tape is played once and every scene is saved as a .dv file, frame for frame."
                        .into()
                }),
                Tone::Neutral,
            ),
        }
    }

    /// What the engine said about the end (the outcome's detail).
    pub fn detail(&self) -> String {
        if self.busy() {
            return String::new();
        }
        self.outcome
            .as_ref()
            .map(|o| o.detail.clone())
            .unwrap_or_default()
    }

    /// The page's state. The camera's absence, a missing FireWire card or
    /// no access block the page while nothing else (recover, convert) can
    /// run either.
    pub fn status(&self) -> crate::status::Status {
        use crate::status::Status;
        match self.phase {
            Phase::Idle => {
                let others = self.recover_blocker().is_none() || self.convert_blocker().is_none();
                let refused = matches!(&self.camera, Some(c) if !matches!(c, Camera::Found(_)));
                Status::idle(
                    refused && !others,
                    self.capture_blocker().is_none() || others,
                )
            }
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

    /// The recover row's text.
    pub fn recover_text(&self) -> String {
        match &self.project {
            None => "After a capture: play the damaged stretches again and keep the best copy of each frame.".into(),
            Some(p) if p.damaged == 0 => "No frame is damaged.".into(),
            Some(p) => format!(
                "{} damaged: play those stretches again and keep the best copy of each frame.",
                plural(p.damaged, "frame is", "frames are")
            ),
        }
    }

    /// The MP4 row's text.
    pub fn mp4_text(&self) -> String {
        if self.ffmpeg == Some(false) {
            return tape::FFMPEG_MISSING.into();
        }
        match self.mp4_count() {
            0 => "Copies of every scene that play anywhere (the .dv files stay the full-quality copy)."
                .into(),
            n => format!(
                "{} made, in the mp4 folder of the project.",
                plural(n as u64, "MP4 copy", "MP4 copies")
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivesalvage_appcore::tape::Found;

    fn found() -> Camera {
        Camera::Found(Found {
            path: "/dev/fw1".into(),
            vendor: Some("Panasonic".into()),
            model: Some("NV-GS180".into()),
            subunits: vec!["tape recorder".into()],
            simulated: false,
            others: 0,
        })
    }

    fn tmp() -> PathBuf {
        std::env::temp_dir().join(format!("ds-gui-tape-{}", std::process::id()))
    }

    #[test]
    fn no_firewire_is_a_calm_state_without_capture() {
        let mut t = Tape::new(tmp(), "tape01".into(), None);
        assert!(t.ask());
        assert!(!t.ask());
        t.set_camera(
            Camera::NoController {
                hints: vec!["No /dev/fw* node".into()],
            },
            Some(Ok("ignored".into())),
        );
        assert!(t.status.is_none());
        assert_eq!(t.camera_word(), "NO FIREWIRE");
        assert_eq!(t.camera_line().2, Tone::Unknown);
        assert!(t.capture_blocker().unwrap().contains("FireWire card"));
        assert!(t.start_capture().is_none());
        assert!(!t.control());
        assert_eq!(t.hints(), "No /dev/fw* node");
        t.set_camera(
            Camera::NoPermission {
                hints: Vec::new(),
                udev_rule: "RULE".into(),
            },
            None,
        );
        assert!(t.fix().contains("RULE"));
        assert!(t.fix().contains("usermod"));
    }

    #[test]
    fn capture_scenes_and_verdict() {
        let mut t = Tape::new(tmp(), "tape01".into(), None);
        t.set_camera(found(), Some(Ok("Cassette inserted · stopped".into())));
        assert_eq!(t.device.as_deref(), Some("/dev/fw1"));
        assert!(t.control());
        assert!(!t.can_control());
        t.controlled(Ok("play".into()));
        assert_eq!(t.tape_line().0, "play");
        t.set_name("");
        assert_eq!(t.capture_blocker().unwrap(), "Give the tape a name");
        t.set_name("holiday");
        t.split = 2;
        t.max_blank_s = 500;
        let o = t.start_capture().unwrap();
        assert_eq!(o.out, tmp().join("holiday"));
        assert_eq!(o.split, Split::None);
        assert_eq!(o.max_blank_s, 120);
        assert!(t.start_capture().is_none());
        assert!(!t.control());
        t.event(
            "10:00:00",
            TapeEvent::Live(Live::Status("Rewinding".into())),
        );
        t.event(
            "10:00:01",
            TapeEvent::Live(Live::Scene {
                n: 0,
                file: "scene-001.dv".into(),
                date: Some("2004-07-14 15:32".into()),
            }),
        );
        let p = Prog {
            frames: 250,
            seconds: 10.0,
            timecode: Some("00:00:10:00".into()),
            date: Some("2004-07-14 15:32".into()),
            scene: 0,
            damaged: 3,
            lost_blocks: 9,
        };
        t.event("10:00:11", TapeEvent::Live(Live::Progress(p)));
        assert!(t.headline().0.contains("00:00:10:00"));
        assert_eq!(t.scenes().len(), 1);
        assert_eq!(t.row(0).unwrap().4, "CAPTURING");
        assert_eq!(t.live_stats().len(), 6);
        assert_eq!(t.log.len(), 2);
        assert!(t.stop());
        assert_eq!(t.word().0, "STOPPING");
        let mut scenes = t.live.rows.clone();
        scenes[0].open = false;
        let (tone, verdict) = tape::capture_verdict(&scenes, false);
        t.finish(Ok(Outcome {
            tone,
            verdict,
            project: Some(Project {
                dir: tmp().join("holiday"),
                scenes,
                frames: 250,
                seconds: 10.0,
                damaged: 3,
                passes: 1,
                camera: None,
            }),
            detail: "The tape ended.".into(),
        }));
        assert_eq!(t.phase, Phase::Problems);
        assert_eq!(t.row(0).unwrap().4, "DAMAGED");
        assert_eq!(
            t.selected_file().unwrap(),
            tmp().join("holiday").join("scene-001.dv")
        );
        assert_eq!(t.detail(), "The tape ended.");
        // Afterwards: recover (needs the camera), MP4.
        assert!(t.recover_blocker().is_none());
        let (dir, passes) = t.start_recover().unwrap();
        assert_eq!((dir, passes), (tmp().join("holiday"), 3));
        assert_eq!(t.word().0, "WORKING");
        t.finish(Err("camera gone".into()));
        assert_eq!(t.word().0, "FAILED");
        assert!(t.start_convert().is_some());
        t.event(
            "t",
            TapeEvent::Live(Live::Convert {
                job: 1,
                jobs: 2,
                file: "scene-001.dv".into(),
                done: 5.0,
                total: 10.0,
            }),
        );
        assert!(t.fraction.unwrap() > 0.0);
        t.finish(Err(tape::FFMPEG_MISSING.into()));
        assert_eq!(t.ffmpeg, Some(false));
        assert!(t.convert_blocker().unwrap().contains("ffmpeg"));
    }

    #[test]
    fn opened_projects_and_recover_gates() {
        let mut t = Tape::new(tmp(), "tape01".into(), None);
        assert!(t.recover_blocker().unwrap().contains("first"));
        t.opened(Ok(Project {
            dir: "/x/tape02".into(),
            scenes: Vec::new(),
            frames: 0,
            seconds: 0.0,
            damaged: 0,
            passes: 1,
            camera: None,
        }));
        assert_eq!(t.recover_blocker().unwrap(), "No frame is damaged");
        assert!(t.convert_blocker().is_some());
        t.opened(Err("not a project".into()));
        assert_eq!(t.headline(), ("not a project".into(), Tone::Bad));
    }
}
