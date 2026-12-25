// SPDX-License-Identifier: GPL-3.0-or-later
//! The Create image page's state machine, free of any toolkit: master a
//! folder into an ISO 9660 / Joliet / Rock Ridge / UDF image, optionally
//! bootable (El Torito BIOS / UEFI, with boot images the user supplies)
//! and hybrid (MBR / GPT), as ISO or BIN/CUE, with a fixed date for
//! reproducible output. A preview (the layout, nothing written) follows
//! every change; the image is always a new file. Nothing is written to any
//! disc or drive.
//!
//! Provenance: original code over appcore's `images::master`; the feature
//! set is that of the 1.0.0-rc2 desktop app's Create image page.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use drivesalvage_appcore::images::{MasterOptions, Report};

use crate::backend::pages_c::JobEvent;
use crate::backup::Tone;

/// UDF choices: (label, `--udf` value).
pub const UDF: [(&str, Option<&str>); 5] = [
    ("No UDF", None),
    ("UDF 1.02", Some("1.02")),
    ("UDF 2.01", Some("2.01")),
    ("UDF 2.50", Some("2.50")),
    ("UDF 2.60", Some("2.60")),
];

/// Hybrid partition tables: (label, `--hybrid` value).
pub const HYBRID: [(&str, Option<&str>); 3] =
    [("None", None), ("MBR", Some("mbr")), ("GPT", Some("gpt"))];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Idle,
    Working,
    Stopping,
    Done,
    Stopped,
    Failed,
}

#[derive(Debug, Clone)]
pub struct Create {
    pub loaded: bool,
    /// The folder to put into the image.
    pub folder: Option<PathBuf>,
    /// Where the image goes and its name (without extension).
    pub save_in: Option<PathBuf>,
    pub name: String,
    /// BIN/CUE (else ISO).
    pub cue: bool,
    pub volid: String,
    pub joliet: bool,
    pub rock_ridge: bool,
    /// ISO 9660 level, 1 to 3.
    pub level: u8,
    /// Index into [`UDF`].
    pub udf: usize,
    pub bridge: bool,
    pub bios: Option<PathBuf>,
    pub efi: Option<PathBuf>,
    /// Index into [`HYBRID`].
    pub hybrid: usize,
    /// RFC 3339 date for every timestamp (empty: now).
    pub date: String,
    /// The output file exists already (never overwritten).
    pub taken: bool,
    /// The preview of the current options, and its generation.
    pub preview: Option<Result<String, String>>,
    /// The generation a preview was asked for.
    pub asked: Option<u64>,
    pub generation: u64,
    pub phase: Phase,
    pub progress: String,
    /// How far the image is written (0..1), when the tool says.
    pub fraction: Option<f64>,
    pub log: Vec<(String, String)>,
    pub result: Option<Report>,
    /// The image the last run made.
    pub made: Option<PathBuf>,
    pub error: Option<String>,
}

impl Default for Create {
    fn default() -> Self {
        Create {
            loaded: false,
            folder: None,
            save_in: None,
            name: String::new(),
            cue: false,
            volid: String::new(),
            joliet: true,
            rock_ridge: true,
            level: 3,
            udf: 0,
            bridge: false,
            bios: None,
            efi: None,
            hybrid: 0,
            date: String::new(),
            taken: false,
            preview: None,
            asked: None,
            generation: 0,
            phase: Phase::Idle,
            progress: String::new(),
            fraction: None,
            log: Vec::new(),
            result: None,
            made: None,
            error: None,
        }
    }
}

/// A file name from a folder name: no path separators, no leading dots.
pub fn safe_name(s: &str) -> String {
    let t: String = s
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let t = t.trim().trim_start_matches('.').to_owned();
    if t.is_empty() {
        "image".into()
    } else {
        t
    }
}

/// `name` without an image extension the user typed.
fn strip_ext(name: &str) -> &str {
    for e in [".iso", ".ISO", ".cue", ".CUE", ".bin", ".BIN"] {
        if let Some(s) = name.strip_suffix(e) {
            return s;
        }
    }
    name
}

impl Create {
    pub fn busy(&self) -> bool {
        matches!(self.phase, Phase::Working | Phase::Stopping)
    }

    /// Something changed: the preview must be made again. Returns the new
    /// generation.
    pub fn changed(&mut self) -> u64 {
        self.generation += 1;
        self.preview = None;
        self.generation
    }

    /// The folder to master; the image goes next to it by default, under
    /// the first free name (`exists` says which names are taken).
    pub fn set_folder(&mut self, p: PathBuf, exists: &dyn Fn(&Path) -> bool) {
        if self.busy() {
            return;
        }
        let base = safe_name(
            &p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        );
        if self.save_in.is_none() {
            self.save_in = p.parent().map(Path::to_owned);
        }
        if self.volid.is_empty() {
            self.volid = base
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == ' ')
                .take(32)
                .collect::<String>()
                .to_uppercase()
                .replace(' ', "_");
        }
        self.folder = Some(p);
        self.name = base.clone();
        let mut n = 2;
        while self.output().is_some_and(|o| exists(&o)) && n < 1000 {
            self.name = format!("{base}-{n}");
            n += 1;
        }
        self.taken = self.output().is_some_and(|o| exists(&o));
        self.changed();
    }

    pub fn set_save_in(&mut self, p: PathBuf, exists: &dyn Fn(&Path) -> bool) {
        if !self.busy() {
            self.save_in = Some(p);
            self.taken = self.output().is_some_and(|o| exists(&o));
            self.changed();
        }
    }

    pub fn set_name(&mut self, n: &str, exists: &dyn Fn(&Path) -> bool) {
        if !self.busy() && n != self.name {
            self.name = n.to_owned();
            self.taken = self.output().is_some_and(|o| exists(&o));
            self.changed();
        }
    }

    pub fn set_cue(&mut self, cue: bool, exists: &dyn Fn(&Path) -> bool) {
        if !self.busy() && cue != self.cue {
            self.cue = cue;
            self.taken = self.output().is_some_and(|o| exists(&o));
            self.changed();
        }
    }

    /// A switch by name (`joliet`, `rock-ridge`, `bridge`).
    pub fn set_flag(&mut self, name: &str, v: bool) {
        if self.busy() {
            return;
        }
        let f = match name {
            "joliet" => &mut self.joliet,
            "rock-ridge" => &mut self.rock_ridge,
            "bridge" => &mut self.bridge,
            _ => return,
        };
        if *f != v {
            *f = v;
            self.changed();
        }
    }

    /// A text by name (`volid`, `date`).
    pub fn set_text(&mut self, name: &str, v: &str) {
        if self.busy() {
            return;
        }
        let f = match name {
            "volid" => &mut self.volid,
            "date" => &mut self.date,
            _ => return,
        };
        if f != v {
            *f = v.to_owned();
            self.changed();
        }
    }

    /// A choice by name (`level` 1-3, `udf` and `hybrid` indexes).
    pub fn set_choice(&mut self, name: &str, i: usize) {
        if self.busy() {
            return;
        }
        let (f, max) = match name {
            "level" => {
                let l = (i.clamp(1, 3)) as u8;
                if l != self.level {
                    self.level = l;
                    self.changed();
                }
                return;
            }
            "udf" => (&mut self.udf, UDF.len()),
            "hybrid" => (&mut self.hybrid, HYBRID.len()),
            _ => return,
        };
        if i < max && *f != i {
            *f = i;
            if name == "udf" && i == 0 {
                self.bridge = false;
            }
            self.changed();
        }
    }

    /// A boot image (`bios` or `efi`; `None` clears it).
    pub fn set_boot(&mut self, efi: bool, p: Option<PathBuf>) {
        if self.busy() {
            return;
        }
        if efi {
            self.efi = p;
        } else {
            self.bios = p;
        }
        self.changed();
    }

    /// The image file: `SAVE_IN/NAME.iso` or `.cue`.
    pub fn output(&self) -> Option<PathBuf> {
        let n = strip_ext(self.name.trim());
        if n.is_empty() || n.contains('/') {
            return None;
        }
        let ext = if self.cue { "cue" } else { "iso" };
        Some(self.save_in.as_ref()?.join(format!("{n}.{ext}")))
    }

    pub fn options(&self) -> Option<MasterOptions> {
        let folder = self.folder.clone()?;
        let out = self.output()?;
        let mut o = MasterOptions::new(&folder, &out);
        o.volid = self.volid.trim().to_owned();
        o.joliet = self.joliet;
        o.rock_ridge = self.rock_ridge;
        o.iso_level = self.level;
        o.udf = UDF[self.udf.min(UDF.len() - 1)].1.map(str::to_owned);
        o.bridge = self.bridge && o.udf.is_some();
        o.boot_bios = self.bios.clone();
        o.boot_efi = self.efi.clone();
        o.hybrid = HYBRID[self.hybrid.min(HYBRID.len() - 1)]
            .1
            .map(str::to_owned);
        o.cue = self.cue;
        let d = self.date.trim();
        o.date = (!d.is_empty()).then(|| d.to_owned());
        Some(o)
    }

    /// The preview to make now: (generation, options).
    pub fn want_preview(&mut self) -> Option<(u64, MasterOptions)> {
        if self.preview.is_some() || self.busy() || self.asked == Some(self.generation) {
            return None;
        }
        let o = self.options()?;
        self.asked = Some(self.generation);
        Some((self.generation, o))
    }

    /// A preview is being made for the current options.
    pub fn previewing(&self) -> bool {
        self.preview.is_none() && self.asked == Some(self.generation)
    }

    /// A preview arrived (dropped when the options changed since).
    pub fn previewed(&mut self, generation: u64, r: Result<String, String>) -> bool {
        if generation != self.generation {
            return false;
        }
        self.preview = Some(r);
        true
    }

    pub fn blocker(&self) -> Option<String> {
        if self.busy() {
            return Some("An image is being written".into());
        }
        if self.folder.is_none() {
            return Some("Choose the folder to put into the image".into());
        }
        if self.save_in.is_none() {
            return Some("Choose where the image goes".into());
        }
        let Some(out) = self.output() else {
            return Some("Give the image a file name".into());
        };
        if self.taken {
            return Some(format!(
                "{} exists already: choose another name (images are never overwritten)",
                out.display()
            ));
        }
        match &self.preview {
            None => Some("Checking the layout…".into()),
            Some(Err(_)) => Some("Fix the problem the preview shows".into()),
            Some(Ok(_)) => None,
        }
    }

    pub fn start(&mut self, time: &str) -> Option<MasterOptions> {
        if self.blocker().is_some() {
            return None;
        }
        let o = self.options()?;
        self.phase = Phase::Working;
        self.progress = "Writing the image…".into();
        self.fraction = None;
        self.log.clear();
        self.log
            .push((time.to_owned(), format!("Write {}", o.output.display())));
        self.result = None;
        self.error = None;
        Some(o)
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
                if let Some(f) = f.filter(|f| f.is_finite()) {
                    self.fraction = Some(f.clamp(0.0, 1.0));
                }
                if !s.is_empty() && s != self.progress {
                    self.log.push((time.to_owned(), s.clone()));
                    self.progress = s;
                }
            }
            JobEvent::Step(s) if !s.is_empty() => {
                self.log.push((time.to_owned(), s.clone()));
                self.progress = s;
            }
            _ => {}
        }
    }

    /// The job ended; the image now exists, so the next one needs a new
    /// name.
    pub fn finish(&mut self, time: &str, r: Result<Report, String>) {
        let stopping = self.phase == Phase::Stopping;
        self.fraction = None;
        match r {
            Ok(rep) => {
                self.phase = Phase::Done;
                self.log.push((time.to_owned(), rep.verdict.clone()));
                self.made = self.output();
                self.taken = true;
                self.result = Some(rep);
            }
            Err(e) => {
                self.log.push((time.to_owned(), format!("Failed: {e}")));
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
        match self.phase {
            Phase::Working => (
                match self.fraction {
                    Some(f) => format!("{} · {:.0} %", self.progress, f * 100.0),
                    None => self.progress.clone(),
                },
                Tone::Accent,
            ),
            Phase::Stopping => ("Stopping…".into(), Tone::Warn),
            Phase::Done => (
                self.result
                    .as_ref()
                    .map(|r| r.verdict.clone())
                    .unwrap_or_default(),
                Tone::Good,
            ),
            Phase::Stopped => (
                "Stopped: the unfinished image was removed".into(),
                Tone::Warn,
            ),
            Phase::Failed => (
                self.error
                    .clone()
                    .unwrap_or_else(|| "The image could not be written".into()),
                Tone::Bad,
            ),
            Phase::Idle => match self.blocker() {
                Some(b) => (b, Tone::Neutral),
                None => (
                    format!(
                        "Ready: {} is written as a new file",
                        self.output()
                            .map(|o| o.display().to_string())
                            .unwrap_or_default()
                    ),
                    Tone::Neutral,
                ),
            },
        }
    }

    pub fn status(&self) -> crate::status::Status {
        use crate::status::Status;
        match self.phase {
            Phase::Idle => Status::idle(false, self.blocker().is_none()),
            Phase::Working => Status::Working,
            Phase::Stopping => Status::Stopping,
            Phase::Done => Status::Complete,
            Phase::Stopped => Status::Stopped,
            Phase::Failed => Status::Failed,
        }
    }

    pub fn word(&self) -> (&'static str, Tone) {
        self.status().pair()
    }

    /// The preview text and its tone.
    pub fn preview_text(&self) -> (String, Tone) {
        match &self.preview {
            Some(Ok(t)) => (t.clone(), Tone::Neutral),
            Some(Err(e)) => (e.clone(), Tone::Bad),
            None if self.previewing() => ("Reading the folder…".into(), Tone::Neutral),
            None => (String::new(), Tone::Neutral),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_names_and_options() {
        let mut c = Create::default();
        assert!(c.start("t").is_none());
        let taken = |p: &Path| p == Path::new("/home/user/Holiday 2024.iso");
        c.set_folder("/home/user/Holiday 2024".into(), &taken);
        assert_eq!(c.name, "Holiday 2024-2");
        assert!(!c.taken);
        assert_eq!(c.volid, "HOLIDAY_2024");
        assert_eq!(
            c.output(),
            Some(PathBuf::from("/home/user/Holiday 2024-2.iso"))
        );
        c.set_name("Holiday 2024.iso", &taken);
        assert!(c.taken);
        assert!(c.blocker().unwrap().contains("never overwritten"));
        c.set_cue(true, &taken);
        assert!(!c.taken);
        assert_eq!(
            c.output(),
            Some(PathBuf::from("/home/user/Holiday 2024.cue"))
        );
        c.set_choice("udf", 3);
        c.set_flag("bridge", true);
        c.set_choice("hybrid", 2);
        c.set_choice("level", 2);
        c.set_text("date", "2024-01-01T00:00:00Z");
        c.set_boot(false, Some("/boot/bios.img".into()));
        let o = c.options().unwrap();
        assert_eq!(o.udf.as_deref(), Some("2.50"));
        assert!(o.bridge && o.cue);
        assert_eq!(o.hybrid.as_deref(), Some("gpt"));
        assert_eq!(o.iso_level, 2);
        assert_eq!(o.date.as_deref(), Some("2024-01-01T00:00:00Z"));
        assert_eq!(o.boot_bios, Some(PathBuf::from("/boot/bios.img")));
        c.set_choice("udf", 0);
        assert!(!c.bridge);
        assert!(!c.options().unwrap().bridge);
        assert_eq!(safe_name("../x/y"), "_x_y");
        assert_eq!(safe_name(""), "image");
    }

    #[test]
    fn preview_gates_the_run() {
        let mut c = Create::default();
        c.set_folder("/home/user/Photos".into(), &|_| false);
        assert_eq!(c.blocker().unwrap(), "Checking the layout…");
        let (g, _) = c.want_preview().unwrap();
        assert!(c.want_preview().is_none(), "asked once");
        assert!(c.previewing());
        c.set_text("volid", "NEW");
        // The answer for the old options is dropped.
        assert!(!c.previewed(g, Ok("old".into())));
        let (g, _) = c.want_preview().unwrap();
        assert!(c.previewed(g, Err("volume name too long".into())));
        assert!(c.blocker().unwrap().contains("preview"));
        c.set_text("volid", "OK");
        let (g, _) = c.want_preview().unwrap();
        c.previewed(g, Ok("layout".into()));
        assert!(c.blocker().is_none());
        let o = c.start("t").unwrap();
        assert_eq!(o.output, PathBuf::from("/home/user/Photos.iso"));
        c.event("t", JobEvent::Step("Write image".into()));
        c.event(
            "t",
            JobEvent::Fraction(Some(0.25), "Writing the file data".into()),
        );
        c.event(
            "t",
            JobEvent::Fraction(Some(0.5), "Writing the file data".into()),
        );
        assert_eq!(c.headline().0, "Writing the file data · 50 %");
        assert_eq!(c.log.len(), 3, "one line per step, not per update");
        c.finish(
            "t",
            Ok(Report {
                ok: true,
                verdict: "Created /home/user/Photos.iso".into(),
                text: String::new(),
            }),
        );
        assert_eq!(c.word().0, "COMPLETE");
        assert_eq!(c.made, Some(PathBuf::from("/home/user/Photos.iso")));
        assert!(c.blocker().unwrap().contains("exists already"));
        assert!(c.start("t").is_none());
    }
}
