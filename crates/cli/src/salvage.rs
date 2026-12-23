// SPDX-License-Identifier: GPL-3.0-or-later
//! `disc salvage`: for every damaged file of a disc image, how much is still
//! usable (decoded rows, playable frames), a preview image and a shortened
//! partial copy; optionally a PhotoRec carving run over the whole image.
//!
//! Provenance: original code over `drivesalvage-discfs` (file listing and
//! damage map, see `disc files`) and `drivesalvage-salvage` (format analysis,
//! written from ITU-T T.81, JFIF 1.02, the W3C PNG specification, GIF89a and
//! the MPEG audio and systems standards; PhotoRec is only run as an external
//! program). The image and the mapfile are opened read-only, and only after
//! `stat` shows regular files. Nothing is written outside the output
//! directory; existing files are replaced only with `--force`.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::Serialize;

use drivesalvage_discfs::extract::sanitize;
use drivesalvage_discfs::{
    analyze_with, read_entry_data, BadRanges, DiscImage, EntryKind, Options, Source, Status, View,
};
use drivesalvage_image::stats::human_bytes;
use drivesalvage_salvage::photorec::{self, PhotorecOptions, PhotorecReport};
use drivesalvage_salvage::{analyze, Analysis, AnalyzeOptions, Span};

use crate::files::regular_input;
use crate::render::line;
use crate::{to_json, Done, TOOL, VERSION};

/// Default `--max-file-size`: larger files are not read into memory.
pub const DEFAULT_MAX_FILE_SIZE: u64 = 512 << 20;
/// Default `--photorec-timeout` in seconds.
pub const DEFAULT_PHOTOREC_TIMEOUT: u64 = 3600;

/// Usage of `disc salvage`.
pub const HELP: &str = "\
USAGE:
    drivesalvage disc salvage <IMAGE> --map MAPFILE -o <DIR> [--offset BYTES]
                       [--session-start LBA] [--view auto|udf|iso|hfs] [--all]
                       [--photorec | --no-photorec] [--photorec-timeout S]
                       [--max-file-size BYTES] [--force] [--json]
                       [--progress text|jsonl|none]

    For every damaged file of the disc image (holes from the mapfile), find out
    how much is usable: JPEG MCU rows (with resynchronisation at restart
    markers), PNG and GIF rows, MPEG audio frames, MPEG program stream packs.
    Writes DIR/previews/<path>.png (decoded rows, lost rows grey),
    DIR/partial/<path> (the file cut before the damage and made valid where
    cheap) and DIR/salvage-report.json. With PhotoRec installed (or with
    --photorec), also carves the whole image into DIR/photorec/.

    --all              also analyse intact image and media files (preview only)
    --photorec         require PhotoRec (fail if it is not installed)
    --no-photorec      do not run PhotoRec
    --photorec-timeout S
                       kill PhotoRec after S seconds (default 3600)
    --max-file-size B  skip files larger than B bytes (default 512 MiB)
    --force            use a non-empty DIR and replace files in it
    --progress P       text lines on stderr (default), jsonl on stdout, none
";

/// Whether to run PhotoRec.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PhotorecMode {
    /// When installed.
    #[default]
    Auto,
    /// Always; failing if it is not installed.
    Require,
    /// Never.
    Off,
}

/// Live progress output.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ProgressMode {
    /// Text lines on stderr.
    #[default]
    Text,
    /// JSON Lines on stdout.
    Jsonl,
    /// None.
    None,
}

/// What `disc salvage` does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SalvageOptions {
    /// The disc image (regular file).
    pub image: PathBuf,
    /// Its ddrescue mapfile.
    pub map: Option<PathBuf>,
    /// Output directory.
    pub out: PathBuf,
    /// Image position of disc sector 0.
    pub offset: u64,
    /// See [`drivesalvage_discfs::Options::session_start`].
    pub session_start: u64,
    /// Which listing.
    pub view: View,
    /// Also analyse intact files with a known extension.
    pub all: bool,
    /// PhotoRec.
    pub photorec: PhotorecMode,
    /// PhotoRec timeout (seconds).
    pub photorec_timeout: u64,
    /// Files larger than this are not analysed.
    pub max_file_size: u64,
    /// Use a non-empty output directory and replace files.
    pub force: bool,
}

impl SalvageOptions {
    /// Defaults for `image`, `map` and `out`.
    pub fn new(image: PathBuf, map: Option<PathBuf>, out: PathBuf) -> Self {
        SalvageOptions {
            image,
            map,
            out,
            offset: 0,
            session_start: 0,
            view: View::Auto,
            all: false,
            photorec: PhotorecMode::Auto,
            photorec_timeout: DEFAULT_PHOTOREC_TIMEOUT,
            max_file_size: DEFAULT_MAX_FILE_SIZE,
            force: false,
        }
    }
}

/// A progress event.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum Progress {
    /// The file system was read; `files` will be analysed.
    Listed {
        /// Files to analyse.
        files: u64,
    },
    /// Analysing file `index` (1-based) of `total`.
    File {
        /// 1-based.
        index: u64,
        /// Files to analyse.
        total: u64,
        /// Disc path.
        path: String,
        /// Size.
        bytes: u64,
    },
    /// PhotoRec is running.
    Photorec {
        /// Seconds since it started.
        elapsed_s: f64,
    },
}

/// One file analysed.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FileResult {
    /// Disc path.
    pub path: String,
    /// Size.
    pub size: u64,
    /// `damaged` or `intact`.
    pub status: &'static str,
    /// Unrescued bytes.
    pub bad_bytes: u64,
    /// Unrescued byte ranges of the file.
    pub bad_ranges: Vec<Span>,
    /// The analysis.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub analysis: Option<Analysis>,
    /// Where the preview was written.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    /// Where the partial copy was written.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partial: Option<String>,
    /// Why the file was not (fully) handled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The PhotoRec part.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PhotorecOutcome {
    /// `--no-photorec`.
    Off,
    /// Not on PATH (and not required).
    NotInstalled,
    /// Not run because the run was cancelled before.
    Skipped,
    /// Ran.
    Ran(PhotorecReport),
    /// Could not be run.
    Failed {
        /// Why.
        error: String,
    },
}

/// Everything `disc salvage` did.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SalvageReport {
    /// Output directory.
    pub output: String,
    /// The file system view the listing came from.
    pub listing: Option<Source>,
    /// Damaged files on the disc.
    pub damaged_files: u64,
    /// Files analysed.
    pub analysed: u64,
    /// Previews written.
    pub previews: u64,
    /// Partial copies written.
    pub partials: u64,
    /// Per file.
    pub files: Vec<FileResult>,
    /// PhotoRec.
    pub photorec: PhotorecOutcome,
    /// Stopped by Ctrl-C / cancel.
    pub cancelled: bool,
    /// Problems (also per file in `files`).
    pub errors: Vec<String>,
}

/// Where `p` points once created: itself if it exists, else its parent
/// resolved plus its name.
fn resolve(p: &Path) -> Option<PathBuf> {
    if let Ok(c) = fs::canonicalize(p) {
        return Some(c);
    }
    let parent = match p.parent() {
        Some(x) if !x.as_os_str().is_empty() => x,
        _ => Path::new("."),
    };
    Some(fs::canonicalize(parent).ok()?.join(p.file_name()?))
}

/// Create `base/comps...` as real directories (no symlinks followed).
fn ensure_dir(base: &Path, comps: &[String]) -> Result<PathBuf, String> {
    let mut p = base.to_path_buf();
    for c in comps {
        p.push(c);
        match fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Err(format!("{} exists and is not a directory", p.display())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&p).map_err(|e| format!("cannot create {}: {e}", p.display()))?
            }
            Err(e) => return Err(format!("cannot check {}: {e}", p.display())),
        }
    }
    Ok(p)
}

/// Write a new file (or, with `force`, replace a regular file).
fn write_file(p: &Path, data: &[u8], force: bool) -> Result<(), String> {
    let mut f = if force {
        if let Ok(m) = fs::symlink_metadata(p) {
            if !m.is_file() {
                return Err(format!(
                    "refusing to replace {}: it exists and is not a regular file",
                    p.display()
                ));
            }
        }
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(p)
    } else {
        OpenOptions::new().write(true).create_new(true).open(p)
    }
    .map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists {
            format!("{} already exists (use --force to replace it)", p.display())
        } else {
            format!("cannot create {}: {e}", p.display())
        }
    })?;
    if let Err(e) = f.write_all(data).and_then(|()| f.sync_all()) {
        drop(f);
        let _ = fs::remove_file(p);
        return Err(format!("cannot write {}: {e}", p.display()));
    }
    Ok(())
}

/// Sanitised output components for a disc path, unique within this run.
fn claim(used: &mut HashSet<Vec<String>>, comps: &[String], suffix: &str) -> Vec<String> {
    let mut base: Vec<String> = comps.iter().map(|c| sanitize(c)).collect();
    if base.is_empty() {
        base.push("_".into());
    }
    let last = base.len() - 1;
    let stem = base[last].clone();
    let mut n = 0;
    loop {
        base[last] = if n == 0 {
            format!("{stem}{suffix}")
        } else {
            format!("{stem}~{n}{suffix}")
        };
        if used.insert(base.clone()) {
            return base;
        }
        n += 1;
    }
}

fn check_output(o: &SalvageOptions) -> Result<(), String> {
    let target = resolve(&o.out);
    for (what, p) in [("image", Some(&o.image)), ("mapfile", o.map.as_ref())] {
        let Some(p) = p else { continue };
        if target.is_some() && fs::canonicalize(p).ok() == target {
            return Err(format!(
                "refusing to write into {}: it is the {what}",
                o.out.display()
            ));
        }
    }
    match fs::symlink_metadata(&o.out) {
        Ok(m) if m.is_dir() => {
            let empty = fs::read_dir(&o.out)
                .map_err(|e| format!("cannot read {}: {e}", o.out.display()))?
                .next()
                .is_none();
            if !empty && !o.force {
                return Err(format!(
                    "output directory {} is not empty (use --force to write into it)",
                    o.out.display()
                ));
            }
            Ok(())
        }
        Ok(_) => Err(format!("{} exists and is not a directory", o.out.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir_all(&o.out)
            .map_err(|e| format!("cannot create {}: {e}", o.out.display())),
        Err(e) => Err(format!("cannot check {}: {e}", o.out.display())),
    }
}

/// Run the salvage analysis (the library entry point for the desktop app).
pub fn salvage(
    o: &SalvageOptions,
    progress: &mut dyn FnMut(Progress),
    cancel: &AtomicBool,
) -> Result<SalvageReport, String> {
    regular_input("image", &o.image)?;
    if let Some(m) = &o.map {
        regular_input("mapfile", m)?;
    }
    let pr_program = match o.photorec {
        PhotorecMode::Require => Some(
            photorec::find()
                .ok_or("--photorec: photorec is not installed (package testdisk) or not on PATH")?,
        ),
        PhotorecMode::Auto => photorec::find(),
        PhotorecMode::Off => None,
    };
    check_output(o)?;
    let f = File::open(&o.image)
        .map_err(|e| format!("cannot open image {}: {e}", o.image.display()))?;
    let bad = match &o.map {
        Some(m) => BadRanges::from_mapfile(&crate::map::load(m)?, o.offset),
        None => BadRanges::new(),
    };
    let mut img = DiscImage::new(f, o.offset, bad)
        .map_err(|e| format!("cannot read image {}: {e}", o.image.display()))?;
    let r = analyze_with(
        &mut img,
        Options {
            view: o.view,
            no_fill: false,
            session_start: o.session_start,
            ..Options::default()
        },
    );
    let mut rep = SalvageReport {
        output: o.out.display().to_string(),
        listing: r.listing,
        damaged_files: r.summary.damaged_files,
        analysed: 0,
        previews: 0,
        partials: 0,
        files: Vec::new(),
        photorec: PhotorecOutcome::Off,
        cancelled: false,
        errors: Vec::new(),
    };
    if r.listing.is_none() {
        rep.errors
            .push("no readable file system in the image; no files analysed".into());
    }
    let todo: Vec<_> = r
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::File)
        .filter(|e| match &e.status {
            Status::Damaged { .. } => true,
            Status::Intact => {
                o.all
                    && drivesalvage_salvage::known_extension(
                        e.components.last().map_or("", String::as_str),
                    )
            }
            Status::Unknown { .. } => false,
        })
        .collect();
    progress(Progress::Listed {
        files: todo.len() as u64,
    });
    let mut used_partial = HashSet::new();
    let mut used_preview = HashSet::new();
    let aopts = AnalyzeOptions::default();
    for (i, e) in todo.iter().enumerate() {
        if cancel.load(Ordering::SeqCst) {
            rep.cancelled = true;
            break;
        }
        let size = e.size.unwrap_or(0);
        progress(Progress::File {
            index: i as u64 + 1,
            total: todo.len() as u64,
            path: e.path.clone(),
            bytes: size,
        });
        let (status, holes) = match &e.status {
            Status::Damaged {
                bad_byte_ranges, ..
            } => (
                "damaged",
                bad_byte_ranges
                    .iter()
                    .map(|b| Span::new(b.start, b.end))
                    .collect::<Vec<_>>(),
            ),
            _ => ("intact", Vec::new()),
        };
        let mut fr = FileResult {
            path: e.path.clone(),
            size,
            status,
            bad_bytes: holes.iter().map(|s| s.end - s.start).sum(),
            bad_ranges: holes.clone(),
            analysis: None,
            preview: None,
            partial: None,
            error: None,
        };
        if size > o.max_file_size {
            fr.error = Some(format!(
                "not analysed: {size} bytes is more than --max-file-size {}",
                o.max_file_size
            ));
            rep.files.push(fr);
            continue;
        }
        let data = match read_entry_data(&mut img, e, o.max_file_size) {
            Ok(d) => d,
            Err(err) => {
                fr.error = Some(err.clone());
                rep.errors.push(err);
                rep.files.push(fr);
                continue;
            }
        };
        let name = e.components.last().map_or("", String::as_str);
        let s = analyze(name, &data, &holes, &aopts);
        drop(data);
        rep.analysed += 1;
        let mut errs = Vec::new();
        // `previews` or `partial`, then the file's directories.
        let dirs = |top: &str, comps: &[String]| {
            let mut v = vec![top.to_string()];
            v.extend_from_slice(&comps[..comps.len() - 1]);
            v
        };
        if let Some(pv) = &s.preview {
            let comps = claim(&mut used_preview, &e.components, ".png");
            let res = ensure_dir(&o.out, &dirs("previews", &comps)).and_then(|d| {
                let p = d.join(&comps[comps.len() - 1]);
                write_file(&p, pv, o.force).map(|()| p)
            });
            match res {
                Ok(p) => {
                    fr.preview = Some(p.display().to_string());
                    rep.previews += 1;
                }
                Err(err) => errs.push(err),
            }
        }
        if let Some(part) = &s.partial {
            let comps = claim(&mut used_partial, &e.components, "");
            let res = ensure_dir(&o.out, &dirs("partial", &comps)).and_then(|d| {
                let p = d.join(&comps[comps.len() - 1]);
                write_file(&p, part, o.force).map(|()| p)
            });
            match res {
                Ok(p) => {
                    fr.partial = Some(p.display().to_string());
                    rep.partials += 1;
                }
                Err(err) => errs.push(err),
            }
        }
        if !errs.is_empty() {
            let joined = errs.join("; ");
            rep.errors.push(format!("{}: {joined}", e.path));
            fr.error = Some(joined);
        }
        fr.analysis = Some(s.analysis);
        rep.files.push(fr);
    }
    rep.photorec = if rep.cancelled {
        PhotorecOutcome::Skipped
    } else {
        match (o.photorec, pr_program) {
            (PhotorecMode::Off, _) => PhotorecOutcome::Off,
            (_, None) => PhotorecOutcome::NotInstalled,
            (_, Some(program)) => {
                let po = PhotorecOptions {
                    program,
                    image: o.image.clone(),
                    dir: o.out.join("photorec"),
                    timeout: Duration::from_secs(o.photorec_timeout.max(1)),
                };
                match photorec::run(&po, cancel, &mut |s| {
                    progress(Progress::Photorec { elapsed_s: s })
                }) {
                    Ok(p) => {
                        if p.cancelled {
                            rep.cancelled = true;
                        }
                        if p.timed_out {
                            rep.errors.push(format!(
                                "PhotoRec was stopped after the {} s timeout; its results are partial",
                                o.photorec_timeout
                            ));
                        }
                        PhotorecOutcome::Ran(p)
                    }
                    Err(error) => {
                        rep.errors.push(format!("PhotoRec: {error}"));
                        PhotorecOutcome::Failed { error }
                    }
                }
            }
        }
    };
    Ok(rep)
}

#[derive(Serialize)]
struct Envelope<'a> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    image: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    mapfile: Option<String>,
    offset: u64,
    report: &'a SalvageReport,
}

fn usage(msg: impl Into<String>) -> Done {
    Done {
        out: String::new(),
        err: format!("{}\n\n{HELP}", msg.into()),
        code: 2,
    }
}

/// Parse the words after `disc salvage`. `Ok(None)`: help.
pub fn parse(args: &[String]) -> Result<Option<(SalvageOptions, bool, ProgressMode)>, String> {
    let mut o = SalvageOptions::new(PathBuf::new(), None, PathBuf::new());
    let (mut json, mut mode) = (false, ProgressMode::Text);
    let mut image = None;
    let mut out = None;
    let mut only_positional = false;
    let mut it = args.iter().map(String::as_str);
    let mut pr_set = None;
    while let Some(w) = it.next() {
        if only_positional || !w.starts_with('-') || w == "-" {
            if image.replace(PathBuf::from(w)).is_some() {
                return Err("disc salvage: only one <IMAGE> may be given".into());
            }
            continue;
        }
        let (flag, inline) = match w.split_once('=') {
            Some((f, v)) if w.starts_with("--") => (f, Some(v)),
            _ => (w, None),
        };
        let mut value = |name: &str| -> Result<String, String> {
            match inline {
                Some(v) => Ok(v.to_string()),
                None => it
                    .next()
                    .map(str::to_string)
                    .ok_or_else(|| format!("{name} needs a value")),
            }
        };
        let switch = |name: &str| -> Result<bool, String> {
            match inline {
                Some(_) => Err(format!("{name} takes no value")),
                None => Ok(true),
            }
        };
        let u64v = |name: &str, v: String| crate::args::parse_u64(name, &v);
        match flag {
            "--" => only_positional = true,
            "-h" | "--help" => return Ok(None),
            "--json" => json = switch("--json")?,
            "--map" => o.map = Some(PathBuf::from(value("--map")?)),
            "-o" | "--output" => out = Some(PathBuf::from(value("-o")?)),
            "--offset" => o.offset = u64v("--offset", value("--offset")?)?,
            "--session-start" => {
                o.session_start = u64v("--session-start", value("--session-start")?)?
            }
            "--view" => {
                o.view = match value("--view")?.as_str() {
                    "auto" => View::Auto,
                    "udf" => View::Udf,
                    "iso" => View::Iso,
                    "hfs" => View::Hfs,
                    v => {
                        return Err(format!(
                            "unknown --view '{v}' (expected auto, udf, iso or hfs)"
                        ))
                    }
                }
            }
            "--all" => o.all = switch("--all")?,
            "--photorec" | "--no-photorec" => {
                switch(flag)?;
                let m = if flag == "--photorec" {
                    PhotorecMode::Require
                } else {
                    PhotorecMode::Off
                };
                if pr_set.replace(m).is_some_and(|p| p != m) {
                    return Err("--photorec and --no-photorec exclude each other".into());
                }
                o.photorec = m;
            }
            "--photorec-timeout" => {
                o.photorec_timeout = u64v("--photorec-timeout", value("--photorec-timeout")?)?;
                if o.photorec_timeout == 0 {
                    return Err("--photorec-timeout must be at least 1 second".into());
                }
            }
            "--max-file-size" => {
                o.max_file_size = u64v("--max-file-size", value("--max-file-size")?)?
            }
            "--force" => o.force = switch("--force")?,
            "--progress" => {
                mode = match value("--progress")?.as_str() {
                    "text" => ProgressMode::Text,
                    "jsonl" => ProgressMode::Jsonl,
                    "none" => ProgressMode::None,
                    v => {
                        return Err(format!(
                            "unknown --progress '{v}' (expected text, jsonl or none)"
                        ))
                    }
                }
            }
            f => return Err(format!("disc salvage: unknown option '{f}'")),
        }
    }
    o.image = image.ok_or("disc salvage: missing <IMAGE>")?;
    o.out = out.ok_or("disc salvage: missing -o <DIR>")?;
    Ok(Some((o, json, mode)))
}

/// The human summary.
fn render(o: &SalvageOptions, r: &SalvageReport) -> String {
    let mut s = String::new();
    line(&mut s, "Image", o.image.display());
    line(
        &mut s,
        "Mapfile",
        o.map
            .as_ref()
            .map_or("none (every sector is assumed rescued)".into(), |m| {
                m.display().to_string()
            }),
    );
    line(
        &mut s,
        "Listing from",
        r.listing.map_or("nothing readable", Source::name),
    );
    line(&mut s, "Output", &r.output);
    let _ = writeln!(
        s,
        "\n{} damaged file(s); {} analysed, {} preview(s), {} partial cop(ies)\n",
        r.damaged_files, r.analysed, r.previews, r.partials
    );
    for f in &r.files {
        let _ = writeln!(
            s,
            "{} {} ({})",
            f.status.to_uppercase(),
            f.path,
            human_bytes(f.size)
        );
        if let Some(a) = &f.analysis {
            let first = a
                .first_damaged_offset
                .map_or(String::new(), |b| format!(", first damaged byte {b}"));
            let _ = writeln!(s, "    {}{first}", a.summary);
            for n in &a.notes {
                let _ = writeln!(s, "    note: {n}");
            }
        }
        if let Some(p) = &f.preview {
            let _ = writeln!(s, "    preview: {p}");
        }
        if let Some(p) = &f.partial {
            let how = f
                .analysis
                .as_ref()
                .and_then(|a| a.partial.as_ref())
                .map_or(String::new(), |x| {
                    format!(" ({} bytes: {})", x.bytes, x.method)
                });
            let _ = writeln!(s, "    partial: {p}{how}");
        }
        if let Some(e) = &f.error {
            let _ = writeln!(s, "    error: {e}");
        }
    }
    s.push('\n');
    let pr = match &r.photorec {
        PhotorecOutcome::Off => "not run (--no-photorec)".to_string(),
        PhotorecOutcome::NotInstalled => {
            "not installed (install testdisk to carve the whole image too)".to_string()
        }
        PhotorecOutcome::Skipped => "not run (cancelled)".to_string(),
        PhotorecOutcome::Failed { error } => format!("failed: {error}"),
        PhotorecOutcome::Ran(p) => {
            let exts: Vec<String> = p
                .by_extension
                .iter()
                .take(8)
                .map(|e| format!("{} {}", e.files, e.extension))
                .collect();
            format!(
                "{} file(s), {} carved into {}{}{}",
                p.files,
                human_bytes(p.bytes),
                p.directory,
                if exts.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", exts.join(", "))
                },
                if p.timed_out {
                    "; stopped at the timeout"
                } else if p.cancelled {
                    "; cancelled"
                } else {
                    ""
                }
            )
        }
    };
    line(&mut s, "PhotoRec", pr);
    line(
        &mut s,
        "Report",
        Path::new(&r.output).join("salvage-report.json").display(),
    );
    if r.cancelled {
        s.push_str("Cancelled: the report covers the files handled so far.\n");
    }
    for e in &r.errors {
        let _ = writeln!(s, "error: {e}");
    }
    s
}

/// Run with live progress on `live` (stdout for jsonl, stderr for text).
pub fn run_with(
    o: &SalvageOptions,
    json: bool,
    mode: ProgressMode,
    cancel: &AtomicBool,
    live: &mut dyn Write,
) -> Done {
    let mut on = |p: Progress| {
        let _ = match mode {
            ProgressMode::Jsonl => writeln!(
                live,
                "{}",
                serde_json::json!({"type": "progress", "progress": p})
            ),
            ProgressMode::Text => match &p {
                Progress::Listed { files } => writeln!(live, "salvage: {files} file(s) to analyse"),
                Progress::File {
                    index,
                    total,
                    path,
                    bytes,
                } => writeln!(
                    live,
                    "salvage: [{index}/{total}] {path} ({})",
                    human_bytes(*bytes)
                ),
                Progress::Photorec { elapsed_s } => {
                    if (*elapsed_s as u64).is_multiple_of(10) {
                        writeln!(live, "salvage: PhotoRec running, {elapsed_s:.0} s")
                    } else {
                        Ok(())
                    }
                }
            },
            ProgressMode::None => Ok(()),
        };
        let _ = live.flush();
    };
    let r = match salvage(o, &mut on, cancel) {
        Ok(r) => r,
        Err(e) => {
            if mode == ProgressMode::Jsonl {
                return Done {
                    out: serde_json::json!({"type": "result", "tool": TOOL, "version": VERSION,
                        "command": "disc salvage", "error": e})
                    .to_string(),
                    err: String::new(),
                    code: 1,
                };
            }
            return Done::fail(e);
        }
    };
    let env = Envelope {
        tool: TOOL,
        version: VERSION,
        command: "disc salvage",
        image: o.image.display().to_string(),
        mapfile: o.map.as_ref().map(|m| m.display().to_string()),
        offset: o.offset,
        report: &r,
    };
    let mut code = if r.errors.is_empty() && !r.cancelled {
        0
    } else {
        1
    };
    let mut err = String::new();
    let report_path = o.out.join("salvage-report.json");
    if let Err(e) = write_file(&report_path, (to_json(&env) + "\n").as_bytes(), o.force) {
        err = format!("cannot write the report: {e}");
        code = 1;
    }
    let out = match mode {
        ProgressMode::Jsonl => {
            let mut v = serde_json::to_value(&env).unwrap_or_default();
            v["type"] = "result".into();
            v.to_string()
        }
        _ if json => to_json(&env),
        _ => render(o, &r),
    };
    Done { out, err, code }
}

/// `disc salvage ...`: `args` are the words after `salvage`.
pub fn run(args: &[String]) -> Done {
    let (o, json, mode) = match parse(args) {
        Ok(Some(x)) => x,
        Ok(None) => return Done::ok(HELP.to_string()),
        Err(e) => return usage(e),
    };
    // Ctrl-C / SIGTERM / SIGHUP set the stop flag (as for `image`); the
    // current file finishes, PhotoRec is killed, and the report is written.
    let stop = match drivesalvage_image::signal::install() {
        Ok(s) => s,
        Err(e) => return Done::fail(format!("cannot install the signal handlers: {e}")),
    };
    if mode == ProgressMode::Jsonl {
        run_with(&o, json, mode, stop, &mut io::stdout())
    } else {
        run_with(&o, json, mode, stop, &mut io::stderr())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;
    use drivesalvage_discfs::testkit::{build, noise, Spec, TestFile};
    use drivesalvage_discfs::SECTOR;
    use drivesalvage_salvage::testkit::{jpeg_encode, png_encode, JpegSpec};

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    fn picture(w: usize, h: usize) -> Vec<u8> {
        let mut v = Vec::new();
        for y in 0..h {
            for x in 0..w {
                let n = ((x * 7919 + y * 104_729) % 251) as u8;
                v.extend_from_slice(&[(x * 2) as u8 ^ (n & 0x1F), (y * 2) as u8, n]);
            }
        }
        v
    }

    #[test]
    fn parses_arguments() {
        let (o, json, mode) = parse(&s(&[
            "x.iso",
            "--map=x.map",
            "-o",
            "out",
            "--all",
            "--no-photorec",
            "--max-file-size",
            "0x1000",
            "--progress",
            "jsonl",
            "--json",
            "--view",
            "hfs",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(o.image, PathBuf::from("x.iso"));
        assert_eq!(o.map, Some(PathBuf::from("x.map")));
        assert_eq!(o.out, PathBuf::from("out"));
        assert!(o.all && json);
        assert_eq!(o.photorec, PhotorecMode::Off);
        assert_eq!(o.max_file_size, 0x1000);
        assert_eq!(o.view, View::Hfs);
        assert_eq!(mode, ProgressMode::Jsonl);
        assert_eq!(parse(&s(&["--help"])), Ok(None));
        for (bad, msg) in [
            (vec![], "missing <IMAGE>"),
            (vec!["a"], "missing -o"),
            (vec!["a", "b", "-o", "c"], "only one"),
            (
                vec!["a", "-o", "c", "--photorec", "--no-photorec"],
                "exclude",
            ),
            (vec!["a", "-o", "c", "--photorec-timeout", "0"], "at least"),
            (
                vec!["a", "-o", "c", "--progress", "x"],
                "unknown --progress",
            ),
            (vec!["a", "-o", "c", "--bogus"], "unknown option"),
            (vec!["a", "-o", "c", "--all=1"], "takes no value"),
        ] {
            let e = parse(&s(&bad)).unwrap_err();
            assert!(e.contains(msg), "{bad:?}: {e}");
        }
        assert_eq!(run(&s(&["a"])).code, 2);
        assert_eq!(run(&s(&["--help"])).code, 0);
    }

    #[test]
    fn salvages_a_damaged_jpeg_and_png_from_a_disc() {
        let t = TempDir::new("salvage");
        let (w, h) = (256, 192);
        let jpg = jpeg_encode(w, h, &picture(w, h), &JpegSpec::color420());
        let raw: Vec<u8> = noise(7, 64 * 64 * 3);
        let png = png_encode(64, 64, 8, 2, &raw, None, 4096);
        let b = build(&Spec {
            files: vec![
                TestFile::new("DCIM/photo.jpg", jpg.clone()),
                TestFile::new("DCIM/pic.png", png.clone()),
                TestFile::new("other.bin", noise(3, 5000)),
            ],
            joliet: true,
            ..Spec::default()
        });
        let iso = t.join("disc.iso");
        std::fs::write(&iso, &b.image).unwrap();
        // One bad sector in the JPEG (its last but one) and one in the PNG (2nd).
        let jbad = jpg.len() as u64 / SECTOR - 1;
        let js = b.data["/DCIM/photo.jpg"][0].0 + jbad;
        let ps = b.data["/DCIM/pic.png"][0].0 + 1;
        assert!(jpg.len() as u64 > 3 * SECTOR && png.len() as u64 > 2 * SECTOR);
        let size = b.image.len() as u64;
        let mut bad = [js, ps];
        bad.sort_unstable();
        let mut map = String::from("0 + 1\n");
        let mut pos = 0;
        for s in bad {
            let _ = writeln!(map, "{pos:#x} {:#x} +", s * SECTOR - pos);
            let _ = writeln!(map, "{:#x} {SECTOR:#x} -", s * SECTOR);
            pos = (s + 1) * SECTOR;
        }
        let _ = writeln!(map, "{pos:#x} {:#x} +", size - pos);
        let mapf = t.join("disc.map");
        std::fs::write(&mapf, map).unwrap();
        let out = t.join("out");
        let p = |x: &Path| x.to_str().unwrap().to_string();
        let args = vec![
            p(&iso),
            "--map".into(),
            p(&mapf),
            "-o".into(),
            p(&out),
            "--no-photorec".into(),
            "--progress".into(),
            "none".into(),
        ];
        let d = run(&args);
        assert_eq!(d.code, 0, "{}{}", d.out, d.err);
        assert!(d.out.contains("2 damaged file(s); 2 analysed"), "{}", d.out);
        assert!(d.out.contains("baseline JPEG 256x192"), "{}", d.out);
        // JPEG: rows before the bad sector decode.
        let rep: serde_json::Value =
            serde_json::from_slice(&std::fs::read(out.join("salvage-report.json")).unwrap())
                .unwrap();
        assert_eq!(rep["command"], "disc salvage");
        let files = rep["report"]["files"].as_array().unwrap();
        let j = files
            .iter()
            .find(|f| f["path"] == "/DCIM/photo.jpg")
            .unwrap();
        assert_eq!(j["analysis"]["format"], "jpeg");
        assert_eq!(j["analysis"]["first_damaged_offset"], jbad * SECTOR);
        let u = &j["analysis"]["usable"];
        assert_eq!(u["total"], 12);
        let before = u["before_damage"].as_u64().unwrap();
        assert!((1..12).contains(&before), "{u}");
        assert!(out.join("previews/DCIM/photo.jpg.png").is_file());
        let part = std::fs::read(out.join("partial/DCIM/photo.jpg")).unwrap();
        assert!(part.len() as u64 <= jbad * SECTOR + 4 && part.ends_with(&[0xFF, 0xD9]));
        // PNG: rows before byte 2048 decode; the partial is a valid PNG.
        let pj = files.iter().find(|f| f["path"] == "/DCIM/pic.png").unwrap();
        assert_eq!(pj["analysis"]["format"], "png");
        let pp = std::fs::read(out.join("partial/DCIM/pic.png")).unwrap();
        let (pw, ph, px) = drivesalvage_salvage::png::decode_full(&pp).unwrap();
        assert_eq!(pw, 64);
        assert_eq!(
            u64::from(ph),
            pj["analysis"]["usable"]["decoded"].as_u64().unwrap()
        );
        assert_eq!(px, raw[..px.len()]);
        assert!(!files.iter().any(|f| f["path"] == "/other.bin"));

        // Again: the directory is not empty.
        let d = run(&args);
        assert_eq!(d.code, 1);
        assert!(d.err.contains("not empty"), "{}", d.err);
        // --force replaces; --json; --all adds nothing intact with a known
        // extension here (both pictures are damaged).
        let mut a2 = args.clone();
        a2.extend(["--force".into(), "--json".into(), "--all".into()]);
        let d = run(&a2);
        assert_eq!(d.code, 0, "{}", d.err);
        let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(v["tool"], "drivesalvage");
        assert_eq!(v["report"]["analysed"], 2);
        assert_eq!(v["report"]["photorec"]["status"], "off");
        // Refuses to write into the image.
        let mut a3 = args.clone();
        a3[4] = p(&iso);
        let d = run(&a3);
        assert_eq!(d.code, 1);
        assert!(d.err.contains("it is the image"), "{}", d.err);
        assert_eq!(std::fs::read(&iso).unwrap(), b.image);
    }

    #[test]
    fn jsonl_progress_and_cancel() {
        let t = TempDir::new("salvage-jsonl");
        let jpg = jpeg_encode(32, 32, &picture(32, 32), &JpegSpec::grey());
        let b = build(&Spec {
            files: vec![
                TestFile::new("a.jpg", jpg.clone()),
                TestFile::new("b.jpg", jpg),
            ],
            joliet: true,
            ..Spec::default()
        });
        let iso = t.join("d.iso");
        std::fs::write(&iso, &b.image).unwrap();
        let mut o = SalvageOptions::new(iso.clone(), None, t.join("o1"));
        o.all = true;
        o.photorec = PhotorecMode::Off;
        let mut live = Vec::new();
        let d = run_with(
            &o,
            false,
            ProgressMode::Jsonl,
            &AtomicBool::new(false),
            &mut live,
        );
        assert_eq!(d.code, 0, "{}{}", d.out, d.err);
        let lines: Vec<serde_json::Value> = String::from_utf8(live)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[0]["progress"]["stage"], "listed");
        assert_eq!(lines[0]["progress"]["files"], 2);
        assert_eq!(lines[2]["progress"]["index"], 2);
        let r: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(r["type"], "result");
        assert_eq!(r["report"]["previews"], 2);
        assert!(t.join("o1/previews/a.jpg.png").is_file());
        // Cancelled before the first file: nothing analysed, exit 1.
        let mut o2 = o.clone();
        o2.out = t.join("o2");
        let d = run_with(
            &o2,
            true,
            ProgressMode::None,
            &AtomicBool::new(true),
            &mut io::sink(),
        );
        assert_eq!(d.code, 1);
        let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(v["report"]["cancelled"], true);
        assert_eq!(v["report"]["analysed"], 0);
    }

    #[test]
    fn output_names_are_sanitised_and_unique() {
        let mut used = HashSet::new();
        let a = claim(&mut used, &s(&["..", "x.jpg"]), ".png");
        assert_eq!(a, s(&["_..", "x.jpg.png"]));
        let b = claim(&mut used, &s(&["..", "x.jpg"]), ".png");
        assert_eq!(b, s(&["_..", "x.jpg~1.png"]));
        let t = TempDir::new("salvage-dirs");
        std::os::unix::fs::symlink("/tmp", t.join("link")).unwrap();
        assert!(ensure_dir(t.path(), &s(&["link", "x"])).is_err());
        assert!(ensure_dir(t.path(), &s(&["a", "b"])).unwrap().is_dir());
    }
}
