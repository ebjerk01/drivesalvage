// SPDX-License-Identifier: GPL-3.0-or-later
//! `hash`, `verify` and `redumper import`, plus the container parts of `inspect`
//! and `convert` (DMG, VHD, VHDX, ISZ):
//!
//! - `hash <IMAGE>`: redump-style CRC32/MD5/SHA-1 per track, optionally written as
//!   a DAT file;
//! - `verify <IMAGE> --dat FILE`: the tracks against a clrmamepro/redump DAT;
//! - `redumper import <DUMP> -o OUT.cue`: a redumper dump to BIN/CUE;
//! - `inspect` of a container adds a container section (and with `--verify`, the
//!   container's own checksums); `convert IN OUT --to raw` decodes a container to
//!   the plain image it holds.
//!
//! Long operations report progress (`--progress text|jsonl|none`) and stop
//! cleanly on Ctrl-C (nothing half-written is kept). Inputs are `stat`ed and must
//! be regular files; outputs are new unless `--force`, and never an input.
//!
//! Provenance: original code over `drivesalvage-formats`.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;

use drivesalvage_formats::container::{self, CheckReport, ContainerInfo};
use drivesalvage_formats::dat::{self, Dat, Header, TrackStatus, VerifyReport};
use drivesalvage_formats::fsio::{self, Outputs};
use drivesalvage_formats::hash::{hash_image, HashReport};
use drivesalvage_formats::redumper::{self, ImportReport, Inputs};
use drivesalvage_formats::{open, FormatError};

use crate::convert::scan;
use crate::{to_json, Done, TOOL, VERSION};

/// How progress is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Progress {
    /// Nothing until the end (default).
    #[default]
    None,
    /// A status line per second on stderr.
    Text,
    /// JSON Lines on stdout (`{"type":"progress",...}`), then the result as one
    /// line (`{"type":"result",...}`).
    Jsonl,
}

fn parse_progress(v: &str) -> Result<Progress, String> {
    match v {
        "text" => Ok(Progress::Text),
        "jsonl" => Ok(Progress::Jsonl),
        "none" => Ok(Progress::None),
        o => Err(format!(
            "unknown --progress '{o}' (expected text, jsonl or none)"
        )),
    }
}

/// A progress callback for `command`: prints per `mode`, and returns `false` once
/// `stop` is set (Ctrl-C).
pub fn reporter(
    command: &'static str,
    mode: Progress,
    stop: Option<&'static AtomicBool>,
) -> impl FnMut(u64, u64) -> bool {
    let mut last: Option<Instant> = None;
    move |done, total| {
        let now = Instant::now();
        let due = last.is_none_or(|l| now - l >= Duration::from_secs(1)) || done >= total;
        if due {
            last = Some(now);
            match mode {
                Progress::Text => {
                    let pct = if total > 0 {
                        done as f64 * 100.0 / total as f64
                    } else {
                        100.0
                    };
                    eprintln!("drivesalvage {command}: {done} of {total} ({pct:.1}%)");
                }
                Progress::Jsonl => {
                    let line = serde_json::json!({
                        "type": "progress", "command": command, "done": done, "total": total
                    });
                    let mut o = std::io::stdout().lock();
                    let _ = writeln!(o, "{line}");
                    let _ = o.flush();
                }
                Progress::None => {}
            }
        }
        !stop.is_some_and(|s| s.load(Ordering::Relaxed))
    }
}

fn stop_flag() -> Option<&'static AtomicBool> {
    drivesalvage_image::signal::install().ok()
}

#[derive(Serialize)]
struct Envelope<'a, T: Serialize> {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    kind: Option<&'static str>,
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    result: &'a T,
}

fn emit<T: Serialize>(command: &'static str, mode: Progress, r: &T) -> String {
    if mode == Progress::Jsonl {
        serde_json::to_string(&Envelope {
            kind: Some("result"),
            tool: TOOL,
            version: VERSION,
            command,
            result: r,
        })
        .unwrap_or_default()
    } else {
        to_json(&Envelope {
            kind: None,
            tool: TOOL,
            version: VERSION,
            command,
            result: r,
        })
    }
}

fn usage(msg: impl Into<String>) -> Done {
    Done {
        out: String::new(),
        err: format!("{}\n\n{}", msg.into(), crate::args::HELP),
        code: 2,
    }
}

/// `hash` arguments.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HashArgs {
    pub image: PathBuf,
    pub name: Option<String>,
    pub dat_out: Option<PathBuf>,
    pub dat: Option<PathBuf>,
    pub force: bool,
    pub json: bool,
    pub progress: Progress,
}

fn parse_hash(cmd: &str, args: &[String]) -> Result<Option<HashArgs>, String> {
    let mut a = HashArgs::default();
    let pos = scan(cmd, args, |f, value| {
        match f {
            "--name" => a.name = Some(value()?),
            "--dat-out" if cmd == "hash" => a.dat_out = Some(value()?.into()),
            "--dat" if cmd == "verify" => a.dat = Some(value()?.into()),
            "--force" if cmd == "hash" => a.force = true,
            "--json" => a.json = true,
            "--progress" => a.progress = parse_progress(&value()?)?,
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    let Some(pos) = pos else { return Ok(None) };
    match pos.as_slice() {
        [i] => a.image = i.into(),
        [] => return Err(format!("{cmd}: missing <IMAGE>")),
        _ => return Err(format!("{cmd}: only one <IMAGE> may be given")),
    }
    if cmd == "verify" && a.dat.is_none() {
        return Err("verify: --dat FILE is required".into());
    }
    Ok(Some(a))
}

/// Hashes an image's tracks (library entry point for the app).
pub fn hash(
    image: &Path,
    name: Option<&str>,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<HashReport, String> {
    let img = open(image).map_err(|e| e.to_string())?;
    hash_image(&img, name, progress).map_err(|e| match e {
        FormatError::Refused(m) if m == "cancelled" => "cancelled".to_string(),
        e => e.to_string(),
    })
}

/// Writes `dat` to the new file `out` (replaced only with `force`).
pub fn write_dat(dat: &Dat, out: &Path, inputs: &[PathBuf], force: bool) -> Result<(), String> {
    fsio::check_outputs(&[out.to_path_buf()], inputs, force).map_err(|e| e.to_string())?;
    let mut outs = Outputs::new(force);
    let mut w = outs.create(out).map_err(|e| e.to_string())?;
    w.write_all(dat::to_xml(dat).as_bytes())
        .map_err(|e| format!("cannot write {}: {e}", out.display()))?;
    Outputs::finish(w, out).map_err(|e| e.to_string())?;
    outs.commit().map_err(|e| e.to_string())
}

/// Reads and parses a DAT file.
pub fn read_dat(p: &Path) -> Result<Dat, String> {
    let text = fsio::read_text(p, dat::MAX_DAT).map_err(|e| e.to_string())?;
    dat::parse(&text).map_err(|e| format!("DAT {}: {e}", p.display()))
}

fn render_hash(r: &HashReport, dat_out: Option<&Path>) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "{:<10}{} ({})", "Image:", r.image, r.format.name());
    let _ = writeln!(o, "{:<10}{}", "Name:", r.game);
    for t in &r.tracks {
        let _ = writeln!(
            o,
            "Track {:>2}  {:<5} {:>8} sectors {:>12} bytes  {}",
            t.number,
            t.mode.name(),
            t.sectors,
            t.digests.size,
            t.rom_name
        );
        let _ = writeln!(
            o,
            "          crc32 {}  md5 {}  sha1 {}",
            t.digests.crc32, t.digests.md5, t.digests.sha1
        );
    }
    if let Some(c) = &r.cue {
        let _ = writeln!(
            o,
            "Cue sheet {}: crc32 {} sha1 {}",
            c.rom_name, c.digests.crc32, c.digests.sha1
        );
    }
    if let Some(p) = dat_out {
        let _ = writeln!(o, "DAT written: {}", p.display());
    }
    for n in &r.notes {
        let _ = writeln!(o, "Note: {n}");
    }
    o
}

#[derive(Serialize)]
struct HashOut<'a> {
    #[serde(flatten)]
    report: &'a HashReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    dat_written: Option<String>,
}

fn run_hash(a: &HashArgs) -> Done {
    let stop = stop_flag();
    let mut p = reporter("hash", a.progress, stop);
    let r = match hash(&a.image, a.name.as_deref(), &mut p) {
        Ok(r) => r,
        Err(e) => return Done::fail(e),
    };
    if let Some(out) = &a.dat_out {
        let dat = dat::from_hashes(
            &r,
            Header {
                name: r.game.clone(),
                description: format!("{} (hashed by drivesalvage {VERSION})", r.game),
                version: VERSION.into(),
                author: "drivesalvage".into(),
                ..Header::default()
            },
        );
        let inputs = open(&a.image).map(|i| i.inputs()).unwrap_or_default();
        if let Err(e) = write_dat(&dat, out, &inputs, a.force) {
            return Done::fail(e);
        }
    }
    let out = if a.json || a.progress == Progress::Jsonl {
        emit(
            "hash",
            a.progress,
            &HashOut {
                report: &r,
                dat_written: a.dat_out.as_ref().map(|p| p.display().to_string()),
            },
        )
    } else {
        render_hash(&r, a.dat_out.as_deref())
    };
    Done {
        out,
        err: String::new(),
        code: u8::from(!r.complete),
    }
}

/// Verifies an image against a DAT (library entry point for the app).
pub fn verify(
    image: &Path,
    dat_path: &Path,
    name: Option<&str>,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<VerifyReport, String> {
    let d = read_dat(dat_path)?;
    let h = hash(image, name, progress)?;
    Ok(dat::verify(&h, &d))
}

fn render_verify(r: &VerifyReport) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "{:<8}{}", "Image:", r.image);
    let _ = writeln!(o, "{:<8}{} ({} games)", "DAT:", r.dat, r.games);
    match &r.game {
        Some(g) => {
            let _ = writeln!(o, "{:<8}{g}", "Game:");
        }
        None => {
            let _ = writeln!(o, "{:<8}no track matches any game of the DAT", "Game:");
        }
    }
    for t in &r.tracks {
        let what = match t.status {
            TrackStatus::Match => format!(
                "match: {}",
                t.matches.first().map_or(String::new(), |m| m.1.clone())
            ),
            TrackStatus::MatchElsewhere => format!(
                "matches another game: {}",
                t.matches
                    .iter()
                    .map(|m| format!("{} / {}", m.0, m.1))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
            TrackStatus::NoMatch => "NO MATCH".into(),
        };
        let _ = writeln!(
            o,
            "Track {:>2}: {what}\n          size {} crc32 {} sha1 {}",
            t.number, t.digests.size, t.digests.crc32, t.digests.sha1
        );
        if let Some(e) = &t.expected {
            let _ = writeln!(
                o,
                "          expected {}: size {} crc32 {} sha1 {}",
                e.name,
                e.size.map_or("?".into(), |s| s.to_string()),
                e.crc.as_deref().unwrap_or("?"),
                e.sha1.as_deref().unwrap_or("?")
            );
        }
    }
    if let Some(c) = r.cue_matches {
        let _ = writeln!(o, "Cue sheet: {}", if c { "matches" } else { "differs" });
    }
    for n in &r.notes {
        let _ = writeln!(o, "Note: {n}");
    }
    let _ = writeln!(
        o,
        "{}",
        if r.verified {
            "VERIFIED: every track matches the DAT."
        } else {
            "NOT VERIFIED."
        }
    );
    o
}

fn run_verify(a: &HashArgs) -> Done {
    let stop = stop_flag();
    let mut p = reporter("verify", a.progress, stop);
    let dat_path = a.dat.clone().unwrap_or_default();
    let r = match verify(&a.image, &dat_path, a.name.as_deref(), &mut p) {
        Ok(r) => r,
        Err(e) => return Done::fail(e),
    };
    let out = if a.json || a.progress == Progress::Jsonl {
        emit("verify", a.progress, &r)
    } else {
        render_verify(&r)
    };
    Done {
        out,
        err: String::new(),
        code: u8::from(!r.verified),
    }
}

/// `redumper import` arguments.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RedumperArgs {
    pub dump: PathBuf,
    pub out: PathBuf,
    pub write_offset: Option<i64>,
    pub force: bool,
    pub json: bool,
    pub progress: Progress,
}

fn parse_redumper(args: &[String]) -> Result<Option<RedumperArgs>, String> {
    match args.first().map(String::as_str) {
        Some("import") => {}
        None | Some("-h" | "--help" | "help") => return Ok(None),
        Some(o) => {
            return Err(format!(
                "redumper: unknown subcommand '{o}' (expected import)"
            ))
        }
    }
    let mut a = RedumperArgs::default();
    let mut out = None;
    let pos = scan("redumper import", &args[1..], |f, value| {
        match f {
            "-o" | "--output" => out = Some(PathBuf::from(value()?)),
            "--write-offset" => {
                let v = value()?;
                a.write_offset = Some(
                    v.parse()
                        .map_err(|_| format!("--write-offset '{v}' is not a number of samples"))?,
                );
            }
            "--force" => a.force = true,
            "--json" => a.json = true,
            "--progress" => a.progress = parse_progress(&value()?)?,
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    let Some(pos) = pos else { return Ok(None) };
    match pos.as_slice() {
        [d] => a.dump = d.into(),
        [] => return Err("redumper import: missing <DUMP> (the .scram file or its name)".into()),
        _ => return Err("redumper import: only one <DUMP> may be given".into()),
    }
    a.out = out.ok_or("redumper import: -o OUT.cue is required")?;
    if !a
        .out
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("cue"))
    {
        return Err(
            "redumper import: the output must be a .cue file (BIN files go beside it)".into(),
        );
    }
    Ok(Some(a))
}

/// Imports a redumper dump (library entry point for the app).
pub fn redumper_import(
    dump: &Path,
    out: &Path,
    write_offset: Option<i64>,
    force: bool,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<ImportReport, String> {
    let inputs = Inputs::find(dump).map_err(|e| e.to_string())?;
    let opts = redumper::Options {
        write_offset,
        force,
    };
    redumper::import(&inputs, out, &opts, progress).map_err(|e| e.to_string())
}

fn render_import(r: &ImportReport) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "Dump:          {}", r.inputs.scram.display());
    let _ = writeln!(o, "Layout from:   {}", r.layout_source);
    let _ = writeln!(
        o,
        "Write offset:  {} samples ({})",
        r.write_offset, r.offset_source
    );
    let _ = writeln!(o, "Lead-out:      LBA {}", r.leadout);
    for t in &r.tracks {
        let _ = writeln!(
            o,
            "Track {:>2}  session {}  {:<5}  index 00 {:>7}  index 01 {:>7}  end {:>7}  {}",
            t.number,
            t.session,
            t.mode.name(),
            t.index0.map_or("-".into(), |l| l.to_string()),
            t.index1,
            t.end,
            t.file
        );
    }
    let _ = writeln!(
        o,
        "Sectors:       {} written, {} descrambled, {} data sectors without sync, {} not in the dump",
        r.sectors, r.descrambled, r.not_descrambled, r.not_in_dump
    );
    let _ = writeln!(o, "Wrote:");
    for p in &r.outputs {
        let _ = writeln!(o, "  {p}");
    }
    for n in &r.notes {
        let _ = writeln!(o, "Note: {n}");
    }
    o
}

fn run_redumper(a: &RedumperArgs) -> Done {
    let stop = stop_flag();
    let mut p = reporter("redumper import", a.progress, stop);
    let r = match redumper_import(&a.dump, &a.out, a.write_offset, a.force, &mut p) {
        Ok(r) => r,
        Err(e) => return Done::fail(e),
    };
    let out = if a.json || a.progress == Progress::Jsonl {
        emit("redumper import", a.progress, &r)
    } else {
        render_import(&r)
    };
    Done {
        out,
        err: String::new(),
        code: u8::from(r.not_descrambled > 0 || r.not_in_dump > 0),
    }
}

/// `hash`, `verify` and `redumper`: parse and run. `cmd` is the command word.
pub fn run(cmd: &str, args: &[String]) -> Done {
    match cmd {
        "hash" | "verify" => match parse_hash(cmd, args) {
            Ok(None) => Done::ok(crate::args::HELP.to_string()),
            Ok(Some(a)) if cmd == "hash" => run_hash(&a),
            Ok(Some(a)) => run_verify(&a),
            Err(e) => usage(e),
        },
        "redumper" => match parse_redumper(args) {
            Ok(None) => Done::ok(crate::args::HELP.to_string()),
            Ok(Some(a)) => run_redumper(&a),
            Err(e) => usage(e),
        },
        o => usage(format!("unknown command '{o}'")),
    }
}

// ---- inspect and convert ----

/// The container part of `inspect`.
#[derive(Debug, Clone, Serialize)]
pub struct ContainerSection {
    /// The container.
    pub info: ContainerInfo,
    /// With `--verify`: its own checksums, after decoding it all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check: Option<CheckReport>,
    /// A failure of that check.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_error: Option<String>,
}

impl ContainerSection {
    /// Whether nothing is wrong.
    pub fn ok(&self) -> bool {
        self.check_error.is_none() && self.check.as_ref().is_none_or(|c| c.ok)
    }
}

/// The container section for `image`, if it is a container.
pub fn container_section(image: &Path, verify: bool) -> Option<ContainerSection> {
    let (info, _) = container::open(image).ok()??;
    let (check, check_error) = if verify {
        match container::check(image, &mut |_, _| true) {
            Ok(c) => (Some(c), None),
            Err(e) => (None, Some(e.to_string())),
        }
    } else {
        (None, None)
    };
    Some(ContainerSection {
        info,
        check,
        check_error,
    })
}

/// The human text of a container section.
pub fn render_section(s: &ContainerSection) -> String {
    let mut o = String::new();
    let i = &s.info;
    let _ = writeln!(
        o,
        "{:<14}{} {} ({} bytes stored, {} bytes decoded)",
        "Container:",
        i.kind.name().to_ascii_uppercase(),
        i.variant,
        i.file_bytes,
        i.size
    );
    for (k, v) in &i.fields {
        let _ = writeln!(o, "  {k}: {v}");
    }
    for p in &i.parents {
        let _ = writeln!(o, "  parent: {p}");
    }
    for n in &i.notes {
        let _ = writeln!(o, "  note: {n}");
    }
    if let Some(c) = &s.check {
        for k in &c.checks {
            let _ = writeln!(
                o,
                "  checksum {} ({}): {}",
                k.what,
                k.algorithm,
                if k.ok {
                    "ok".to_string()
                } else {
                    format!("MISMATCH (stored {}, computed {})", k.stored, k.computed)
                }
            );
        }
        let _ = writeln!(
            o,
            "  decoded: {} bytes{}",
            c.decoded,
            if c.checks.is_empty() {
                " (the container stores no checksum)"
            } else {
                ""
            }
        );
    }
    if let Some(e) = &s.check_error {
        let _ = writeln!(o, "  DECODING FAILED: {e}");
    }
    o
}

/// `inspect --json` with a container section added beside the result.
pub fn inspect_json<T: Serialize>(result: &T, s: &ContainerSection) -> String {
    let mut v = serde_json::json!({
        "tool": TOOL, "version": VERSION, "command": "inspect", "result": result
    });
    if let Some(m) = v.as_object_mut() {
        m.insert(
            "container".into(),
            serde_json::to_value(s).unwrap_or_default(),
        );
    }
    to_json(&v)
}

/// `convert IN OUT --to raw` (or an output named `.raw`): decodes a container to
/// the plain image it holds. `None` when the arguments ask for something else.
pub fn convert_raw(args: &[String]) -> Option<Done> {
    let wants_raw = args.windows(2).any(|w| w[0] == "--to" && w[1] == "raw")
        || args.iter().any(|a| a == "--to=raw");
    let has_to = args.iter().any(|a| a == "--to" || a.starts_with("--to="));
    let (mut force, mut json, mut progress) = (false, false, Progress::None);
    let parsed = scan("convert", args, |f, value| {
        match f {
            "--to" => {
                value()?;
            }
            "--force" => force = true,
            "--json" => json = true,
            "--progress" => progress = parse_progress(&value()?)?,
            _ => return Ok(false),
        }
        Ok(true)
    });
    let pos = match parsed {
        Ok(Some(p)) => p,
        _ => return None,
    };
    let [input, output] = pos.as_slice() else {
        return None;
    };
    let raw_ext = Path::new(output)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("raw"));
    if !(wants_raw || (!has_to && raw_ext)) {
        return None;
    }
    let stop = stop_flag();
    let mut p = reporter("convert", progress, stop);
    let r = match container::decode_to(Path::new(input), Path::new(output), force, &mut p) {
        Ok(r) => r,
        Err(e) => return Some(Done::fail(e.to_string())),
    };
    let out = if json || progress == Progress::Jsonl {
        emit("convert", progress, &r)
    } else {
        format!(
            "Decoded {} ({} {}) to {}: {} bytes\nLossless: the plain image the container holds, \
             byte for byte.\n",
            r.info.path,
            r.info.kind.name(),
            r.info.variant,
            r.output,
            r.bytes
        )
    };
    Some(Done::ok(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    /// A tiny two-track BIN/CUE: Mode 1 data then audio.
    fn cue_image(dir: &TempDir) -> PathBuf {
        use drivesalvage_cdsector::{build_sector, Mode, Msf};
        let mut bin = Vec::new();
        for lba in 0..40i32 {
            let d = vec![(lba % 251) as u8; 2048];
            bin.extend_from_slice(
                &build_sector(Mode::Mode1, Msf::from_lba(lba).unwrap(), &d).unwrap(),
            );
        }
        std::fs::write(dir.join("g (Track 1).bin"), &bin).unwrap();
        std::fs::write(dir.join("g (Track 2).bin"), vec![7u8; 2352 * 30]).unwrap();
        let cue = dir.join("g.cue");
        std::fs::write(
            &cue,
            "FILE \"g (Track 1).bin\" BINARY\n  TRACK 01 MODE1/2352\n    INDEX 01 00:00:00\n\
             FILE \"g (Track 2).bin\" BINARY\n  TRACK 02 AUDIO\n    INDEX 00 00:00:00\n    \
             INDEX 01 00:00:10\n",
        )
        .unwrap();
        cue
    }

    #[test]
    fn hash_matches_the_bin_files_and_verify_round_trips() {
        let d = TempDir::new("hash");
        let cue = cue_image(&d);
        let r = hash(&cue, None, &mut |_, _| true).unwrap();
        assert_eq!(r.tracks.len(), 2);
        for (t, f) in r.tracks.iter().zip(["g (Track 1).bin", "g (Track 2).bin"]) {
            let bytes = std::fs::read(d.join(f)).unwrap();
            assert_eq!(t.digests.size, bytes.len() as u64);
            assert_eq!(t.digests.crc32, format!("{:08x}", crc32(&bytes)));
            assert_eq!(t.rom_name, f);
        }
        // hash --dat-out, then verify against it.
        let dat = d.join("g.dat");
        let done = run(
            "hash",
            &s(&[cue.to_str().unwrap(), "--dat-out", dat.to_str().unwrap()]),
        );
        assert_eq!(done.code, 0, "{}", done.err);
        let again = run(
            "hash",
            &s(&[cue.to_str().unwrap(), "--dat-out", dat.to_str().unwrap()]),
        );
        assert_eq!(again.code, 1, "an existing DAT is not replaced");
        let v = run(
            "verify",
            &s(&[
                cue.to_str().unwrap(),
                "--dat",
                dat.to_str().unwrap(),
                "--json",
            ]),
        );
        assert_eq!(v.code, 0, "{}{}", v.out, v.err);
        let j: serde_json::Value = serde_json::from_str(&v.out).unwrap();
        assert_eq!(j["result"]["verified"], true);
        assert_eq!(j["result"]["cue_matches"], true);
        // A changed track no longer verifies.
        let mut b = std::fs::read(d.join("g (Track 2).bin")).unwrap();
        b[100] ^= 1;
        std::fs::write(d.join("g (Track 2).bin"), &b).unwrap();
        let v = run(
            "verify",
            &s(&[cue.to_str().unwrap(), "--dat", dat.to_str().unwrap()]),
        );
        assert_eq!(v.code, 1);
        assert!(
            v.out.contains("NO MATCH") && v.out.contains("expected g (Track 2).bin"),
            "{}",
            v.out
        );
    }

    fn crc32(b: &[u8]) -> u32 {
        let mut c = !0u32;
        for &x in b {
            c ^= u32::from(x);
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    (c >> 1) ^ 0xEDB8_8320
                } else {
                    c >> 1
                };
            }
        }
        !c
    }

    #[test]
    fn arguments() {
        assert!(parse_hash("verify", &s(&["x.cue"])).is_err());
        assert!(parse_hash("hash", &s(&["x.cue", "--dat", "y"])).is_err());
        let a = parse_hash("hash", &s(&["x.cue", "--progress", "jsonl", "--name", "N"]))
            .unwrap()
            .unwrap();
        assert_eq!(a.progress, Progress::Jsonl);
        assert!(parse_redumper(&s(&["import", "d", "-o", "x.bin"])).is_err());
        let r = parse_redumper(&s(&[
            "import",
            "d.scram",
            "-o",
            "x.cue",
            "--write-offset",
            "-12",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(r.write_offset, Some(-12));
        assert!(convert_raw(&s(&["a.cue", "b.iso"])).is_none());
    }

    #[test]
    fn convert_raw_decodes_a_vhd_and_refuses_overwrite() {
        let d = TempDir::new("raw");
        // A fixed VHD: data then a footer with a valid checksum.
        let data: Vec<u8> = (0..8192u32).map(|i| (i % 253) as u8).collect();
        let mut f = [0u8; 512];
        f[..8].copy_from_slice(b"conectix");
        f[12..16].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        f[16..24].copy_from_slice(&u64::MAX.to_be_bytes());
        f[48..56].copy_from_slice(&8192u64.to_be_bytes());
        f[60..64].copy_from_slice(&2u32.to_be_bytes());
        let sum = f.iter().fold(0u32, |s, &b| s.wrapping_add(u32::from(b)));
        f[64..68].copy_from_slice(&(!sum).to_be_bytes());
        let mut vhd = data.clone();
        vhd.extend_from_slice(&f);
        let src = d.join("d.vhd");
        std::fs::write(&src, &vhd).unwrap();
        let out = d.join("d.raw");
        let done = convert_raw(&s(&[src.to_str().unwrap(), out.to_str().unwrap()])).unwrap();
        assert_eq!(done.code, 0, "{}", done.err);
        assert_eq!(std::fs::read(&out).unwrap(), data);
        let again = convert_raw(&s(&[src.to_str().unwrap(), out.to_str().unwrap()])).unwrap();
        assert_eq!(again.code, 1);
        // inspect sees the container and the disc view.
        let sec = container_section(&src, true).unwrap();
        assert!(sec.ok());
        assert!(render_section(&sec).contains("VHD fixed"));
        let i = crate::convert::inspect_cmd(&s(&[src.to_str().unwrap()]));
        assert!(i.out.contains("Container:"), "{}", i.out);
        // The virtual drive loads it as a medium, and `disc files` reads it.
        let v = crate::vdrive::run(&s(&["probe", src.to_str().unwrap()]));
        assert_eq!(v.code, 0, "{}{}", v.out, v.err);
        assert!(v.out.contains("VHD container"), "{}", v.out);
    }
}
