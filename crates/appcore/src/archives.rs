// SPDX-License-Identifier: GPL-3.0-or-later
//! Damaged archives for the desktop app's "Data tapes & archives" page
//! (Archives tab): open a tar, cpio, zip, compressed or LTFS archive, an
//! NTBackup / Backup Exec `.bkf` (Microsoft Tape Format), a `tape read`
//! folder or one of its `file-NNNN.bin` (with its bad blocks, or the
//! image's ddrescue mapfile), with the further media of a backup that spans
//! tapes or files; list every member with what was recovered; extract the
//! chosen members (or all) into a new folder as a logged job. Encrypted and
//! password-protected sets are listed as such and never decrypted. The
//! input is only read.
//!
//! Provenance: original code over the CLI library (`drivesalvage::unpack`:
//! parsing and listing) and `drivesalvage-unpack` (reading and safe
//! extraction; it names the public format specifications it implements).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use drivesalvage_unpack::extract::{ExtractOptions, Extractor};
use drivesalvage_unpack::{Ctl, Progress, Sink};
use serde_json::json;

pub use drivesalvage_unpack::extract::{ExtractReport, NotWritten, Written};
pub use drivesalvage_unpack::mtf::{DataSet, Medium, MtfInfo};
pub use drivesalvage_unpack::{Kind, Member, Range, Report, Status, Summary};

use crate::jobs::{self, Ctx};
use crate::{human, Result, Update};

/// What a path is, before it is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum What {
    /// A `tape read` folder of an MTF tape (every tape file is read).
    TapeMtf,
    /// A `tape read` folder of an LTFS partition.
    TapeLtfs,
    /// A `tape read` folder of other tape files (open one of them).
    TapeFolder,
    /// One `file-NNNN.bin` of a `tape read` folder (its bad blocks apply).
    TapeFile,
    /// An NTBackup / Backup Exec `.bkf` file.
    Bkf,
    /// Any other file (an archive or an image of one).
    File,
    /// A folder that is not a tape read.
    Folder,
    Missing,
}

impl What {
    /// For people.
    pub fn text(self) -> &'static str {
        match self {
            What::TapeMtf => "Tape read folder (Microsoft Tape Format: NTBackup, Backup Exec)",
            What::TapeLtfs => "Tape read folder (LTFS)",
            What::TapeFolder => "Tape read folder",
            What::TapeFile => "Tape file of a tape read",
            What::Bkf => "NTBackup / Backup Exec file (.bkf)",
            What::File => "Archive file",
            What::Folder => "Folder",
            What::Missing => "Not found",
        }
    }

    /// Whether it can be opened as it is.
    pub fn opens(self) -> bool {
        !matches!(self, What::TapeFolder | What::Folder | What::Missing)
    }
}

/// What `p` is (reads a few header bytes, no more).
pub fn what(p: &Path) -> What {
    if p.is_dir() {
        if drivesalvage_unpack::ltfs::is_ltfs_dir(p) {
            What::TapeLtfs
        } else if drivesalvage_unpack::mtf::is_mtf_dir(p) {
            What::TapeMtf
        } else if p.join("report.json").is_file() {
            What::TapeFolder
        } else {
            What::Folder
        }
    } else if p.is_file() {
        if drivesalvage_unpack::tape::find(p).is_some() {
            What::TapeFile
        } else if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("bkf")) {
            What::Bkf
        } else {
            What::File
        }
    } else {
        What::Missing
    }
}

/// The ddrescue mapfile next to an image (`IMAGE.map`, or the extension
/// replaced by `.map`), as `unpack` finds it.
pub fn find_map(image: &Path) -> Option<PathBuf> {
    if !image.is_file() {
        return None;
    }
    let mut a = image.as_os_str().to_owned();
    a.push(".map");
    [PathBuf::from(a), image.with_extension("map")]
        .into_iter()
        .find(|p| p != image && p.is_file())
}

/// The archive to read: the first medium, its mapfile, and the further
/// media of a backup that spans tapes or files, in order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Source {
    pub path: PathBuf,
    /// `None`: the one next to the image, if any.
    pub map: Option<PathBuf>,
    pub next: Vec<PathBuf>,
}

impl Source {
    pub fn new(path: impl Into<PathBuf>) -> Source {
        Source {
            path: path.into(),
            ..Source::default()
        }
    }

    /// `unpack list ...` for this source.
    pub fn argv(&self, sub: &str) -> Vec<String> {
        let mut a = vec![sub.to_owned(), self.path.display().to_string()];
        if let Some(m) = &self.map {
            a.extend(["--map".into(), m.display().to_string()]);
        }
        for n in &self.next {
            a.extend(["--next".into(), n.display().to_string()]);
        }
        a
    }
}

/// An archive as read.
#[derive(Debug, Clone)]
pub struct Opened {
    pub source: Source,
    pub what: What,
    /// The mapfile used (given, or found next to the image).
    pub map: Option<PathBuf>,
    pub report: Report,
}

/// What a status means, for people.
pub fn status_text(s: Status) -> &'static str {
    match s {
        Status::Intact => "Intact",
        Status::Damaged => "Damaged",
        Status::Lost => "Lost",
        Status::Encrypted => "Encrypted",
        Status::Unsupported => "Unsupported",
    }
}

/// Why a member is not plainly readable, in plain words (`None`: intact).
pub fn status_explain(s: Status) -> Option<&'static str> {
    match s {
        Status::Intact => None,
        Status::Damaged => Some(
            "Part of it was recovered. Extracting damaged files writes zeros where bytes are missing and lists them in NAME.damage.json.",
        ),
        Status::Lost => Some("It is known to exist, but none of its data could be recovered."),
        Status::Encrypted => Some(
            "Encrypted by the backup program. drivesalvage lists it but never decrypts it or tries a password: restore it with the program that made the backup and its password.",
        ),
        Status::Unsupported => Some(
            "Stored in a way drivesalvage does not decode (a password-protected set, software compression such as Stac LZS, or a member type that is not a file). It is listed, not extracted.",
        ),
    }
}

/// "1.2 MB" ranges: "bytes 4,096 to 8,191 (4.1 kB)".
pub fn range_text(r: &Range) -> String {
    format!(
        "bytes {} to {} ({})",
        r.start,
        r.end.saturating_sub(1),
        human::bytes(r.len())
    )
}

impl Opened {
    /// Label and value pairs about the whole archive.
    pub fn props(&self) -> Vec<(String, String)> {
        let r = &self.report;
        let s = &r.summary;
        let mut v = vec![
            ("What".to_owned(), self.what.text().to_owned()),
            ("Format".into(), r.detail.clone()),
            (
                "Members".into(),
                format!(
                    "{} ({} intact{}{}{}{})",
                    s.members,
                    s.intact,
                    if s.damaged > 0 {
                        format!(", {} damaged", s.damaged)
                    } else {
                        String::new()
                    },
                    if s.lost > 0 {
                        format!(", {} lost", s.lost)
                    } else {
                        String::new()
                    },
                    if s.encrypted > 0 {
                        format!(", {} encrypted", s.encrypted)
                    } else {
                        String::new()
                    },
                    if s.unsupported > 0 {
                        format!(", {} unsupported", s.unsupported)
                    } else {
                        String::new()
                    },
                ),
            ),
            ("Data".into(), human::bytes(s.bytes)),
        ];
        if s.damaged_bytes > 0 {
            v.push(("Not recovered".into(), human::bytes(s.damaged_bytes)));
        }
        if r.missing_bytes > 0 {
            v.push((
                "Missing in the input".into(),
                format!(
                    "{} of {}",
                    human::bytes(r.missing_bytes),
                    human::bytes(r.input_bytes)
                ),
            ));
        }
        if let Some(m) = &self.map {
            v.push(("Mapfile".into(), m.display().to_string()));
        }
        for (i, n) in self.source.next.iter().enumerate() {
            v.push((format!("Medium {}", i + 2), n.display().to_string()));
        }
        if !r.complete {
            v.push((
                "Read".into(),
                "not to the end (stopped, or a limit was reached; see the notes)".into(),
            ));
        }
        v
    }

    /// MTF: a medium ends with an end-of-tape block and no later medium
    /// was given that continues it ("Add next tape/file…").
    pub fn continues(&self) -> bool {
        let Some(m) = &self.report.mtf else {
            return false;
        };
        m.media.last().is_some_and(|last| last.continues)
    }

    /// MTF backup sets, one line each: title, details.
    pub fn sets(&self) -> Vec<(String, String, SetFlags)> {
        let Some(m) = &self.report.mtf else {
            return Vec::new();
        };
        m.sets
            .iter()
            .map(|s| {
                let mut title = format!("Set {}", s.number);
                if let Some(n) = s.name.as_deref().filter(|n| !n.trim().is_empty()) {
                    title.push_str(&format!(": {}", n.trim()));
                }
                let mut d: Vec<String> = Vec::new();
                if let Some(t) = &s.backup_type {
                    d.push(t.clone());
                }
                if let Some(t) = &s.date {
                    d.push(t.clone());
                }
                if let Some(u) = s.user.as_deref().filter(|u| !u.is_empty()) {
                    d.push(u.to_owned());
                }
                let vols: Vec<String> = s
                    .volumes
                    .iter()
                    .filter_map(|v| v.device.clone().or_else(|| v.name.clone()))
                    .collect();
                if !vols.is_empty() {
                    d.push(vols.join(", "));
                }
                d.push(format!("{} files, {}", s.files, human::bytes(s.bytes)));
                if let Some(sw) = &s.software {
                    d.push(sw.clone());
                }
                let flags = SetFlags {
                    encrypted: s.encrypted,
                    password: s.password,
                    compressed: s.compressed,
                    aborted: s.aborted,
                    unfinished: !s.ended,
                    continued: s.continued,
                    corrupt: s.corrupt_files.unwrap_or(0),
                };
                (title, d.join(" · "), flags)
            })
            .collect()
    }

    /// Everything about member `i`, for the detail pane.
    pub fn member_detail(&self, i: usize) -> Option<String> {
        let m = self.report.members.get(i)?;
        let mut t = String::new();
        t.push_str(&format!("{}\n", m.path));
        t.push_str(&format!(
            "{} · {} · {}\n",
            m.kind.name(),
            status_text(m.status),
            human::bytes(m.size)
        ));
        if let Some(x) = status_explain(m.status) {
            t.push_str(&format!("{x}\n"));
        }
        if let Some(Ok(ts)) = m.mtime.map(jiff::Timestamp::from_second) {
            t.push_str(&format!(
                "Modified: {}\n",
                ts.strftime("%Y-%m-%d %H:%M:%S UTC")
            ));
        }
        if let Some(l) = &m.link {
            t.push_str(&format!("Link to: {l}\n"));
        }
        if let Some(me) = &m.method {
            t.push_str(&format!("Method: {me}\n"));
        }
        match m.checksum_ok {
            Some(true) => t.push_str("Checksum: verified\n"),
            Some(false) => t.push_str("Checksum: does not match\n"),
            None => {}
        }
        if m.resynced {
            t.push_str("Found again after damage: members before it may be lost\n");
        }
        if !m.damaged.is_empty() {
            t.push_str(&format!(
                "Not recovered: {} in {} range{}\n",
                human::bytes(m.damaged_bytes()),
                m.damaged.len(),
                if m.damaged.len() == 1 { "" } else { "s" }
            ));
            for r in m.damaged.iter().take(200) {
                t.push_str(&format!("  {}\n", range_text(r)));
            }
            if m.damaged.len() > 200 {
                t.push_str(&format!("  … and {} more\n", m.damaged.len() - 200));
            }
        }
        for n in m.notes.iter().take(40) {
            t.push_str(&format!("Note: {n}\n"));
        }
        Some(t)
    }

    /// The archive's notes and lost regions, for the report pane.
    pub fn notes(&self) -> String {
        let r = &self.report;
        let mut t = String::new();
        for n in &r.notes {
            t.push_str(&format!("{n}\n"));
        }
        if let Some(l) = &r.layer {
            for n in &l.notes {
                t.push_str(&format!("{}: {n}\n", l.kind));
            }
        }
        for l in r.lost_regions.iter().take(200) {
            t.push_str(&format!(
                "Skipped bytes {} to {} ({}): {}\n",
                l.start,
                l.end.saturating_sub(1),
                human::bytes(l.end.saturating_sub(l.start)),
                l.reason
            ));
        }
        if let Some(m) = &r.mtf {
            for (k, n) in &m.unknown_blocks {
                t.push_str(&format!(
                    "{n} descriptor block(s) of unknown type {k} skipped\n"
                ));
            }
            for (k, n) in &m.unknown_streams {
                t.push_str(&format!("{n} stream(s) of unknown type {k} skipped\n"));
            }
        }
        t
    }
}

/// What a backup set is marked with.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SetFlags {
    pub encrypted: bool,
    pub password: bool,
    pub compressed: bool,
    pub aborted: bool,
    pub unfinished: bool,
    pub continued: bool,
    pub corrupt: u32,
}

impl SetFlags {
    /// Short badge text and a plain explanation of the most important flag.
    pub fn badge(&self) -> Option<(&'static str, &'static str)> {
        if self.encrypted {
            Some((
                "ENCRYPTED",
                "The set is encrypted: listed, never decrypted.",
            ))
        } else if self.password {
            Some((
                "PASSWORD",
                "The set is password-protected: listed, not extracted; no password is tried.",
            ))
        } else if self.aborted {
            Some((
                "ABORTED",
                "The backup program stopped while writing this set.",
            ))
        } else if self.unfinished {
            Some((
                "INCOMPLETE",
                "The set's end block was not found (damage, or it continues on another medium).",
            ))
        } else if self.corrupt > 0 {
            Some((
                "CORRUPT FILES",
                "The backup program could not read some files when it made the set.",
            ))
        } else if self.compressed {
            Some((
                "COMPRESSED",
                "Software compression may be in use: compressed frames are listed as unsupported.",
            ))
        } else {
            None
        }
    }
}

/// Open `src`: list every member (nothing is written). `cancel` stops the
/// read (the members so far are kept, `report.complete` is false).
pub fn open(
    src: &Source,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(Progress),
) -> Result<Opened> {
    let w = what(&src.path);
    match w {
        What::Missing => return Err(format!("{} does not exist", src.path.display())),
        What::Folder => {
            return Err(format!(
                "{} is a folder but not a tape read: choose an archive file, a .bkf or a tape read folder",
                src.path.display()
            ))
        }
        What::TapeFolder => {
            return Err(format!(
                "{} holds tape files that are not one archive: open one of its file-NNNN.bin",
                src.path.display()
            ))
        }
        _ => {}
    }
    let a = drivesalvage::unpack::parse(&src.argv("list"))?
        .ok_or_else(|| "unpack list: nothing to list".to_owned())?;
    let o = drivesalvage::unpack::unpack(&a, cancel, progress)?;
    Ok(Opened {
        source: src.clone(),
        what: w,
        map: o.map,
        report: o.report,
    })
}

/// What to extract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractRequest {
    pub source: Source,
    /// The mapfile used when it was opened.
    pub map: Option<PathBuf>,
    /// A new or empty folder.
    pub out: PathBuf,
    /// Member paths; a folder's path takes everything under it. Empty:
    /// every member.
    pub paths: Vec<String>,
    /// Also damaged files (missing bytes as zeros, with a sidecar).
    pub include_damaged: bool,
}

impl ExtractRequest {
    /// The equivalent command line (`--path` once per chosen member).
    pub fn argv(&self) -> Vec<String> {
        let mut a = vec!["unpack".to_owned()];
        a.extend(
            Source {
                map: self.map.clone(),
                ..self.source.clone()
            }
            .argv("extract"),
        );
        a.extend(["-o".into(), self.out.display().to_string()]);
        for p in &self.paths {
            a.extend(["--path".into(), p.clone()]);
        }
        if self.include_damaged {
            a.push("--include-damaged".into());
        }
        a
    }

    /// Why it cannot run, if it cannot.
    pub fn blocker(&self) -> Option<String> {
        if self.out.as_os_str().is_empty() {
            return Some("Choose a folder for the files".into());
        }
        match fs::read_dir(&self.out).map(|mut d| d.next().is_some()) {
            Ok(true) => {
                return Some(format!(
                    "{} is not empty: files go into a new or empty folder (nothing is replaced)",
                    self.out.display()
                ))
            }
            Ok(false) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Some(format!("cannot use {}: {e}", self.out.display())),
        }
        let inside = |input: &Path| {
            let i = input.canonicalize().ok()?;
            let parent = self.out.parent().and_then(|p| p.canonicalize().ok())?;
            let o = parent.join(self.out.file_name()?);
            Some(o == i || (input.is_dir() && o.starts_with(&i)))
        };
        if std::iter::once(&self.source.path)
            .chain(&self.source.next)
            .any(|p| inside(p) == Some(true))
        {
            return Some(format!(
                "{} is the input or inside it: choose another folder",
                self.out.display()
            ));
        }
        None
    }
}

/// The extraction's outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extracted {
    pub out: PathBuf,
    pub report: ExtractReport,
    /// The archive was read to its end.
    pub complete: bool,
}

impl Extracted {
    pub fn damaged(&self) -> usize {
        self.report.written.iter().filter(|w| w.damaged).count()
    }

    pub fn verdict(&self) -> String {
        let r = &self.report;
        let mut s = format!(
            "{} written ({})",
            match r.written.len() {
                1 => "1 file".to_owned(),
                n => format!("{n} files"),
            },
            human::bytes(r.bytes_written)
        );
        let d = self.damaged();
        if d > 0 {
            s.push_str(&format!(
                ", {d} of them damaged (zeros where bytes are missing)"
            ));
        }
        if !r.skipped.is_empty() {
            s.push_str(&format!(", {} not written", r.skipped.len()));
        }
        if !r.errors.is_empty() {
            s.push_str(&format!(", {} failed", r.errors.len()));
        }
        if r.limited {
            s.push_str("; the output limit stopped it");
        } else if !self.complete {
            s.push_str("; the archive was not read to its end");
        }
        s
    }

    /// Why each member was not written (the first 500).
    pub fn details(&self) -> String {
        let r = &self.report;
        let mut t = String::new();
        for w in r.written.iter().filter(|w| w.damaged).take(500) {
            t.push_str(&format!(
                "Damaged: {} ({} missing, zeros)\n",
                w.path,
                human::bytes(w.damaged_bytes)
            ));
        }
        for n in r.skipped.iter().take(500) {
            t.push_str(&format!("Not written: {}: {}\n", n.path, n.reason));
        }
        for n in r.errors.iter().take(500) {
            t.push_str(&format!("Failed: {}: {}\n", n.path, n.reason));
        }
        t
    }
}

/// Only the chosen members go to the extractor.
struct Chosen<'a> {
    inner: &'a mut Extractor,
    exact: HashSet<String>,
    prefixes: Vec<String>,
}

impl Chosen<'_> {
    fn wanted(&self, p: &str) -> bool {
        if self.exact.is_empty() && self.prefixes.is_empty() {
            return true;
        }
        self.exact.contains(p) || self.prefixes.iter().any(|x| p.starts_with(x.as_str()))
    }
}

impl Sink for Chosen<'_> {
    fn begin(&mut self, m: &Member) -> bool {
        self.wanted(&m.path) && self.inner.begin(m)
    }
    fn data(&mut self, off: u64, bytes: &[u8]) -> std::result::Result<(), String> {
        self.inner.data(off, bytes)
    }
    fn end(&mut self, m: &Member) {
        if self.wanted(&m.path) {
            self.inner.end(m)
        }
    }
    fn amend(&mut self, m: &Member) {
        if self.wanted(&m.path) {
            self.inner.amend(m)
        }
    }
    fn cancelled(&self) -> bool {
        self.inner.cancelled()
    }
}

/// The extraction itself, inside a job.
pub fn extract_in(c: &mut Ctx<'_>, req: &ExtractRequest) -> Result<Extracted> {
    if let Some(b) = req.blocker() {
        return Err(b);
    }
    let t0 = c.step("Extract files", &req.argv())?;
    fs::create_dir_all(&req.out)
        .map_err(|e| human::error(&format!("cannot create {}: {e}", req.out.display())))?;
    let a = drivesalvage::unpack::parse(&req.source.argv("list"))?
        .ok_or_else(|| "unpack: nothing to read".to_owned())?;
    let eo = ExtractOptions {
        include_damaged: req.include_damaged,
        force: false,
        prefix: None,
        max_output: a.max_output,
        set_times: true,
    };
    let mut x = Extractor::new(&req.out, eo)?;
    let mut exact = HashSet::new();
    let mut prefixes = Vec::new();
    for p in &req.paths {
        exact.insert(p.trim_end_matches('/').to_owned());
        prefixes.push(format!("{}/", p.trim_end_matches('/')));
    }
    let stop = c.stop;
    let cancel = || stop.load(Ordering::Relaxed);
    let mut last = std::time::Instant::now() - std::time::Duration::from_secs(1);
    let r = {
        let update = &mut *c.update;
        let mut chosen = Chosen {
            inner: &mut x,
            exact,
            prefixes,
        };
        let mut prog = |p: Progress| {
            if last.elapsed().as_millis() >= 100 {
                last = std::time::Instant::now();
                update(Update::Fraction(
                    (p.total > 0).then_some(p.done as f64 / p.total as f64),
                    format!(
                        "{} of {} read · {} members",
                        human::bytes(p.done),
                        human::bytes(p.total),
                        p.members
                    ),
                ));
            }
        };
        let mut ctl = Ctl {
            inner: &mut chosen,
            cancel: &cancel,
            progress: &mut prog,
        };
        drivesalvage_unpack::read_path(&req.source.path, req.map.as_deref(), &a.opts, &mut ctl)
    };
    let xr = x.finish();
    let report = r.map_err(|e| e.0)?;
    let out = Extracted {
        out: req.out.clone(),
        complete: report.complete && !xr.limited,
        report: xr,
    };
    c.end(
        "Extract files",
        t0,
        &json!({
            "written": out.report.written.len(),
            "bytes": out.report.bytes_written,
            "damaged": out.damaged(),
            "skipped": out.report.skipped.len(),
            "errors": out.report.errors.len(),
            "complete": out.complete,
        }),
    )?;
    if c.cancelled() {
        return Err("Cancelled: the files written so far are kept".into());
    }
    Ok(out)
}

/// Extract as a logged job (`archive-extract`; the work log is in the
/// app's job folder, the files in `req.out`). Never replaces a file.
pub fn extract(
    req: &ExtractRequest,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<Extracted> {
    if let Some(b) = req.blocker() {
        return Err(b);
    }
    let folder = jobs::state_job_folder("archive-extract")?;
    let label = req
        .source
        .path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    jobs::run(
        "archive-extract",
        &label,
        &folder,
        json!({"input": req.source.path, "next": req.source.next, "output": req.out,
               "members": req.paths.len(), "include_damaged": req.include_damaged}),
        stop,
        update,
        |c| extract_in(c, req),
        Extracted::verdict,
    )
}

#[cfg(test)]
#[path = "archives_tests.rs"]
mod tests;
