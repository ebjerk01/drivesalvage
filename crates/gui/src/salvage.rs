// SPDX-License-Identifier: GPL-3.0-or-later
//! The Salvage page's state machine, free of any toolkit: partial-file
//! salvage from damaged media. Each damaged file of an image (with its map)
//! is analysed: how much of it decodes, a preview of what is usable, a
//! shortened copy that opens; PhotoRec can carve the whole image too. The
//! results go into a new or empty folder.
//!
//! Provenance: original code over appcore's `salvage`; the feature set
//! is that of the 1.0.0-rc2 desktop app's Salvage page.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use drivesalvage_appcore::salvage::{Options, Row, Salvaged};

use crate::backend::pages_b::JobEvent;
use crate::backup::Tone;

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

#[derive(Debug, Clone, Default)]
pub struct Salvage {
    pub image: Option<PathBuf>,
    pub map: Option<PathBuf>,
    /// The results folder (new or empty).
    pub out: Option<PathBuf>,
    /// Also preview intact photos and media.
    pub all: bool,
    /// Carve the whole image with PhotoRec (when installed).
    pub photorec: bool,
    pub photorec_available: bool,
    pub phase: Phase,
    pub fraction: Option<f64>,
    pub progress: String,
    pub result: Option<Salvaged>,
    pub error: Option<String>,
    pub current: usize,
}

impl Salvage {
    pub fn busy(&self) -> bool {
        matches!(self.phase, Phase::Working | Phase::Stopping)
    }

    /// PhotoRec is (not) installed: carving is on when it is.
    pub fn set_photorec_available(&mut self, v: bool) {
        self.photorec_available = v;
        self.photorec = v;
    }

    /// A new image, its map and the default results folder.
    pub fn set_image(&mut self, p: PathBuf, map: Option<PathBuf>, out: PathBuf) {
        if self.busy() {
            return;
        }
        self.image = Some(p);
        self.map = map;
        self.out = Some(out);
        self.result = None;
        self.error = None;
        self.phase = Phase::Idle;
    }

    pub fn blocker(&self) -> Option<String> {
        if self.busy() {
            return Some("A salvage is running".into());
        }
        if self.image.is_none() {
            return Some("Choose the image of the damaged disc or disk".into());
        }
        if self.out.is_none() {
            return Some("Choose a new or empty folder for the results".into());
        }
        None
    }

    pub fn options(&self) -> Option<Options> {
        Some(Options {
            image: self.image.clone()?,
            map: self.map.clone(),
            out: self.out.clone()?,
            all: self.all,
            photorec: self.photorec && self.photorec_available,
        })
    }

    pub fn start(&mut self) -> Option<Options> {
        if self.blocker().is_some() {
            return None;
        }
        let o = self.options()?;
        self.phase = Phase::Working;
        self.fraction = Some(0.0);
        self.progress = "Reading the file list…".into();
        self.result = None;
        self.error = None;
        self.current = 0;
        Some(o)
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

    /// The job ended; `next_out` is the next free results folder (every
    /// run needs a new one).
    pub fn finish(&mut self, r: Result<Salvaged, String>, next_out: Option<PathBuf>) {
        match r {
            Ok(s) => {
                self.phase = if s.cancelled {
                    Phase::Stopped
                } else if s.ok && s.errors.is_empty() {
                    Phase::Done
                } else {
                    Phase::Problems
                };
                self.result = Some(s);
                self.out = next_out;
            }
            Err(e) => {
                self.phase = Phase::Failed;
                self.error = Some(e);
            }
        }
    }

    pub fn rows(&self) -> &[Row] {
        self.result.as_ref().map_or(&[], |r| r.rows.as_slice())
    }

    /// One result row: title, subtitle, meta, tone, badge.
    pub fn row(&self, i: usize) -> Option<(String, String, String, Tone, String)> {
        let r = self.rows().get(i)?;
        let mut sub = r.summary.clone();
        if let Some(p) = r.percent.filter(|_| !r.summary.contains('%')) {
            sub.push_str(&format!(" · {p:.0} % usable"));
        }
        if let Some(e) = &r.error {
            sub.push_str(&format!(" · {e}"));
        }
        let mut kept = Vec::new();
        if r.preview.is_some() {
            kept.push("preview");
        }
        if r.partial.is_some() {
            kept.push("shortened copy");
        }
        let (tone, badge) = match (&r.error, r.damaged) {
            (Some(_), _) => (Tone::Bad, "ERROR"),
            (None, true) => (Tone::Warn, "DAMAGED"),
            (None, false) => (Tone::Good, "INTACT"),
        };
        Some((r.path.clone(), sub, kept.join(" + "), tone, badge.into()))
    }

    /// The selected row's preview and shortened copy.
    pub fn selected(&self) -> (Option<&Path>, Option<&Path>) {
        match self.rows().get(self.current) {
            Some(r) => (r.preview.as_deref(), r.partial.as_deref()),
            None => (None, None),
        }
    }

    pub fn headline(&self) -> (String, Tone) {
        match self.phase {
            Phase::Working => (self.progress.clone(), Tone::Accent),
            Phase::Stopping => ("Stopping after the current file…".into(), Tone::Warn),
            Phase::Done | Phase::Problems | Phase::Stopped => {
                let v = self
                    .result
                    .as_ref()
                    .map(|r| r.verdict.clone())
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
                    .unwrap_or_else(|| "The salvage failed".into()),
                Tone::Bad,
            ),
            Phase::Idle => (
                self.blocker().unwrap_or_else(|| {
                    "Ready: every damaged file is analysed and what can be used of it is saved."
                        .into()
                }),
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

    pub fn photorec_text(&self) -> String {
        match &self.result {
            Some(r) if !r.photorec.is_empty() => r.photorec.clone(),
            _ if !self.photorec_available => {
                "PhotoRec is not installed (package testdisk): only the files the file system lists are analysed.".into()
            }
            _ => String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(path: &str, damaged: bool, pct: Option<f64>) -> Row {
        Row {
            path: path.into(),
            damaged,
            summary: "JPEG, top part decodes".into(),
            percent: pct,
            preview: damaged.then(|| PathBuf::from("/out/p.png")),
            partial: None,
            error: None,
        }
    }

    #[test]
    fn run_rows_and_a_new_folder_each_time() {
        let mut s = Salvage::default();
        s.set_photorec_available(false);
        assert!(s.photorec_text().contains("not installed"));
        assert!(s.start().is_none());
        s.set_image(
            "/img/d.iso".into(),
            Some("/img/d.map".into()),
            "/img/d-salvage".into(),
        );
        let o = s.start().unwrap();
        assert!(!o.photorec);
        assert_eq!(o.map, Some(PathBuf::from("/img/d.map")));
        assert!(s.start().is_none());
        s.event(JobEvent::Fraction(Some(0.5), "2 of 4: /a.jpg".into()));
        assert_eq!(s.headline().0, "2 of 4: /a.jpg");
        s.finish(
            Ok(Salvaged {
                ok: false,
                cancelled: false,
                verdict: "1 damaged file".into(),
                out: "/img/d-salvage".into(),
                rows: vec![row("/a.jpg", true, Some(62.0)), row("/b.jpg", false, None)],
                photorec: String::new(),
                carved: None,
                errors: Vec::new(),
            }),
            Some("/img/d-salvage-2".into()),
        );
        assert_eq!(s.phase, Phase::Problems);
        let r = s.row(0).unwrap();
        assert!(r.1.contains("62 % usable"), "{}", r.1);
        assert_eq!(r.4, "DAMAGED");
        assert_eq!(s.selected().0, Some(Path::new("/out/p.png")));
        assert_eq!(s.out, Some(PathBuf::from("/img/d-salvage-2")));
        s.finish(Err("no space".into()), None);
        assert_eq!(s.word().0, "FAILED");
    }
}
