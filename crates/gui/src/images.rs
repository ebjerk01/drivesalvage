// SPDX-License-Identifier: GPL-3.0-or-later
//! The Images page's state machine, free of any toolkit: open a disc image
//! (ISO, BIN/CUE, CCD, CHD, MDS, NRG, CDI, containers), see its layout,
//! map and files with what is damaged, and run the image tools: extract
//! files, convert, verify, hashes, a DAT check and a redumper import. New
//! files always get new names; nothing is replaced.
//!
//! Provenance: original code over appcore's `images` and `damage`; the
//! feature set is that of the 1.0.0-rc2 desktop app's Images page.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use drivesalvage_appcore::damage::{self, FileRow, FileState};
use drivesalvage_appcore::images::{Kind, Opened, CONVERT_TARGETS};

use crate::backend::pages_b::JobEvent;
use crate::backup::Tone;
use crate::human;
use crate::map::SectorMap;

/// What to run on an image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageJob {
    /// Copy the files out into `out` (a new folder).
    Extract {
        image: PathBuf,
        map: Option<PathBuf>,
        out: PathBuf,
        include_damaged: bool,
        /// How to read a backup's image (`disc extract --session-start`,
        /// `--raw --first-lba`); `None` for an image opened here.
        view: Option<(Option<i64>, Option<i64>)>,
    },
    Convert {
        input: PathBuf,
        output: PathBuf,
        repair: bool,
    },
    Verify(PathBuf),
    Hashes(PathBuf),
    Dat {
        image: PathBuf,
        dat: PathBuf,
    },
    Redumper {
        dump: PathBuf,
        out: PathBuf,
    },
}

impl ImageJob {
    /// The job's name for the panel.
    pub fn title(&self) -> &'static str {
        match self {
            ImageJob::Extract { .. } => "Extract files",
            ImageJob::Convert { .. } => "Convert",
            ImageJob::Verify(_) => "Verify",
            ImageJob::Hashes(_) => "Hashes",
            ImageJob::Dat { .. } => "DAT check",
            ImageJob::Redumper { .. } => "redumper import",
        }
    }
}

/// How a job ended.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ImageDone {
    pub ok: bool,
    pub verdict: String,
    /// The full report.
    pub text: String,
    /// Files were extracted here.
    pub extracted: Option<PathBuf>,
    /// A new image was written here (convert, import).
    pub output: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Idle,
    Working,
    Stopping,
    Done,
    Problems,
    Failed,
}

/// Which files the list shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Filter {
    #[default]
    All,
    Problems,
    Intact,
}

impl Filter {
    pub fn of(i: i32) -> Filter {
        match i {
            1 => Filter::Problems,
            2 => Filter::Intact,
            _ => Filter::All,
        }
    }
}

pub fn kind_name(k: Kind) -> &'static str {
    match k {
        Kind::Iso => "ISO (2048-byte sectors)",
        Kind::Cue => "BIN/CUE",
        Kind::Ccd => "CloneCD",
        Kind::Bin => "Raw BIN",
        Kind::Container => "Disc image container",
        Kind::Other => "Image",
    }
}

pub fn file_tone(s: FileState) -> Tone {
    match s {
        FileState::Intact | FileState::IntactXa => Tone::Good,
        FileState::Damaged => Tone::Warn,
        FileState::Lost => Tone::Bad,
    }
}

/// The first free path of `make(0)`, `make(2)`, `make(3)` ...
pub fn free_name(exists: &dyn Fn(&Path) -> bool, make: &dyn Fn(u32) -> PathBuf) -> PathBuf {
    let mut p = make(0);
    let mut n = 2;
    while exists(&p) && n < 10_000 {
        p = make(n);
        n += 1;
    }
    p
}

fn suffix(n: u32) -> String {
    if n == 0 {
        String::new()
    } else {
        format!("-{n}")
    }
}

#[derive(Debug, Clone, Default)]
pub struct Images {
    pub image: Option<PathBuf>,
    pub opening: bool,
    pub opened: Option<Opened>,
    pub map: Option<SectorMap>,
    pub open_error: Option<String>,
    /// The folder new files go into (default: the image's folder).
    pub out: Option<PathBuf>,
    pub target: usize,
    pub repair: bool,
    pub filter: Filter,
    rows: Vec<FileRow>,
    shown: Vec<usize>,
    pub current: usize,
    pub job: Option<&'static str>,
    pub phase: Phase,
    pub fraction: Option<f64>,
    pub progress: String,
    pub done: Option<ImageDone>,
    pub error: Option<String>,
    /// Where files were extracted to (Open folder).
    pub extracted: Option<PathBuf>,
}

impl Images {
    pub fn busy(&self) -> bool {
        matches!(self.phase, Phase::Working | Phase::Stopping) || self.opening
    }

    /// Open `p`; returns it when it is to be read.
    pub fn open(&mut self, p: PathBuf) -> Option<PathBuf> {
        if self.busy() {
            return None;
        }
        self.image = Some(p.clone());
        self.opening = true;
        self.opened = None;
        self.map = None;
        self.open_error = None;
        self.rows.clear();
        self.shown.clear();
        self.done = None;
        self.error = None;
        self.extracted = None;
        self.phase = Phase::Idle;
        Some(p)
    }

    /// The image was read (`map`: its sector map, converted).
    pub fn set_opened(
        &mut self,
        p: &Path,
        r: Result<Opened, String>,
        map: Option<SectorMap>,
    ) -> bool {
        if self.image.as_deref() != Some(p) {
            return false;
        }
        self.opening = false;
        match r {
            Ok(o) => {
                self.rows = o
                    .files
                    .as_ref()
                    .map(|v| damage::rows(v, &[]))
                    .unwrap_or_default();
                self.opened = Some(o);
                self.map = map;
                self.refilter();
            }
            Err(e) => self.open_error = Some(e),
        }
        true
    }

    fn refilter(&mut self) {
        self.shown = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| match self.filter {
                Filter::All => true,
                Filter::Problems => matches!(r.state, FileState::Damaged | FileState::Lost),
                Filter::Intact => matches!(r.state, FileState::Intact | FileState::IntactXa),
            })
            .map(|(i, _)| i)
            .collect();
        self.current = self.current.min(self.shown.len().saturating_sub(1));
    }

    pub fn set_filter(&mut self, f: Filter) {
        self.filter = f;
        self.current = 0;
        self.refilter();
    }

    pub fn file_total(&self) -> usize {
        self.shown.len()
    }

    /// One file row: title, subtitle, meta, tone, badge.
    pub fn file_row(&self, i: usize) -> Option<(String, String, String, Tone, String)> {
        let r = self.rows.get(*self.shown.get(i)?)?;
        let mut sub = Vec::new();
        if r.bad_bytes > 0 {
            sub.push(format!("{} missing", human::bytes(r.bad_bytes)));
        }
        let w = r.ranges_text();
        if !w.is_empty() {
            sub.push(w);
        }
        Some((
            r.path.clone(),
            sub.join(" · "),
            r.size.map(human::bytes).unwrap_or_default(),
            file_tone(r.state),
            r.state.label().to_uppercase(),
        ))
    }

    /// "120 intact, 3 damaged (1.2 MB missing), 1 lost".
    pub fn files_summary(&self) -> String {
        let Some(o) = &self.opened else {
            return String::new();
        };
        if o.files.is_none() {
            return o
                .files_note
                .clone()
                .unwrap_or_else(|| "No file list for this kind of image".into());
        }
        let c = damage::counts(&self.rows);
        let mut s = format!("{} intact", c.intact);
        if c.damaged > 0 {
            s.push_str(&format!(
                ", {} damaged ({} missing)",
                c.damaged,
                human::bytes(c.bad_bytes)
            ));
        }
        if c.lost > 0 {
            s.push_str(&format!(
                ", {} lost (their directory is unreadable)",
                c.lost
            ));
        }
        s
    }

    pub fn has_files(&self) -> bool {
        self.opened.as_ref().is_some_and(|o| o.files.is_some())
    }

    pub fn can_verify(&self) -> bool {
        self.opened
            .as_ref()
            .is_some_and(|o| matches!(o.kind, Kind::Cue | Kind::Ccd | Kind::Bin | Kind::Iso))
    }

    /// The figures of the open image.
    pub fn stats(&self) -> Vec<(String, String, Tone)> {
        let Some(o) = &self.opened else {
            return Vec::new();
        };
        let mut v = vec![
            ("Type".into(), kind_name(o.kind).into(), Tone::Neutral),
            (
                "Map".into(),
                o.map
                    .as_ref()
                    .and_then(|m| m.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "none: every sector counts as read".into()),
                Tone::Neutral,
            ),
        ];
        if let Some(m) = &self.map {
            let bad = m.counts()[crate::map::Cell::Bad.index()];
            v.push((
                "Unreadable sectors".into(),
                human::count(bad),
                if bad > 0 { Tone::Bad } else { Tone::Good },
            ));
        }
        if self.has_files() {
            let c = damage::counts(&self.rows);
            v.push((
                "Files intact".into(),
                human::count(c.intact as u64),
                Tone::Good,
            ));
            v.push((
                "Damaged / lost".into(),
                format!("{} / {}", c.damaged, c.lost),
                if c.damaged + c.lost > 0 {
                    Tone::Warn
                } else {
                    Tone::Neutral
                },
            ));
        }
        v
    }

    /// The folder new files go into.
    pub fn out_dir(&self) -> Option<PathBuf> {
        self.out
            .clone()
            .or_else(|| self.image.as_ref()?.parent().map(Path::to_path_buf))
    }

    fn stem(&self) -> String {
        self.image
            .as_ref()
            .and_then(|p| p.file_stem())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "image".into())
    }

    /// Why a tool cannot run now.
    pub fn blocker(&self) -> Option<String> {
        if self.busy() {
            return Some("A job is running".into());
        }
        if self.opened.is_none() {
            return Some("Open an image first".into());
        }
        None
    }

    /// The job for a tool (`exists` tells taken names). `None` when it
    /// cannot run.
    pub fn job_for(&self, what: &str, exists: &dyn Fn(&Path) -> bool) -> Option<ImageJob> {
        if self.blocker().is_some() {
            return None;
        }
        let o = self.opened.as_ref()?;
        let dir = self.out_dir()?;
        let stem = self.stem();
        Some(match what {
            "extract" | "extract-all" if self.has_files() => {
                let all = what == "extract-all";
                let base = if all { "all-files" } else { "files" };
                ImageJob::Extract {
                    image: o.path.clone(),
                    map: o.map.clone(),
                    out: free_name(exists, &|n| dir.join(format!("{stem}-{base}{}", suffix(n)))),
                    include_damaged: all,
                    view: None,
                }
            }
            "convert" => {
                let ext = CONVERT_TARGETS[self.target.min(CONVERT_TARGETS.len() - 1)].0;
                ImageJob::Convert {
                    input: o.path.clone(),
                    output: free_name(exists, &|n| dir.join(format!("{stem}{}.{ext}", suffix(n)))),
                    repair: self.repair,
                }
            }
            "verify" if self.can_verify() => ImageJob::Verify(o.path.clone()),
            "hashes" => ImageJob::Hashes(o.path.clone()),
            _ => return None,
        })
    }

    /// The job of a DAT check against `dat`.
    pub fn dat_job(&self, dat: PathBuf) -> Option<ImageJob> {
        if self.blocker().is_some() {
            return None;
        }
        Some(ImageJob::Dat {
            image: self.opened.as_ref()?.path.clone(),
            dat,
        })
    }

    /// The job of a redumper import of `dump` (a `.scram`).
    pub fn redumper_job(&self, dump: PathBuf, exists: &dyn Fn(&Path) -> bool) -> Option<ImageJob> {
        if self.busy() {
            return None;
        }
        let dir = self
            .out
            .clone()
            .or_else(|| dump.parent().map(Path::to_path_buf))?;
        let stem = dump
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "dump".into());
        Some(ImageJob::Redumper {
            out: free_name(exists, &|n| dir.join(format!("{stem}{}.cue", suffix(n)))),
            dump,
        })
    }

    pub fn start(&mut self, j: &ImageJob) {
        self.job = Some(j.title());
        self.phase = Phase::Working;
        self.fraction = None;
        self.progress = format!("{}…", j.title());
        self.done = None;
        self.error = None;
    }

    pub fn stop(&mut self) -> bool {
        if self.phase != Phase::Working {
            return false;
        }
        self.phase = Phase::Stopping;
        true
    }

    pub fn event(&mut self, e: JobEvent) {
        match e {
            JobEvent::Fraction(f, s) => {
                self.fraction = f.map(|f| f.clamp(0.0, 1.0));
                self.progress = s;
            }
            JobEvent::Step(s) => self.progress = s,
            _ => {}
        }
    }

    pub fn finish(&mut self, r: Result<ImageDone, String>) {
        match r {
            Ok(d) => {
                self.phase = if d.ok { Phase::Done } else { Phase::Problems };
                if d.extracted.is_some() {
                    self.extracted = d.extracted.clone();
                }
                self.done = Some(d);
            }
            Err(e) => {
                self.phase = Phase::Failed;
                self.error = Some(e);
            }
        }
    }

    pub fn headline(&self) -> (String, Tone) {
        if self.opening {
            return (
                "Reading the image: layout, map and files…".into(),
                Tone::Accent,
            );
        }
        if let Some(e) = &self.open_error {
            return (e.clone(), Tone::Bad);
        }
        match self.phase {
            Phase::Working => (self.progress.clone(), Tone::Accent),
            Phase::Stopping => ("Stopping…".into(), Tone::Warn),
            Phase::Done => (
                self.done
                    .as_ref()
                    .map(|d| d.verdict.clone())
                    .unwrap_or_default(),
                Tone::Good,
            ),
            Phase::Problems => (
                self.done
                    .as_ref()
                    .map(|d| d.verdict.clone())
                    .unwrap_or_default(),
                Tone::Warn,
            ),
            Phase::Failed => (
                self.error.clone().unwrap_or_else(|| "Failed".into()),
                Tone::Bad,
            ),
            Phase::Idle => match &self.opened {
                Some(_) => (self.files_summary(), self.status().tone()),
                None => (
                    "Open a disc image to see its layout, its map and which files are whole."
                        .into(),
                    Tone::Neutral,
                ),
            },
        }
    }

    /// Whether the open image lost anything: unreadable sectors in its
    /// map, damaged or lost files.
    pub fn image_lost(&self) -> bool {
        let c = damage::counts(&self.rows);
        let bad = self
            .map
            .as_ref()
            .is_some_and(|m| m.counts()[crate::map::Cell::Bad.index()] > 0);
        bad || c.damaged + c.lost > 0
    }

    /// The page's state: an open image says what reading it found
    /// (complete, or finished with damage), its summary line in that tone.
    pub fn status(&self) -> crate::status::Status {
        use crate::status::Status;
        if self.opening {
            return Status::Working;
        }
        if self.open_error.is_some() {
            return Status::Failed;
        }
        match self.phase {
            Phase::Idle if self.opened.is_some() => Status::finished(self.image_lost()),
            Phase::Idle => Status::idle(false, self.blocker().is_none()),
            Phase::Working => Status::Working,
            Phase::Stopping => Status::Stopping,
            Phase::Done => Status::Complete,
            Phase::Problems => Status::Damaged,
            Phase::Failed => Status::Failed,
        }
    }

    pub fn word(&self) -> (&'static str, Tone) {
        self.status().pair()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn opened() -> Opened {
        Opened {
            path: "/img/disc.iso".into(),
            kind: Kind::Iso,
            layout: "Session 1".into(),
            map: Some("/img/disc.iso.map".into()),
            files: Some(json!({"file_system": {"entries": []}})),
            files_note: None,
            sector_map: None,
            session_start: None,
        }
    }

    #[test]
    fn open_tools_and_names_never_replace() {
        let mut m = Images::default();
        assert!(m.job_for("hashes", &|_| false).is_none());
        let p = m.open("/img/disc.iso".into()).unwrap();
        assert!(m.open("/img/other.iso".into()).is_none(), "busy opening");
        assert!(!m.set_opened(Path::new("/x"), Ok(opened()), None));
        assert!(m.set_opened(&p, Ok(opened()), None));
        assert!(m.can_verify() && m.has_files());
        let taken = |p: &Path| p == Path::new("/img/disc-files") || p == Path::new("/img/disc.cue");
        match m.job_for("extract", &taken).unwrap() {
            ImageJob::Extract {
                out,
                include_damaged,
                ..
            } => {
                assert_eq!(out, PathBuf::from("/img/disc-files-2"));
                assert!(!include_damaged);
            }
            j => panic!("{j:?}"),
        }
        match m.job_for("convert", &taken).unwrap() {
            ImageJob::Convert { output, .. } => {
                assert_eq!(output, PathBuf::from("/img/disc-2.cue"))
            }
            j => panic!("{j:?}"),
        }
        let j = m.job_for("verify", &taken).unwrap();
        m.start(&j);
        assert!(m.job_for("hashes", &taken).is_none());
        m.event(JobEvent::Fraction(Some(0.5), "Hashing".into()));
        assert_eq!(m.headline().0, "Hashing");
        m.finish(Ok(ImageDone {
            ok: false,
            verdict: "2 sectors differ".into(),
            ..ImageDone::default()
        }));
        assert_eq!(m.word().0, "DAMAGED");
        m.finish(Err("gone".into()));
        assert_eq!(m.headline(), ("gone".into(), Tone::Bad));
        match m.redumper_job("/d/x.scram".into(), &|_| false).unwrap() {
            ImageJob::Redumper { out, .. } => assert_eq!(out, PathBuf::from("/d/x.cue")),
            j => panic!("{j:?}"),
        }
    }
}
