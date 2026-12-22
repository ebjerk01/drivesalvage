// SPDX-License-Identifier: GPL-3.0-or-later
//! The library bit-rot check: re-hash every archived image and extracted
//! file against the hashes recorded when the disc was archived, and say
//! which changed, went missing or cannot be read any more.
//!
//! - **Images**: the image's data file (the ISO, IMG or BIN) against the
//!   record's `image_sha256`.
//! - **Files**: every extracted copy with a catalogue hash.
//! - **Error-correction data**: an image with a sidecar (`IMAGE.ecc`, see
//!   docs/ECC.md) or an augmented ECC area is verified with it when it
//!   fails, and [`Repair`] can write a repaired copy (never the original,
//!   unless asked with `force`). [`Options::create_ecc`] makes a sidecar
//!   for images that have none, after their hash checked out.
//!
//! A check can be stopped and goes on where it stopped: the discs done so
//! far are kept in `catalogue/check-state.json` until the check finishes.
//! Each disc's last check is kept in its folder (`archive-check.json`,
//! [`last_check`]); `older_than_days` and `sample` use it to spread the work
//! of a big library over several runs.
//!
//! Provenance: original code over this crate's catalogue and the
//! `drivesalvage-ecc` sidecar and augmented-image functions (docs/ECC.md,
//! docs/ECC-FORMAT.md); SHA-256 from FIPS 180-4 through the `sha2` crate.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::catalogue::{export_dir, Catalogue};
use crate::fsutil::{hex, read_json, write_json};
use crate::library::Library;
use crate::model::DiscRecord;
use crate::{clock, Result};

/// The last check of a disc, in its folder.
pub const LAST_CHECK_FILE: &str = "archive-check.json";
/// An unfinished check, in the catalogue folder.
pub const STATE_FILE: &str = "check-state.json";
/// Most problems kept per disc in the record of its last check.
const MAX_KEPT: usize = 100;

/// What to do with a damaged image that has error-correction data.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Repair {
    /// Only say whether it can be repaired.
    #[default]
    No,
    /// Write a repaired copy next to the image (`NAME.repaired.EXT`); an
    /// existing copy is replaced only with `force`.
    Copy { force: bool },
    /// Repair the image itself. Needs `force`, because it changes the
    /// archive.
    InPlace,
}

/// What to check.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Only these discs (ids or unique prefixes); empty: all.
    pub discs: Vec<String>,
    /// Skip discs checked fewer than this many days ago.
    pub older_than_days: Option<u64>,
    /// Check at most this many discs, those checked longest ago first.
    pub sample: Option<usize>,
    /// Skip the images (files only).
    pub no_images: bool,
    /// Skip the extracted files (images only).
    pub no_files: bool,
    pub repair: Repair,
    /// Make ECC sidecars for images that have none (after their hash
    /// checked out), with this many parity roots (see `ecc::parse_redundancy`).
    pub create_ecc: Option<u16>,
    /// Throw away an unfinished check instead of going on with it.
    pub restart: bool,
    /// Do not write `archive-check.json` (a dry look).
    pub no_record: bool,
}

/// What is wrong with one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Problem {
    /// Readable, but not what was archived.
    Changed,
    /// Gone.
    Missing,
    /// Reading it failed.
    Unreadable,
}

impl Problem {
    pub fn name(self) -> &'static str {
        match self {
            Problem::Changed => "changed",
            Problem::Missing => "missing",
            Problem::Unreadable => "unreadable",
        }
    }
}

/// One bad file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub problem: Problem,
    /// `image` or `file`.
    pub what: String,
    /// The file, relative to the library.
    pub path: String,
    /// The path on the disc (files only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc_path: Option<String>,
    pub expected_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_sha256: Option<String>,
    /// The read error, for unreadable files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The image's error-correction data and what it can do.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EccState {
    /// The sidecar (relative to the library), or `augmented`.
    pub source: String,
    /// The ECC verify status (`good`, `repairable`, `unrepairable`, ...),
    /// when it was run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Damaged data blocks found, and how many of them can be repaired.
    #[serde(default)]
    pub damaged_blocks: u64,
    #[serde(default)]
    pub repairable_blocks: u64,
    /// A repair was written here (relative to the library).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repaired: Option<String>,
    /// Whether the repaired image has the archived SHA-256.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repaired_matches: Option<bool>,
    /// The sidecar was made by this check.
    #[serde(default)]
    pub created: bool,
    /// Why ECC could not be used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One disc's result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiscCheck {
    pub id: String,
    pub name: String,
    pub folder: String,
    /// Files hashed (the image counts as one).
    pub files: u64,
    pub bytes: u64,
    /// Files without a recorded hash (damaged on the disc, never extracted).
    pub no_hash: u64,
    pub findings: Vec<Finding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ecc: Option<EccState>,
}

impl DiscCheck {
    pub fn ok(&self) -> bool {
        self.findings.is_empty()
    }
}

/// The last check of a disc (`archive-check.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LastCheck {
    pub format: u32,
    /// When it ended (RFC 3339).
    pub time: String,
    pub ok: bool,
    pub files: u64,
    pub bytes: u64,
    pub changed: u64,
    pub missing: u64,
    pub unreadable: u64,
    /// The first findings (at most 100).
    #[serde(default)]
    pub findings: Vec<Finding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ecc: Option<EccState>,
}

/// The last check of the disc in `folder`, if it was ever checked.
pub fn last_check(folder: &Path) -> Option<LastCheck> {
    read_json(&folder.join(LAST_CHECK_FILE)).ok()
}

/// The last check of every disc, by id (for the catalogue views).
pub fn last_checks(lib: &Library) -> Result<BTreeMap<String, LastCheck>> {
    Ok(lib
        .records()?
        .into_iter()
        .filter_map(|(f, r)| last_check(&f).map(|c| (r.id, c)))
        .collect())
}

/// Writes a disc's last check.
pub fn record_check(folder: &Path, d: &DiscCheck) -> Result<()> {
    let count = |p: Problem| d.findings.iter().filter(|f| f.problem == p).count() as u64;
    write_json(
        &folder.join(LAST_CHECK_FILE),
        &LastCheck {
            format: 1,
            time: clock::now_rfc3339(),
            ok: d.ok(),
            files: d.files,
            bytes: d.bytes,
            changed: count(Problem::Changed),
            missing: count(Problem::Missing),
            unreadable: count(Problem::Unreadable),
            findings: d.findings.iter().take(MAX_KEPT).cloned().collect(),
            ecc: d.ecc.clone(),
        },
    )
}

/// The whole check.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Report {
    /// When the check started (RFC 3339; the first run of a resumed check).
    pub started: String,
    #[serde(default)]
    pub finished: Option<String>,
    /// It went on from an earlier, stopped run.
    pub resumed: bool,
    /// It was stopped; run it again to go on.
    pub cancelled: bool,
    /// Discs in the library, chosen for this check, and checked so far.
    pub discs_total: usize,
    pub discs_chosen: usize,
    pub discs_checked: usize,
    /// Discs left out by `older_than_days` / `sample` / `discs`.
    pub discs_skipped: usize,
    pub files: u64,
    pub bytes: u64,
    pub changed: u64,
    pub missing: u64,
    pub unreadable: u64,
    /// Discs with findings, or with ECC news.
    pub discs: Vec<DiscCheck>,
    /// Discs whose image could be repaired from its ECC data.
    pub repairable: Vec<String>,
    /// ECC sidecars made.
    pub ecc_created: u64,
}

impl Report {
    pub fn ok(&self) -> bool {
        self.changed + self.missing + self.unreadable == 0
    }

    fn add(&mut self, d: DiscCheck) {
        self.discs_checked += 1;
        self.files += d.files;
        self.bytes += d.bytes;
        for f in &d.findings {
            match f.problem {
                Problem::Changed => self.changed += 1,
                Problem::Missing => self.missing += 1,
                Problem::Unreadable => self.unreadable += 1,
            }
        }
        if let Some(e) = &d.ecc {
            if e.created {
                self.ecc_created += 1;
            }
            if e.repairable_blocks > 0 && e.repairable_blocks == e.damaged_blocks {
                self.repairable.push(d.id.clone());
            }
        }
        if !d.ok()
            || d.ecc
                .as_ref()
                .is_some_and(|e| e.created || e.status.is_some())
        {
            self.discs.push(d);
        }
    }
}

/// Progress of a check.
#[derive(Debug, Clone, Serialize)]
pub struct Progress {
    /// 1-based disc number and the discs chosen.
    pub disc: usize,
    pub discs: usize,
    pub id: String,
    /// Bytes hashed of this disc so far, and its total.
    pub done: u64,
    pub total: u64,
    /// The file being hashed (relative to the library).
    pub file: String,
}

/// Cancellation and progress.
pub struct Hooks<'a> {
    pub stop: &'a (dyn Fn() -> bool + Sync),
    pub progress: &'a mut dyn FnMut(&Progress),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct State {
    started: String,
    chosen: Vec<String>,
    report: Report,
}

/// The data file of an archived image: the file its `.sha256` names, else
/// the first `FILE` of a cue sheet, else the image itself.
pub fn image_data_file(folder: &Path, r: &DiscRecord) -> Option<PathBuf> {
    let export = export_dir(folder, r);
    let image = export.join(r.image.as_deref()?);
    let stem = Path::new(r.image.as_deref()?)
        .file_stem()?
        .to_string_lossy()
        .into_owned();
    if let Ok(t) = std::fs::read_to_string(export.join(format!("{stem}.sha256"))) {
        if let Some(name) = t
            .lines()
            .next()
            .and_then(|l| l.split_once("  "))
            .map(|x| x.1)
        {
            let name = name.trim();
            if !name.is_empty() && !name.contains('/') && name != ".." {
                return Some(export.join(name));
            }
        }
    }
    let is_cue = image
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("cue"));
    if is_cue {
        let text = std::fs::read_to_string(&image).ok()?;
        for l in text.lines() {
            let l = l.trim();
            if l.len() > 5 && l[..5].eq_ignore_ascii_case("FILE ") {
                let rest = l[5..].trim();
                let name = match rest.strip_prefix('"') {
                    Some(q) => q.split('"').next()?,
                    None => rest.split_whitespace().next()?,
                };
                if name.contains('/') || name == ".." {
                    return None;
                }
                return Some(export.join(name));
            }
        }
        return None;
    }
    Some(image)
}

/// The ECC data of an image file: a sidecar next to it, else an augmented
/// ECC area inside it.
fn find_ecc(data: &Path, image: Option<&Path>) -> Option<drivesalvage_ecc::EccSource> {
    let mut cands = vec![with_suffix(data, ".ecc")];
    if let Some(i) = image.filter(|i| *i != data) {
        cands.push(with_suffix(i, ".ecc"));
    }
    for c in cands {
        if c.is_file() {
            return Some(drivesalvage_ecc::EccSource::Sidecar(c));
        }
    }
    let aug = drivesalvage_ecc::EccSource::Augmented { scan: false };
    drivesalvage_ecc::check::open(data, &aug).ok().map(|_| aug)
}

fn with_suffix(p: &Path, s: &str) -> PathBuf {
    let mut o = p.as_os_str().to_owned();
    o.push(s);
    PathBuf::from(o)
}

/// SHA-256 of a file; I/O errors keep their kind (missing or unreadable).
fn hash(
    path: &Path,
    stop: &dyn Fn() -> bool,
    tick: &mut dyn FnMut(u64),
) -> std::result::Result<String, std::io::Error> {
    let mut f = File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        if stop() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "cancelled",
            ));
        }
        let n = match f.read(&mut buf) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        tick(n as u64);
    }
    Ok(hex(&h.finalize()))
}

enum Hashed {
    Ok,
    Finding(Finding),
    Cancelled,
}

struct Item {
    what: &'static str,
    path: PathBuf,
    disc_path: Option<String>,
    sha256: String,
    size: u64,
}

fn check_item(
    lib: &Library,
    it: &Item,
    stop: &dyn Fn() -> bool,
    tick: &mut dyn FnMut(u64),
) -> Hashed {
    let finding = |problem, actual: Option<String>, error: Option<String>| {
        Hashed::Finding(Finding {
            problem,
            what: it.what.into(),
            path: lib.relative(&it.path),
            disc_path: it.disc_path.clone(),
            expected_sha256: it.sha256.clone(),
            actual_sha256: actual,
            error,
        })
    };
    match hash(&it.path, stop, tick) {
        Ok(h) if h.eq_ignore_ascii_case(&it.sha256) => Hashed::Ok,
        Ok(h) => finding(Problem::Changed, Some(h), None),
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => Hashed::Cancelled,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => finding(Problem::Missing, None, None),
        Err(e) => finding(Problem::Unreadable, None, Some(e.to_string())),
    }
}

/// Runs the ECC part for an image: verify (and repair) when it failed,
/// create a sidecar when asked and it passed.
fn ecc_step(
    lib: &Library,
    data: &Path,
    image: Option<&Path>,
    expected: &str,
    image_failed: bool,
    opts: &Options,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<EccState> {
    let src = find_ecc(data, image);
    // The ECC functions poll an AtomicBool: mirror the caller's stop into it
    // from their progress callback.
    let cancel = AtomicBool::new(false);
    let mirror = |_: &drivesalvage_ecc::Progress| {
        if stop() {
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    };
    let ctl = drivesalvage_ecc::Control {
        cancel: Some(&cancel),
        progress: Some(&mirror),
        threads: 0,
    };
    if stop() {
        return None;
    }
    let source_name = |s: &drivesalvage_ecc::EccSource| match s {
        drivesalvage_ecc::EccSource::Sidecar(p) => lib.relative(p),
        drivesalvage_ecc::EccSource::Augmented { .. } => "augmented".into(),
    };
    match (src, image_failed) {
        (None, false) => {
            let roots = opts.create_ecc?;
            let out = with_suffix(data, ".ecc");
            let o = drivesalvage_ecc::CreateOptions {
                roots,
                ..Default::default()
            };
            let r = drivesalvage_ecc::create_sidecar(data, &out, &o, &ctl);
            Some(match r {
                Ok(_) => EccState {
                    source: lib.relative(&out),
                    status: None,
                    damaged_blocks: 0,
                    repairable_blocks: 0,
                    repaired: None,
                    repaired_matches: None,
                    created: true,
                    error: None,
                },
                Err(e) => EccState {
                    source: lib.relative(&out),
                    status: None,
                    damaged_blocks: 0,
                    repairable_blocks: 0,
                    repaired: None,
                    repaired_matches: None,
                    created: false,
                    error: Some(format!("could not create ECC data: {e}")),
                },
            })
        }
        (None, true) | (Some(_), false) => None,
        (Some(src), true) => {
            let mut st = EccState {
                source: source_name(&src),
                status: None,
                damaged_blocks: 0,
                repairable_blocks: 0,
                repaired: None,
                repaired_matches: None,
                created: false,
                error: None,
            };
            let spec = drivesalvage_ecc::ImageSpec::new(data);
            match drivesalvage_ecc::verify(&spec, &src, &ctl) {
                Ok(v) => {
                    st.status = Some(v.status.to_owned());
                    st.damaged_blocks = v.data.damaged + v.data.missing;
                    st.repairable_blocks = v.repairable_blocks;
                }
                Err(e) => {
                    st.error = Some(format!("ECC verify: {e}"));
                    return Some(st);
                }
            }
            let out = match opts.repair {
                Repair::No => return Some(st),
                Repair::Copy { force } => {
                    let name = data.file_name()?.to_string_lossy().into_owned();
                    let (stem, ext) = match name.rsplit_once('.') {
                        Some((s, e)) => (s.to_owned(), format!(".{e}")),
                        None => (name.clone(), String::new()),
                    };
                    let p = data.with_file_name(format!("{stem}.repaired{ext}"));
                    (
                        drivesalvage_ecc::RepairOutput::NewFile {
                            path: p.clone(),
                            overwrite: force,
                        },
                        p,
                    )
                }
                Repair::InPlace => (drivesalvage_ecc::RepairOutput::InPlace, data.to_owned()),
            };
            match drivesalvage_ecc::repair(&spec, &src, &out.0, &ctl) {
                Ok(r) if r.status == "repaired" || r.status == "nothing-to-do" => {
                    st.repaired = Some(lib.relative(&out.1));
                    st.repaired_matches = match hash(&out.1, stop, &mut |_| {}) {
                        Ok(h) => Some(h.eq_ignore_ascii_case(expected)),
                        Err(_) => None,
                    };
                }
                Ok(r) => {
                    st.error = Some(format!(
                        "ECC repair: {} ({} blocks still damaged); nothing was kept",
                        r.status, r.unrepaired_blocks
                    ));
                    if let drivesalvage_ecc::RepairOutput::NewFile { path, .. } = &out.0 {
                        if r.status == "failed" {
                            let _ = std::fs::remove_file(path);
                        }
                    }
                }
                Err(e) => st.error = Some(format!("ECC repair: {e}")),
            }
            Some(st)
        }
    }
}

/// Checks one disc.
fn check_disc(
    lib: &Library,
    folder: &Path,
    r: &DiscRecord,
    cat: &Catalogue,
    opts: &Options,
    stop: &(dyn Fn() -> bool + Sync),
    progress: &mut dyn FnMut(u64, u64, &str),
) -> Option<DiscCheck> {
    let mut items = Vec::new();
    let data = image_data_file(folder, r);
    let image = r.image.as_deref().map(|i| export_dir(folder, r).join(i));
    if !opts.no_images {
        if let (Some(d), Some(h)) = (&data, &r.image_sha256) {
            items.push(Item {
                what: "image",
                size: std::fs::metadata(d).map(|m| m.len()).unwrap_or(0),
                path: d.clone(),
                disc_path: None,
                sha256: h.clone(),
            });
        }
    }
    let mut no_hash = 0;
    if !opts.no_files {
        if let Some(e) = cat.entries.iter().find(|e| e.record.id == r.id) {
            for f in &e.files {
                match (&f.sha256, &f.copy) {
                    (Some(h), Some(c)) => items.push(Item {
                        what: "file",
                        path: folder.join(c),
                        disc_path: Some(f.path.clone()),
                        sha256: h.clone(),
                        size: f.size,
                    }),
                    _ => no_hash += 1,
                }
            }
        }
    }
    let total: u64 = items.iter().map(|i| i.size).sum();
    let mut d = DiscCheck {
        id: r.id.clone(),
        name: r.title.clone().unwrap_or_else(|| r.label.clone()),
        folder: lib.relative(folder),
        files: 0,
        bytes: 0,
        no_hash,
        findings: Vec::new(),
        ecc: None,
    };
    let mut image_failed = false;
    let mut done = 0u64;
    for it in &items {
        let name = lib.relative(&it.path);
        progress(done, total, &name);
        let mut last = 0u64;
        let r = check_item(lib, it, stop, &mut |n| {
            done += n;
            if done - last >= 64 << 20 {
                last = done;
                progress(done, total, &name);
            }
        });
        match r {
            Hashed::Cancelled => return None,
            Hashed::Ok => {}
            Hashed::Finding(f) => {
                if it.what == "image" {
                    image_failed = true;
                }
                d.findings.push(f);
            }
        }
        d.files += 1;
        d.bytes += std::fs::metadata(&it.path).map(|m| m.len()).unwrap_or(0);
    }
    if !opts.no_images {
        if let (Some(data), Some(h)) = (&data, &r.image_sha256) {
            let missing = d
                .findings
                .iter()
                .any(|f| f.what == "image" && f.problem == Problem::Missing);
            if !missing {
                d.ecc = ecc_step(lib, data, image.as_deref(), h, image_failed, opts, stop);
            }
        }
    }
    if stop() {
        return None;
    }
    Some(d)
}

fn days_since(rfc3339: &str) -> Option<u64> {
    let t: jiff::Timestamp = rfc3339.parse().ok()?;
    let secs = jiff::Timestamp::now().as_second() - t.as_second();
    Some((secs.max(0) / 86400) as u64)
}

/// Chooses the discs for a check, in check order.
fn choose(lib: &Library, all: &[(PathBuf, DiscRecord)], opts: &Options) -> Result<Vec<String>> {
    let mut ids: Vec<(Option<String>, String)> = Vec::new();
    for want in &opts.discs {
        lib.find(want)?;
    }
    for (f, r) in all {
        if !opts.discs.is_empty()
            && !opts
                .discs
                .iter()
                .any(|w| r.id == *w || r.id.starts_with(w.as_str()))
        {
            continue;
        }
        let last = last_check(f).map(|c| c.time);
        if let (Some(min), Some(t)) = (opts.older_than_days, &last) {
            if days_since(t).is_some_and(|d| d < min) {
                continue;
            }
        }
        ids.push((last, r.id.clone()));
    }
    if opts.sample.is_some() {
        // Never checked first, then the oldest checks.
        ids.sort();
    }
    let n = opts.sample.unwrap_or(usize::MAX);
    Ok(ids.into_iter().take(n).map(|(_, id)| id).collect())
}

/// Checks the library. An unfinished earlier check is continued unless
/// `restart`; a stopped check returns its report so far with `cancelled`.
pub fn run(lib: &Library, opts: &Options, hooks: &mut Hooks) -> Result<Report> {
    // Changing the archive needs the library to itself.
    let _lock = match opts.repair {
        Repair::InPlace => Some(lib.lock("check --repair --in-place")?),
        _ => None,
    };
    let state_path = lib.catalogue_dir().join(STATE_FILE);
    let all = lib.records()?;
    let cat = Catalogue::load(lib).unwrap_or_default();
    let previous: Option<State> = if opts.restart {
        let _ = std::fs::remove_file(&state_path);
        None
    } else {
        read_json(&state_path).ok()
    };
    let mut st = match previous {
        Some(mut s) => {
            s.report.resumed = true;
            s.report.cancelled = false;
            s
        }
        None => {
            let chosen = choose(lib, &all, opts)?;
            State {
                started: clock::now_rfc3339(),
                report: Report {
                    started: clock::now_rfc3339(),
                    discs_total: all.len(),
                    discs_chosen: chosen.len(),
                    discs_skipped: all.len() - chosen.len(),
                    ..Report::default()
                },
                chosen,
            }
        }
    };
    let todo: Vec<String> = st
        .chosen
        .iter()
        .skip(st.report.discs_checked)
        .cloned()
        .collect();
    let n_chosen = st.chosen.len();
    for id in todo {
        let Some((folder, r)) = all.iter().find(|(_, r)| r.id == id) else {
            // Removed since the check started.
            st.report.discs_checked += 1;
            continue;
        };
        let disc_no = st.report.discs_checked + 1;
        let progress = &mut *hooks.progress;
        let mut tick = |done: u64, total: u64, file: &str| {
            progress(&Progress {
                disc: disc_no,
                discs: n_chosen,
                id: id.clone(),
                done,
                total,
                file: file.to_owned(),
            })
        };
        match check_disc(lib, folder, r, &cat, opts, hooks.stop, &mut tick) {
            Some(d) => {
                if !opts.no_record {
                    record_check(folder, &d)?;
                }
                st.report.add(d);
                write_json(&state_path, &st)?;
            }
            None => {
                st.report.cancelled = true;
                write_json(&state_path, &st)?;
                return Ok(st.report);
            }
        }
    }
    st.report.finished = Some(clock::now_rfc3339());
    let _ = std::fs::remove_file(&state_path);
    Ok(st.report)
}

/// Whether an unfinished check is waiting to be continued.
pub fn unfinished(lib: &Library) -> Option<(usize, usize)> {
    let s: State = read_json(&lib.catalogue_dir().join(STATE_FILE)).ok()?;
    Some((s.report.discs_checked, s.chosen.len()))
}
