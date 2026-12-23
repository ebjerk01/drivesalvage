// SPDX-License-Identifier: GPL-3.0-or-later
//! `salvage <FILE>`: repair one damaged or cut-off media file (MP4 / MOV,
//! WAV, AIFF, MPEG-TS, AVI; photos and MPEG audio too): what survives, and
//! a repaired copy that players open, optionally rebuilt with the help of a
//! healthy reference recording; the copy is checked by decoding it with
//! FFmpeg when that is installed.
//!
//! Provenance: original code over `drivesalvage-salvage` (format analysis
//! and repair, written from the public specifications it cites) and the GNU
//! ddrescue mapfile reader of `drivesalvage-image`. FFmpeg (`ffmpeg`,
//! `ffprobe`) is only run as an external program on the output. The input,
//! the reference and the mapfile are opened read-only after `stat` shows
//! regular files; the output is created new (replaced only with `--force`).

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;

use drivesalvage_image::mapfile::{BlockStatus, Mapfile};
use drivesalvage_salvage::source::{FileAt, ReadAt};
use drivesalvage_salvage::{repair, Analysis, Format, RepairOptions, Span};

use crate::files::regular_input;
use crate::render::line;
use crate::{to_json, Done, TOOL, VERSION};

/// Usage of `salvage`.
pub const HELP: &str = "\
USAGE:
    drivesalvage salvage <FILE> -o <OUT> [--map MAPFILE] [--reference GOOD]
                       [--no-verify | --verify] [--verify-timeout S]
                       [--max-file-size BYTES] [--force] [--json]
                       [--progress text|jsonl|none]
    drivesalvage salvage <FILE> --check [--map MAPFILE] [--reference GOOD] [--json]

    Repair one damaged or cut-off media file and write a copy that players
    open. The format comes from the file's contents (the name only helps
    when the start is damaged):

      MP4, MOV, M4V, M4A, 3GP  every video and audio sample checked; which
                       keyframes survive and the playable time ranges. The
                       copy keeps the samples that decode, with new sample
                       tables. A file without its moov box (the recording
                       was cut off: dead battery, pulled card) is rebuilt
                       from its media data with --reference, a healthy
                       recording from the same camera and settings.
                       Fragmented files: every complete fragment.
      WAV, AIFF        header sizes of cut-off recordings fixed; holes
                       become silence.
      TS, MTS, M2TS    packet resync, continuity and PCR checks; the copy
                       keeps the intact packets.
      AVI              chunks walked, a new index; lost frames become drop
                       frames.
      JPEG, PNG, GIF, MP3, MPEG-PS  as `disc salvage` (OUT.png preview).

    --map MAPFILE      ddrescue mapfile of FILE (positions within FILE): blocks
                       not marked '+' are holes (their bytes read as zeros)
    --reference GOOD   healthy file from the same device (MP4/MOV moov
                       rebuild; WAV/AIFF with a damaged header)
    --check            report only, write nothing
    --verify           require FFmpeg and decode the copy (default: decode
                       when ffmpeg is installed)
    --no-verify        do not decode the copy
    --verify-timeout S stop decoding after S seconds (default 900)
    --max-file-size B  photos and MPEG audio larger than B are not read into
                       memory (default 512 MiB; media containers have no limit)
    --force            replace OUT if it exists
    --progress P       text lines on stderr (default), jsonl on stdout, none

    Exit status: 0 repaired (or intact), 1 nothing could be recovered or an
    error, 2 usage error.
";

/// Whether to decode the copy with FFmpeg.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyMode {
    /// When `ffmpeg` is on PATH.
    #[default]
    Auto,
    /// Always (fail if FFmpeg is missing).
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

/// What `salvage` does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileOptions {
    /// The damaged file.
    pub file: PathBuf,
    /// Its mapfile (positions within the file).
    pub map: Option<PathBuf>,
    /// A healthy file from the same device.
    pub reference: Option<PathBuf>,
    /// The repaired copy (`None`: report only).
    pub out: Option<PathBuf>,
    /// Decode the copy.
    pub verify: VerifyMode,
    /// Seconds before decoding is stopped.
    pub verify_timeout: u64,
    /// Image files larger than this are not read into memory.
    pub max_file_size: u64,
    /// Replace `out`.
    pub force: bool,
}

impl FileOptions {
    /// Defaults for `file` and `out`.
    pub fn new(file: PathBuf, out: Option<PathBuf>) -> Self {
        FileOptions {
            file,
            map: None,
            reference: None,
            out,
            verify: VerifyMode::Auto,
            verify_timeout: 900,
            max_file_size: crate::salvage::DEFAULT_MAX_FILE_SIZE,
            force: false,
        }
    }
}

/// A progress event.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum Progress {
    /// Reading the file's structure.
    Analysing {
        /// File size.
        bytes: u64,
    },
    /// Writing the copy.
    Writing {
        /// Bytes written.
        done: u64,
        /// Bytes to write.
        total: u64,
    },
    /// FFmpeg is decoding the copy.
    Verifying {
        /// Seconds since it started.
        elapsed_s: f64,
    },
}

/// The FFmpeg check of the copy.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Verify {
    /// Not run.
    NotRun {
        /// Why.
        reason: String,
    },
    /// FFmpeg decoded every stream without an error message.
    Clean {
        /// Duration FFprobe reports.
        #[serde(skip_serializing_if = "Option::is_none")]
        duration_s: Option<f64>,
    },
    /// FFmpeg reported errors.
    Errors {
        /// Error lines (at most 20).
        lines: Vec<String>,
        /// Lines in all.
        count: u64,
    },
    /// Stopped after the timeout.
    TimedOut {
        /// Seconds.
        after_s: u64,
    },
}

/// The result of `salvage`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FileReport {
    /// The input.
    pub file: String,
    /// Its mapfile.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mapfile: Option<String>,
    /// The reference.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// Unrescued byte ranges from the mapfile.
    pub bad_ranges: Vec<Span>,
    /// The analysis.
    pub analysis: Analysis,
    /// The repaired copy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// Its size.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_bytes: Option<u64>,
    /// The preview (images).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    /// The decode check of the copy.
    pub verify: Verify,
    /// `repaired`, `intact`, `report_only` or `nothing_recovered`.
    pub result: &'static str,
}

fn holes_from_map(p: &Path) -> Result<Vec<Span>, String> {
    regular_input("mapfile", p)?;
    let m = Mapfile::load(p).map_err(|e| format!("mapfile {}: {e}", p.display()))?;
    Ok(m.blocks
        .iter()
        .filter(|b| b.status != BlockStatus::Finished)
        .map(|b| Span::new(b.pos, b.end()))
        .collect())
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

fn create(p: &Path, force: bool) -> Result<File, String> {
    if force {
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
    })
}

struct Counting<'a, W: Write> {
    w: W,
    n: u64,
    total: u64,
    next: u64,
    progress: &'a mut dyn FnMut(Progress),
}

impl<W: Write> Write for Counting<'_, W> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let k = self.w.write(b)?;
        self.n += k as u64;
        if self.n >= self.next {
            self.next = self.n + (256 << 20);
            (self.progress)(Progress::Writing {
                done: self.n,
                total: self.total,
            });
        }
        Ok(k)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.w.flush()
    }
}

/// The program `name` on PATH.
pub fn find_program(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| fs::metadata(p).is_ok_and(|m| m.is_file()))
}

fn run_capture(
    mut cmd: Command,
    timeout: Duration,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(Progress),
) -> Result<Option<(bool, String)>, String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start FFmpeg: {e}"))?;
    let mut err = child.stderr.take();
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(e) = err.as_mut() {
            let _ = e.take(1 << 20).read_to_string(&mut s);
        }
        s
    });
    let start = Instant::now();
    let mut last = Instant::now();
    loop {
        if let Some(st) = child.try_wait().map_err(|e| e.to_string())? {
            let text = reader.join().unwrap_or_default();
            return Ok(Some((st.success(), text)));
        }
        if start.elapsed() > timeout || cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            return Ok(None);
        }
        if last.elapsed() > Duration::from_secs(5) {
            last = Instant::now();
            progress(Progress::Verifying {
                elapsed_s: start.elapsed().as_secs_f64().round(),
            });
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Decode `out` with FFmpeg (`ffmpeg -v error -i OUT -f null -`).
pub fn verify_file(
    out: &Path,
    timeout: Duration,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(Progress),
) -> Result<Verify, String> {
    let Some(ff) = find_program("ffmpeg") else {
        return Ok(Verify::NotRun {
            reason: "ffmpeg is not installed".into(),
        });
    };
    let mut c = Command::new(ff);
    c.args(["-nostdin", "-hide_banner", "-v", "error", "-i"])
        .arg(out)
        .args(["-f", "null", "-"]);
    let Some((ok, text)) = run_capture(c, timeout, cancel, progress)? else {
        return Ok(Verify::TimedOut {
            after_s: timeout.as_secs(),
        });
    };
    let lines: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    if ok && lines.is_empty() {
        let mut duration_s = None;
        if let Some(fp) = find_program("ffprobe") {
            let o = Command::new(fp)
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "format=duration",
                    "-of",
                    "csv=p=0",
                ])
                .arg(out)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output();
            if let Ok(o) = o {
                duration_s = String::from_utf8_lossy(&o.stdout)
                    .trim()
                    .parse::<f64>()
                    .ok();
            }
        }
        return Ok(Verify::Clean { duration_s });
    }
    Ok(Verify::Errors {
        count: lines.len().max(1) as u64,
        lines: if lines.is_empty() {
            vec!["ffmpeg exited with an error".into()]
        } else {
            lines.into_iter().take(20).collect()
        },
    })
}

fn is_media(f: Format) -> bool {
    matches!(
        f,
        Format::Mp4
            | Format::Wav
            | Format::Aiff
            | Format::MpegTs
            | Format::Avi
            | Format::MpegAudio
            | Format::MpegPs
    )
}

/// Analyse and repair one file.
pub fn salvage_file(
    o: &FileOptions,
    progress: &mut dyn FnMut(Progress),
    cancel: &AtomicBool,
) -> Result<FileReport, String> {
    regular_input("file", &o.file)?;
    let bad = match &o.map {
        Some(m) => holes_from_map(m)?,
        None => Vec::new(),
    };
    if let Some(out) = &o.out {
        for (what, p) in [
            ("input", Some(&o.file)),
            ("reference", o.reference.as_ref()),
            ("mapfile", o.map.as_ref()),
        ] {
            if let Some(p) = p {
                if same_file(p, out) {
                    return Err(format!(
                        "refusing to write the copy over the {what} ({})",
                        p.display()
                    ));
                }
            }
        }
    }
    let f = File::open(&o.file).map_err(|e| format!("cannot open {}: {e}", o.file.display()))?;
    let src = FileAt::new(f).map_err(|e| format!("cannot read {}: {e}", o.file.display()))?;
    let rf = match &o.reference {
        Some(r) => {
            regular_input("reference", r)?;
            let f = File::open(r).map_err(|e| format!("cannot open {}: {e}", r.display()))?;
            Some(FileAt::new(f).map_err(|e| format!("cannot read {}: {e}", r.display()))?)
        }
        None => None,
    };
    progress(Progress::Analysing { bytes: src.size() });
    let name = o
        .file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let r = repair(
        &name,
        &src,
        &bad,
        &RepairOptions {
            reference: rf.as_ref().map(|x| x as &dyn ReadAt),
            output: o.out.is_some(),
            preview: o.out.is_some(),
            max_in_memory: o.max_file_size,
            cancel: Some(cancel),
        },
    )
    .map_err(|e| format!("{}: {e}", o.file.display()))?;
    let mut rep = FileReport {
        file: o.file.display().to_string(),
        mapfile: o.map.as_ref().map(|p| p.display().to_string()),
        reference: o.reference.as_ref().map(|p| p.display().to_string()),
        bad_ranges: bad,
        analysis: r.analysis,
        output: None,
        output_bytes: None,
        preview: None,
        verify: Verify::NotRun {
            reason: "no copy was written".into(),
        },
        result: "nothing_recovered",
    };
    let Some(out) = &o.out else {
        rep.result = "report_only";
        return Ok(rep);
    };
    let Some(plan) = r.output.filter(|p| !p.is_empty()) else {
        let intact = rep.analysis.damaged_bytes == 0
            && rep
                .analysis
                .usable
                .as_ref()
                .is_some_and(|u| u.decoded == u.total && u.total > 0);
        if intact {
            rep.result = "intact";
            rep.verify = Verify::NotRun {
                reason: "the file is intact; no copy needed".into(),
            };
        }
        return Ok(rep);
    };
    let total = plan.len();
    let file = create(out, o.force)?;
    let mut w = Counting {
        w: BufWriter::with_capacity(1 << 20, file),
        n: 0,
        total,
        next: 0,
        progress: &mut *progress,
    };
    let res = plan
        .write_to(&src, &mut w, Some(cancel))
        .and_then(|_| w.flush());
    let res = res.and_then(|()| w.w.get_ref().sync_all());
    drop(w);
    if let Err(e) = res {
        let _ = fs::remove_file(out);
        return Err(format!("cannot write {}: {e}", out.display()));
    }
    rep.output = Some(out.display().to_string());
    rep.output_bytes = Some(total);
    rep.result = "repaired";
    if let Some(png) = r.preview {
        let pp = out.with_extension("png");
        if !same_file(&pp, &o.file) {
            let mut f = create(&pp, o.force)?;
            f.write_all(&png)
                .map_err(|e| format!("cannot write {}: {e}", pp.display()))?;
            rep.preview = Some(pp.display().to_string());
        }
    }
    rep.verify = match (o.verify, is_media(rep.analysis.format)) {
        (VerifyMode::Off, _) => Verify::NotRun {
            reason: "--no-verify".into(),
        },
        (_, false) => Verify::NotRun {
            reason: "not a media file".into(),
        },
        (m, true) => {
            if m == VerifyMode::Require && find_program("ffmpeg").is_none() {
                return Err("--verify: ffmpeg is not installed (package ffmpeg)".into());
            }
            verify_file(out, Duration::from_secs(o.verify_timeout), cancel, progress)?
        }
    };
    Ok(rep)
}

fn usage(msg: impl Into<String>) -> Done {
    Done {
        out: String::new(),
        err: format!("{}\n\n{HELP}", msg.into()),
        code: 2,
    }
}

/// Parse the words after `salvage`. `Ok(None)`: help.
pub fn parse(args: &[String]) -> Result<Option<(FileOptions, bool, ProgressMode)>, String> {
    let mut o = FileOptions::new(PathBuf::new(), None);
    let (mut json, mut mode, mut check) = (false, ProgressMode::Text, false);
    let mut file = None;
    let mut only_positional = false;
    let mut verify_set = None;
    let mut it = args.iter().map(String::as_str);
    while let Some(w) = it.next() {
        if only_positional || !w.starts_with('-') || w == "-" {
            if file.replace(PathBuf::from(w)).is_some() {
                return Err("salvage: only one <FILE> may be given".into());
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
        match flag {
            "--" => only_positional = true,
            "-h" | "--help" => return Ok(None),
            "--json" => json = switch("--json")?,
            "--check" => check = switch("--check")?,
            "--map" => o.map = Some(PathBuf::from(value("--map")?)),
            "--reference" => o.reference = Some(PathBuf::from(value("--reference")?)),
            "-o" | "--output" => o.out = Some(PathBuf::from(value("-o")?)),
            "--verify" | "--no-verify" => {
                switch(flag)?;
                let m = if flag == "--verify" {
                    VerifyMode::Require
                } else {
                    VerifyMode::Off
                };
                if verify_set.replace(m).is_some_and(|p| p != m) {
                    return Err("--verify and --no-verify exclude each other".into());
                }
                o.verify = m;
            }
            "--verify-timeout" => {
                o.verify_timeout =
                    crate::args::parse_u64("--verify-timeout", &value("--verify-timeout")?)?;
                if o.verify_timeout == 0 {
                    return Err("--verify-timeout must be at least 1 second".into());
                }
            }
            "--max-file-size" => {
                o.max_file_size =
                    crate::args::parse_u64("--max-file-size", &value("--max-file-size")?)?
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
            f => return Err(format!("salvage: unknown option '{f}'")),
        }
    }
    o.file = file.ok_or("salvage: missing <FILE>")?;
    match (check, o.out.is_some()) {
        (true, true) => return Err("--check and -o exclude each other".into()),
        (false, false) => {
            return Err("salvage: missing -o <OUT> (or --check to only report)".into())
        }
        _ => {}
    }
    Ok(Some((o, json, mode)))
}

fn render(r: &FileReport) -> String {
    let a = &r.analysis;
    let mut s = String::new();
    line(&mut s, "File", &r.file);
    line(&mut s, "Format", a.format.name());
    if !r.bad_ranges.is_empty() {
        line(
            &mut s,
            "Not rescued",
            format!(
                "{} bytes in {} range(s)",
                a.damaged_bytes,
                r.bad_ranges.len()
            ),
        );
    }
    line(&mut s, "Summary", &a.summary);
    if let Some(sec) = a.seconds_before_damage {
        line(&mut s, "Before damage", format!("{sec:.2} s"));
    }
    if let drivesalvage_salvage::Details::Mp4(m) = &a.details {
        for t in &m.tracks {
            let ranges = t
                .playable_ranges
                .iter()
                .take(8)
                .map(|x| format!("{:.2}-{:.2}", x.start_s, x.end_s))
                .collect::<Vec<_>>()
                .join(", ");
            line(
                &mut s,
                &format!("Track {}", t.id),
                format!(
                    "{} {}: {} of {} samples playable, {} of {} keyframes intact; playable s: {}{}",
                    t.kind,
                    t.codec,
                    t.playable,
                    t.samples,
                    t.keyframes_intact,
                    t.keyframes,
                    if ranges.is_empty() {
                        "none".into()
                    } else {
                        ranges
                    },
                    if t.playable_ranges.len() > 8 {
                        ", ..."
                    } else {
                        ""
                    }
                ),
            );
        }
        if let Some(rc) = &m.recovered {
            for t in &rc.tracks {
                line(
                    &mut s,
                    &format!("Recovered {}", t.id),
                    format!(
                        "{} {} frames, {:.3} s to {:.3} s",
                        t.frames, t.kind, t.first_s, t.last_s
                    ),
                );
            }
            line(
                &mut s,
                "Recovered duration",
                format!("{:.3} s", rc.duration_s),
            );
        }
    }
    for n in &a.notes {
        line(&mut s, "Note", n);
    }
    match (&r.output, &a.partial) {
        (Some(o), Some(p)) => line(
            &mut s,
            "Repaired copy",
            format!("{o} ({} bytes): {}", p.bytes, p.method),
        ),
        (Some(o), None) => line(&mut s, "Repaired copy", o),
        _ => {}
    }
    if let Some(p) = &r.preview {
        line(&mut s, "Preview", p);
    }
    line(
        &mut s,
        "Decode check",
        match &r.verify {
            Verify::NotRun { reason } => format!("not run ({reason})"),
            Verify::Clean { duration_s } => match duration_s {
                Some(d) => format!("FFmpeg decoded it without errors ({d:.3} s)"),
                None => "FFmpeg decoded it without errors".into(),
            },
            Verify::Errors { lines, count } => format!(
                "FFmpeg reported {count} error line(s), first: {}",
                lines.first().map_or("", String::as_str)
            ),
            Verify::TimedOut { after_s } => format!("stopped after {after_s} s"),
        },
    );
    line(
        &mut s,
        "Result",
        match r.result {
            "repaired" => "repaired copy written",
            "intact" => "the file is intact; nothing to repair",
            "report_only" => "report only (--check)",
            _ => "nothing could be recovered",
        },
    );
    s
}

#[derive(Serialize)]
struct Envelope<'a> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    report: &'a FileReport,
}

/// Run with explicit progress and cancellation.
pub fn run_with(o: &FileOptions, json: bool, mode: ProgressMode, cancel: &AtomicBool) -> Done {
    let mut progress = |p: Progress| match mode {
        ProgressMode::None => {}
        ProgressMode::Jsonl => {
            if let Ok(s) = serde_json::to_string(&p) {
                println!("{s}");
            }
        }
        ProgressMode::Text => match &p {
            Progress::Analysing { bytes } => eprintln!("analysing {bytes} bytes"),
            Progress::Writing { done, total } => eprintln!("writing {done} of {total} bytes"),
            Progress::Verifying { elapsed_s } => {
                eprintln!("decoding the copy with FFmpeg ({elapsed_s} s)")
            }
        },
    };
    match salvage_file(o, &mut progress, cancel) {
        Err(e) => Done::fail(e),
        Ok(r) => {
            let code = match r.result {
                "repaired" | "intact" | "report_only" => 0,
                _ => 1,
            };
            let code =
                if matches!(r.verify, Verify::Errors { .. }) && o.verify == VerifyMode::Require {
                    1
                } else {
                    code
                };
            let out = if json {
                to_json(&Envelope {
                    tool: TOOL,
                    version: VERSION,
                    command: "salvage",
                    report: &r,
                })
            } else {
                render(&r)
            };
            Done {
                out,
                err: String::new(),
                code,
            }
        }
    }
}

/// `drivesalvage salvage ...`.
pub fn run(args: &[String]) -> Done {
    let (o, json, mode) = match parse(args) {
        Ok(Some(x)) => x,
        Ok(None) => return Done::ok(HELP.to_string()),
        Err(e) => return usage(e),
    };
    let stop = match drivesalvage_image::signal::install() {
        Ok(s) => s,
        Err(e) => return Done::fail(format!("cannot install the signal handlers: {e}")),
    };
    run_with(&o, json, mode, stop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivesalvage_salvage::testmedia::{mp4_synth, wav_pcm, Mp4Spec};

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ds-salvage-file-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parses() {
        let (o, json, _) = parse(&s(&[
            "a.mp4",
            "-o",
            "b.mp4",
            "--reference",
            "g.mp4",
            "--json",
            "--no-verify",
        ]))
        .unwrap()
        .unwrap();
        assert!(json);
        assert_eq!(o.reference.unwrap(), PathBuf::from("g.mp4"));
        assert_eq!(o.verify, VerifyMode::Off);
        assert!(parse(&s(&["a.mp4"])).is_err());
        assert!(parse(&s(&["a.mp4", "--check", "-o", "x"])).is_err());
        assert!(parse(&s(&["a.mp4", "--verify", "--no-verify", "-o", "x"])).is_err());
        assert!(parse(&s(&["--help"])).unwrap().is_none());
    }

    #[test]
    fn rebuilds_a_cut_off_recording_with_a_reference() {
        let d = tmp("rebuild");
        let good = mp4_synth(&Mp4Spec::camera());
        let mut spec = Mp4Spec::camera();
        spec.seed = 7;
        spec.frames = 60;
        let full = mp4_synth(&spec);
        // Cut inside the mdat: the moov at the end is gone.
        let cut = &full[..full.len() * 2 / 3];
        fs::write(d.join("good.mp4"), &good).unwrap();
        fs::write(d.join("cut.mp4"), cut).unwrap();
        let mut o = FileOptions::new(d.join("cut.mp4"), Some(d.join("out.mp4")));
        o.verify = VerifyMode::Off;
        let stop = AtomicBool::new(false);
        // Without a reference: nothing.
        let r = salvage_file(&o, &mut |_| {}, &stop).unwrap();
        assert_eq!(r.result, "nothing_recovered", "{}", r.analysis.summary);
        o.reference = Some(d.join("good.mp4"));
        let r = salvage_file(&o, &mut |_| {}, &stop).unwrap();
        assert_eq!(r.result, "repaired", "{}", r.analysis.summary);
        let again = fs::read(d.join("out.mp4")).unwrap();
        let o2 = FileOptions::new(d.join("out.mp4"), None);
        let r2 = salvage_file(&o2, &mut |_| {}, &stop).unwrap();
        assert_eq!(r2.analysis.format, Format::Mp4);
        let u = r2.analysis.usable.clone().unwrap();
        assert!(
            u.total >= 35 && u.decoded == u.total,
            "{}",
            r2.analysis.summary
        );
        assert!(!again.is_empty());
        // The output is not replaced without --force.
        assert!(salvage_file(&o, &mut |_| {}, &stop).is_err());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn wav_with_a_mapfile() {
        let d = tmp("wav");
        let mut w = wav_pcm(8000, 1, 16, 8000);
        w[4..8].fill(0);
        w[40..44].fill(0);
        w[2000..3000].fill(0);
        fs::write(d.join("a.wav"), &w).unwrap();
        fs::write(
            d.join("a.map"),
            format!(
                "# Mapfile\n0x0 + 1\n0x0 0x7D0 +\n0x7D0 0x3E8 -\n0xBB8 0x{:X} +\n",
                w.len() - 3000
            ),
        )
        .unwrap();
        let mut o = FileOptions::new(d.join("a.wav"), Some(d.join("b.wav")));
        o.map = Some(d.join("a.map"));
        o.verify = VerifyMode::Off;
        let r = salvage_file(&o, &mut |_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(r.result, "repaired", "{}", r.analysis.summary);
        assert_eq!(r.bad_ranges, [Span::new(2000, 3000)]);
        let out = fs::read(d.join("b.wav")).unwrap();
        assert_eq!(out.len(), w.len());
        assert_eq!(
            u32::from_le_bytes([out[40], out[41], out[42], out[43]]) as usize,
            w.len() - 44
        );
        let _ = fs::remove_dir_all(&d);
    }
}
