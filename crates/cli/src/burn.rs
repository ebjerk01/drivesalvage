// SPDX-License-Identifier: GPL-3.0-or-later
//! `burn`: write an image or a folder to a blank or appendable optical disc,
//! read it back and compare; `burn --info`, `--blank`, `--format`.
//!
//! Without `--write` it is a dry run: the drive is opened read-only, the
//! medium probed and the burn planned and reported; nothing is written.
//! With `--write` the operator confirms the drive and medium (`--confirm
//! SERIAL:MEDIUM`, or typing it at a prompt); only then is the drive opened
//! for burning, under `Policy::WriteMedium`, the only policy that permits
//! medium writes, and the identity checked again so a swapped disc is not
//! written. Erasing (blank, format, overwriting a rewritable disc that
//! holds data) also needs `--erase`. The source is never the target. See
//! docs/BURN.md and docs/SAFETY.md.
//!
//! Library use (the desktop app): [`parse`], [`check_on`] (read-only plan)
//! and [`write_on`] (the burn, given an open transport, a stop flag and an
//! event sink); the engine itself is `drivesalvage-burn`.
//!
//! Provenance: original code.

use std::fmt::Write as _;
use std::io::{BufRead, IsTerminal, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use drivesalvage_burn::exec::{self, Event, Outcome};
use drivesalvage_burn::plan::{self, CloseMode, Options, Plan, Prepare, WriteMode};
use drivesalvage_burn::probe::{self, Probe};
use drivesalvage_burn::program::{self, Program, ProgramData, StreamData};
use drivesalvage_burn::verify::{self, AudioOffsets, VerifyReport};
use drivesalvage_burn::Medium;
use drivesalvage_core::Policy;
use drivesalvage_transport::Transport;
use serde::Serialize;

use crate::write_image::ProgressOut;
use crate::{to_json, Done, TOOL, VERSION};

/// What `burn` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Info,
    Blank { full: bool },
    Format,
    Burn,
}

/// A sample offset given on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OffsetArg {
    /// From the drive database.
    Auto,
    Samples(i32),
}

impl OffsetArg {
    fn parse(flag: &str, v: &str) -> Result<OffsetArg, String> {
        if v == "auto" {
            return Ok(OffsetArg::Auto);
        }
        v.parse::<i32>()
            .ok()
            .filter(|n| n.unsigned_abs() <= 3000)
            .map(OffsetArg::Samples)
            .ok_or_else(|| format!("{flag} must be auto or samples within +-3000, not '{v}'"))
    }
}

/// The drive database's (read offset, write offset, drive name) for a drive.
pub fn db_offsets(vendor: &str, product: &str) -> Option<(Option<i32>, Option<i32>, String)> {
    drivesalvage_diag::engine::optical_drive_match(
        vendor,
        product,
        None,
        drivesalvage_diag::Db::builtin(),
    )
    .filter(|m| !m.is_guess())
    .map(|m| {
        (
            m.drive.read_offset,
            m.drive.write_offset,
            m.drive.name.clone(),
        )
    })
}

/// The write offset to correct: `--write-offset N`, or `auto` from the
/// drive database (refused when it has none); 0 without the flag.
pub fn write_offset_for(a: &BurnArgs, p: &Probe) -> Result<i32, String> {
    match a.write_offset {
        None => Ok(0),
        Some(OffsetArg::Samples(n)) => Ok(n),
        Some(OffsetArg::Auto) => db_offsets(&p.vendor, &p.product)
            .and_then(|(_, w, _)| w)
            .ok_or_else(|| {
                format!(
                    "--write-offset auto: the drive database has no write offset for {} {}; \
                     give it in samples (docs/BURN.md says how to measure it)",
                    p.vendor.trim(),
                    p.product.trim()
                )
            }),
    }
}

/// The audio offsets verification uses.
pub fn audio_offsets(a: &BurnArgs, p: &Probe, plan: &Plan) -> AudioOffsets {
    let applied = plan.write_offset;
    let db = db_offsets(&p.vendor, &p.product);
    AudioOffsets {
        read_offset: match a.read_offset {
            OffsetArg::Samples(n) => Some(n),
            OffsetArg::Auto => db.as_ref().and_then(|d| d.0),
        },
        write_offset_applied: applied,
        drive_write_offset: match a.write_offset {
            Some(OffsetArg::Samples(n)) => Some(n),
            _ => db.as_ref().and_then(|d| d.1),
        },
        tracks_apart: plan.strategy == plan::Strategy::CdTao,
    }
}

/// Parsed `burn` arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BurnArgs {
    pub device: PathBuf,
    pub source: Option<PathBuf>,
    pub action: Action,
    pub write: bool,
    pub erase: bool,
    pub simulate: bool,
    pub mode: WriteMode,
    pub close: CloseMode,
    /// `max`, `Nx` or `Nk` (kB/s).
    pub speed: Option<String>,
    pub verify: bool,
    pub append_at: Option<u32>,
    pub confirm: Option<String>,
    pub yes: bool,
    pub no_bufe: bool,
    pub no_opc: bool,
    /// Augment the (ISO) image with ECC to fill the disc, into this file.
    pub ecc: Option<PathBuf>,
    pub force: bool,
    pub progress: ProgressOut,
    pub json: bool,
    pub timeout_s: u32,
    /// Options passed to the mastering of a folder.
    pub master: Vec<String>,
    /// Audio write offset correction (`None`: none).
    pub write_offset: Option<OffsetArg>,
    /// The read offset verification applies to audio.
    pub read_offset: OffsetArg,
    /// After a simulation, open and close the tray and probe again.
    pub reload: bool,
}

fn usage(msg: impl Into<String>) -> Done {
    Done {
        out: String::new(),
        err: format!("{}\n\n{}", msg.into(), crate::args::HELP),
        code: 2,
    }
}

/// Flags `burn` takes a value for.
const VALUED: &[&str] = &[
    "--blank",
    "--mode",
    "--speed",
    "--append-at",
    "--confirm",
    "--progress",
    "--timeout",
    "--ecc",
    "--write-offset",
    "--read-offset",
];
/// Flags `burn` takes without a value.
const SWITCHES: &[&str] = &[
    "--info",
    "--format",
    "--write",
    "--erase",
    "--simulate",
    "--multisession",
    "--no-close",
    "--no-verify",
    "--yes",
    "--no-bufe",
    "--no-opc",
    "--force",
    "--json",
    "--reload",
];

/// Parses the words after `burn`. `Ok(None)` means help. Flags `burn` does
/// not know are mastering options for a folder source.
pub fn parse(args: &[String]) -> Result<Option<BurnArgs>, String> {
    let mut a = BurnArgs {
        device: PathBuf::new(),
        source: None,
        action: Action::Burn,
        write: false,
        erase: false,
        simulate: false,
        mode: WriteMode::Auto,
        close: CloseMode::Finalize,
        speed: None,
        verify: true,
        append_at: None,
        confirm: None,
        yes: false,
        no_bufe: false,
        no_opc: false,
        ecc: None,
        force: false,
        progress: ProgressOut::Text,
        json: false,
        timeout_s: 120,
        master: Vec::new(),
        write_offset: None,
        read_offset: OffsetArg::Auto,
        reload: false,
    };
    let mut pos = Vec::new();
    let mut actions = 0;
    let mut it = args.iter();
    while let Some(w) = it.next() {
        if w == "-h" || w == "--help" {
            return Ok(None);
        }
        if !w.starts_with('-') || w == "-" {
            pos.push(w.clone());
            continue;
        }
        let (flag, inline) = match w.split_once('=') {
            Some((f, v)) if w.starts_with("--") => (f, Some(v.to_string())),
            _ => (w.as_str(), None),
        };
        if VALUED.contains(&flag) {
            let v = match inline {
                Some(v) => v,
                None => it
                    .next()
                    .cloned()
                    .ok_or_else(|| format!("{flag} needs a value"))?,
            };
            match flag {
                "--blank" => {
                    a.action = Action::Blank {
                        full: match v.as_str() {
                            "quick" | "minimal" => false,
                            "full" => true,
                            _ => return Err(format!("--blank must be quick or full, not '{v}'")),
                        },
                    };
                    actions += 1;
                }
                "--mode" => {
                    a.mode = match v.as_str() {
                        "auto" => WriteMode::Auto,
                        "tao" => WriteMode::Tao,
                        "sao" | "dao" => WriteMode::Sao,
                        _ => return Err(format!("--mode must be auto, tao or sao, not '{v}'")),
                    }
                }
                "--speed" => a.speed = Some(v),
                "--append-at" => {
                    a.append_at = Some(
                        v.parse()
                            .map_err(|_| format!("--append-at: '{v}' is not an LBA"))?,
                    )
                }
                "--confirm" => a.confirm = Some(v),
                "--progress" => {
                    a.progress = match v.as_str() {
                        "text" => ProgressOut::Text,
                        "jsonl" => ProgressOut::Jsonl,
                        "none" => ProgressOut::None,
                        _ => {
                            return Err(format!(
                                "unknown --progress '{v}' (expected text, jsonl or none)"
                            ))
                        }
                    }
                }
                "--timeout" => {
                    a.timeout_s = v
                        .parse()
                        .ok()
                        .filter(|&s| (10..=7200).contains(&s))
                        .ok_or_else(|| format!("--timeout must be 10 to 7200 seconds, not '{v}'"))?
                }
                "--write-offset" => a.write_offset = Some(OffsetArg::parse(flag, &v)?),
                "--read-offset" => a.read_offset = OffsetArg::parse(flag, &v)?,
                _ => a.ecc = Some(PathBuf::from(v)),
            }
            continue;
        }
        if SWITCHES.contains(&flag) {
            if inline.is_some() {
                return Err(format!("{flag} takes no value"));
            }
            match flag {
                "--info" => {
                    a.action = Action::Info;
                    actions += 1;
                }
                "--format" => {
                    a.action = Action::Format;
                    actions += 1;
                }
                "--write" => a.write = true,
                "--erase" => a.erase = true,
                "--simulate" => a.simulate = true,
                "--multisession" => a.close = CloseMode::Multisession,
                "--no-close" => a.close = CloseMode::NoClose,
                "--no-verify" => a.verify = false,
                "--yes" => a.yes = true,
                "--no-bufe" => a.no_bufe = true,
                "--no-opc" => a.no_opc = true,
                "--force" => a.force = true,
                "--reload" => a.reload = true,
                _ => a.json = true,
            }
            continue;
        }
        // A mastering option (with its value, if the next word is not a
        // flag and the option is known to take one).
        a.master.push(w.clone());
        if inline.is_none() && master_takes_value(flag) {
            if let Some(v) = it.next() {
                a.master.push(v.clone());
            }
        }
    }
    if actions > 1 {
        return Err("burn: --info, --blank and --format exclude each other".into());
    }
    let mut pos = pos.into_iter();
    a.device = pos.next().ok_or("burn: missing <DEVICE>")?.into();
    a.source = pos.next().map(PathBuf::from);
    if let Some(extra) = pos.next() {
        return Err(format!("burn: unexpected argument '{extra}'"));
    }
    match a.action {
        Action::Burn if a.source.is_none() => {
            return Err("burn: missing <IMAGE|DIR> (or --info, --blank, --format)".into())
        }
        Action::Info | Action::Blank { .. } | Action::Format if a.source.is_some() => {
            return Err("burn: --info, --blank and --format take no source".into())
        }
        _ => {}
    }
    if !a.master.is_empty() && a.action != Action::Burn {
        return Err(format!("burn: unknown option '{}'", a.master[0]));
    }
    if a.json && a.progress == ProgressOut::Jsonl {
        return Err(
            "burn: --json and --progress jsonl exclude each other (jsonl ends with the result)"
                .into(),
        );
    }
    if a.yes && a.confirm.is_none() {
        return Err("burn: --yes needs --confirm IDENTITY (the identity a dry run shows)".into());
    }
    if a.reload && !a.simulate {
        return Err(
            "burn: --reload re-reads the disc after a simulation; it needs --simulate".into(),
        );
    }
    if a.simulate && a.erase {
        return Err("burn: --simulate cannot erase; blank the disc first".into());
    }
    Ok(Some(a))
}

fn master_takes_value(flag: &str) -> bool {
    matches!(
        flag,
        "--iso-level"
            | "--udf"
            | "--volid"
            | "--publisher"
            | "--preparer"
            | "--application"
            | "--date"
            | "--boot-bios"
            | "--boot-efi"
            | "--boot-load-size"
            | "--hybrid"
            | "--mbr-code"
            | "--max-file-size"
            | "--oversize"
    )
}

/// Write speed in kB/s for `medium` from `max`, `Nx` or `Nk`.
pub fn speed_kbps(s: &str, medium: Medium) -> Result<Option<u32>, String> {
    if s == "max" {
        return Ok(None);
    }
    let bad = || format!("--speed '{s}': use max, a multiple like 16x, or kB/s like 1411k");
    if let Some(x) = s.strip_suffix(['x', 'X']) {
        let x: f64 = x.parse().map_err(|_| bad())?;
        if !(0.5..=100.0).contains(&x) {
            return Err(bad());
        }
        return Ok(Some((x * f64::from(medium.one_x_kbps())).round() as u32));
    }
    let k = s.strip_suffix(['k', 'K']).unwrap_or(s);
    k.parse::<u32>()
        .ok()
        .filter(|&k| k > 0)
        .map(Some)
        .ok_or_else(bad)
}

/// What `burn` reports (`--json`, and the last line of `--progress jsonl`).
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub tool: &'static str,
    pub version: &'static str,
    pub command: &'static str,
    pub device: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub action: Action,
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drive: Option<Probe>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub program: Option<Program>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<Plan>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Outcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verify: Option<VerifyReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    /// After `--reload`: the disc as the drive reports it once reloaded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_reload: Option<String>,
}

impl Report {
    fn new(a: &BurnArgs) -> Report {
        Report {
            tool: TOOL,
            version: VERSION,
            command: "burn",
            device: a.device.display().to_string(),
            source: a.source.as_ref().map(|s| s.display().to_string()),
            action: a.action,
            dry_run: !a.write,
            drive: None,
            identity: None,
            program: None,
            plan: None,
            outcome: None,
            verify: None,
            result: None,
            error: None,
            signal: None,
            after_reload: None,
        }
    }
}

fn options(a: &BurnArgs, p: &Probe) -> Result<Options, String> {
    Ok(Options {
        mode: a.mode,
        close: a.close,
        simulate: a.simulate,
        erase: a.erase,
        speed_kbps: match &a.speed {
            Some(s) => speed_kbps(s, p.medium)?,
            None => None,
        },
        append_at: a.append_at,
        bufe: !a.no_bufe,
        opc: !a.no_opc,
        write_offset: write_offset_for(a, p)?,
        ..Options::default()
    })
}

/// The program to burn and its data.
pub enum Source {
    Image(Box<Program>, Box<program::ImageData>),
    /// A mastered folder (its image in memory-light streaming form).
    Folder(Box<drivesalvage_master::Plan>),
}

/// Opens the source: an image file, or a folder mastered with `a.master`.
pub fn open_source(a: &BurnArgs, src: &Path) -> Result<(Source, Vec<String>), String> {
    let md = std::fs::metadata(src).map_err(|e| format!("{}: {e}", src.display()))?;
    if md.is_dir() {
        let mut words = vec![src.display().to_string(), "--dry-run".to_string()];
        words.extend(a.master.iter().cloned());
        let m =
            crate::master::parse_master(&words)?.ok_or("burn: mastering options: help asked")?;
        let (plan, warnings, _) = crate::master::build(&m)?;
        return Ok((Source::Folder(Box::new(plan)), warnings));
    }
    if !a.master.is_empty() {
        return Err(format!(
            "burn: unknown option '{}' (mastering options apply to a folder source)",
            a.master[0]
        ));
    }
    if !md.is_file() {
        return Err(format!(
            "{} is not a regular file or a folder",
            src.display()
        ));
    }
    let img = drivesalvage_formats::open(src).map_err(|e| format!("{}: {e}", src.display()))?;
    let notes = img.notes.clone();
    let (p, d) = program::from_image(&img).map_err(|e| e.message)?;
    Ok((Source::Image(Box::new(p), Box::new(d)), notes))
}

/// The source lies on the target: the same device node, or a file system
/// mounted from it.
#[cfg(unix)]
pub fn on_target(source: &Path, device: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let (Ok(s), Ok(d)) = (std::fs::metadata(source), std::fs::metadata(device)) else {
        return false;
    };
    let rdev = d.rdev();
    if rdev == 0 {
        return std::fs::canonicalize(source).ok() == std::fs::canonicalize(device).ok();
    }
    s.rdev() == rdev || s.dev() == rdev
}

#[cfg(not(unix))]
pub fn on_target(_source: &Path, _device: &Path) -> bool {
    false
}

fn render_plan(text: &mut String, p: &Probe, plan: Option<&Plan>, program: Option<&Program>) {
    let _ = writeln!(text, "Drive:    {}", p.describe());
    let _ = writeln!(text, "Identity: {}", p.identity());
    if !p.write_speeds.is_empty() {
        let s: Vec<String> = p.write_speeds.iter().map(|k| format!("{k}")).collect();
        let _ = writeln!(text, "Speeds:   {} kB/s", s.join(", "));
    }
    if let Some(pr) = program {
        for t in &pr.tracks {
            let _ = writeln!(
                text,
                "Track {:2}: {:?}, {} blocks{}{}",
                t.number,
                t.kind,
                t.blocks,
                if t.pregap > 0 {
                    format!(", pregap {}", t.pregap)
                } else {
                    String::new()
                },
                t.title
                    .as_ref()
                    .map(|s| format!(", \"{s}\""))
                    .unwrap_or_default()
            );
        }
    }
    if let Some(pl) = plan {
        let _ = writeln!(
            text,
            "Plan:     {:?}{}, {} blocks of {} free, close: {:?}{}{}",
            pl.strategy,
            match pl.prepare {
                Prepare::None => String::new(),
                Prepare::Blank { full } =>
                    format!(" after {} blank", if full { "full" } else { "minimal" }),
                Prepare::Format { format_type } => format!(" after format {format_type:02x}h"),
            },
            pl.write_blocks,
            pl.free_blocks,
            pl.close,
            if pl.simulate { ", SIMULATION" } else { "" },
            if pl.cdtext { ", CD-TEXT" } else { "" }
        );
        for n in &pl.notes {
            let _ = writeln!(text, "Note:     {n}");
        }
    }
}

/// Probes and plans on an open (read-only) transport: what `burn` would do.
pub fn check_on<T: Transport + ?Sized>(
    a: &BurnArgs,
    t: &mut T,
    program: Option<&Program>,
) -> Result<(Probe, Option<Plan>), String> {
    let p = probe::probe(t).map_err(|e| e.message)?;
    let plan = match (a.action, program) {
        (Action::Burn, Some(pr)) => {
            Some(plan::plan(&p, pr, &options(a, &p)?).map_err(|e| e.message)?)
        }
        (Action::Blank { .. }, _) => {
            if !p.medium.blankable() {
                return Err(format!(
                    "a {} cannot be blanked (CD-RW and DVD-RW can)",
                    p.medium.name()
                ));
            }
            None
        }
        (Action::Format, _) => {
            if p.medium.format_type().is_none() {
                return Err(format!(
                    "a {} is not formatted (DVD+RW, DVD-RAM, BD-RE and DVD-RW can be)",
                    p.medium.name()
                ));
            }
            None
        }
        _ => None,
    };
    Ok((p, plan))
}

/// Checks a typed or given confirmation against the probed identity.
pub fn confirm(p: &Probe, given: &str) -> Result<(), String> {
    if given.trim() == p.identity() {
        Ok(())
    } else {
        Err(format!(
            "confirmation '{}' does not match the drive and medium '{}'; nothing written",
            given.trim(),
            p.identity()
        ))
    }
}

/// The write itself on a transport opened for burning: probes again (the
/// identity must still be `identity`), then burns (or blanks, or formats)
/// and verifies. `sink` receives every event.
#[allow(clippy::too_many_arguments)]
pub fn write_on<T: Transport + ?Sized>(
    a: &BurnArgs,
    t: &mut T,
    identity: &str,
    program: Option<&Program>,
    data: Option<&mut dyn ProgramData>,
    stop: &AtomicBool,
    sink: &mut dyn FnMut(Event),
    r: &mut Report,
) -> Result<(), String> {
    let p = probe::probe(t).map_err(|e| e.message)?;
    if p.identity() != identity {
        return Err(format!(
            "the drive and medium are now '{}', not the confirmed '{identity}' (was the disc \
             changed?); nothing written",
            p.identity()
        ));
    }
    let o = options(a, &p)?;
    let pol = Policy::WriteMedium;
    match a.action {
        Action::Info => Ok(()),
        Action::Blank { full } => {
            exec::blank(t, pol, full, &o, sink).map_err(|e| e.message)?;
            r.result = Some(format!(
                "blanked: {}",
                probe::probe(t).map_err(|e| e.message)?.describe()
            ));
            Ok(())
        }
        Action::Format => {
            let ty = p.medium.format_type().ok_or("not formattable")?;
            exec::format(t, pol, ty, &o, sink).map_err(|e| e.message)?;
            r.result = Some(format!(
                "formatted: {}",
                probe::probe(t).map_err(|e| e.message)?.describe()
            ));
            Ok(())
        }
        Action::Burn => {
            let (Some(program), Some(data)) = (program, data) else {
                return Err("burn: no source".into());
            };
            let out =
                exec::burn(t, pol, program, &mut *data, &o, stop, sink).map_err(|e| e.message)?;
            let mut result = out.state.clone();
            if a.verify && out.completed && !out.simulated {
                let offsets = audio_offsets(a, &p, &out.plan);
                let v = verify::verify_with(t, &mut *data, &out.tracks, 32, stop, sink, &offsets)
                    .map_err(|e| e.message)?;
                result.push_str(&if v.ok {
                    format!(
                        "; verified: every block matches the source{}",
                        v.audio_shift.map(|s| shift_words(&s)).unwrap_or_default()
                    )
                } else if v.cancelled {
                    "; verification stopped".to_string()
                } else {
                    let bad: u64 = v.tracks.iter().map(|t| t.mismatched + t.unreadable).sum();
                    format!(
                        "; VERIFY FAILED: {bad} block(s) differ or do not read{}",
                        if v.bad_files.is_empty() {
                            String::new()
                        } else {
                            format!(" ({} file(s) affected)", v.bad_files.len())
                        }
                    )
                });
                r.verify = Some(v);
            }
            r.result = Some(result);
            if let Some(e) = &out.error {
                r.error = Some(e.clone());
            }
            r.outcome = Some(out);
            Ok(())
        }
    }
}

/// How the audio was found against the source, for the result line.
pub fn shift_words(s: &verify::AudioShift) -> String {
    match s.corrected_samples {
        Some(0) => format!(
            " (audio sample-exact after read offset {:+})",
            s.read_offset.unwrap_or(0)
        ),
        Some(c) => format!(
            " (audio at a shift of {c:+} samples after read offset {:+}: a write offset is not \
             corrected)",
            s.read_offset.unwrap_or(0)
        ),
        None => format!(
            " (audio at a raw shift of {:+} samples; the read offset is not known)",
            s.raw_samples
        ),
    }
}

/// Exit status of a finished report.
pub fn exit_code(a: &BurnArgs, r: &Report) -> u8 {
    if let Some(s) = r.signal {
        return 128u8.saturating_add(u8::try_from(s).unwrap_or(0));
    }
    if r.error.is_some() {
        return 1;
    }
    match (&r.outcome, &r.verify) {
        (Some(o), _) if !o.completed => 1,
        (Some(o), None) if a.verify && !o.simulated => u8::from(!o.completed),
        (_, Some(v)) => u8::from(!v.ok),
        _ => 0,
    }
}

fn report(a: &BurnArgs, r: &Report, text: String, code: u8) -> Done {
    if a.json {
        Done {
            out: to_json(r),
            err: String::new(),
            code,
        }
    } else if a.progress == ProgressOut::Jsonl {
        let mut v = serde_json::to_value(r).unwrap_or_default();
        v["type"] = "result".into();
        Done {
            out: v.to_string(),
            err: if code != 0 { text } else { String::new() },
            code,
        }
    } else if code == 0 {
        Done::ok(text)
    } else {
        Done {
            out: String::new(),
            err: text,
            code,
        }
    }
}

fn fail(a: &BurnArgs, mut r: Report, mut text: String, e: String) -> Done {
    let _ = write!(text, "Refused: {e}");
    r.error = Some(e);
    report(a, &r, text, 1)
}

/// Prints events as the progress mode asks (text at most once a second).
pub fn event_printer(mode: ProgressOut) -> impl FnMut(Event) {
    let mut last: Option<Instant> = None;
    move |e: Event| match mode {
        ProgressOut::None => {}
        ProgressOut::Jsonl => {
            println!("{}", serde_json::json!({"type": "progress", "progress": e}));
            let _ = std::io::stdout().flush();
        }
        ProgressOut::Text => match &e {
            Event::Phase { phase, detail } => eprintln!("{phase}: {detail}"),
            Event::Note { message } => eprintln!("note: {message}"),
            Event::Progress { phase, done, total } => {
                let due =
                    last.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) || done == total;
                if due {
                    last = Some(Instant::now());
                    let pct = if *total > 0 {
                        *done as f64 * 100.0 / *total as f64
                    } else {
                        100.0
                    };
                    eprintln!("{phase}: {pct:.1}% ({done} of {total})");
                }
            }
        },
    }
}

fn ask(p: &Probe, what: &str) -> Result<(), String> {
    eprint!("{what}\nType the identity '{}' to confirm: ", p.identity());
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|e| format!("cannot read the confirmation: {e}"))?;
    confirm(p, &line)
}

/// `burn ...`.
pub fn run(args: &[String]) -> Done {
    let a = match parse(args) {
        Ok(Some(a)) => a,
        Ok(None) => return Done::ok(crate::args::HELP.to_string()),
        Err(e) => return usage(e),
    };
    run_linux(&a)
}

#[cfg(not(target_os = "linux"))]
fn run_linux(a: &BurnArgs) -> Done {
    fail(
        a,
        Report::new(a),
        String::new(),
        "burning is only implemented on Linux".into(),
    )
}

#[cfg(target_os = "linux")]
fn run_linux(a: &BurnArgs) -> Done {
    let mut r = Report::new(a);
    let mut text = String::new();
    if let Some(src) = &a.source {
        if on_target(src, &a.device) {
            return fail(
                a,
                r,
                text,
                format!(
                    "{} is on {} itself: the source can never be the target",
                    src.display(),
                    a.device.display()
                ),
            );
        }
    }
    if a.write && a.action != Action::Info {
        // A desktop automount or audio CD view holding the drive makes the
        // burn fail with 'busy': say so before anything starts.
        crate::desktop::check_devices(std::slice::from_ref(&a.device), false);
    }
    let source = match &a.source {
        Some(s) if a.action == Action::Burn => match open_source(a, s) {
            Ok((src, notes)) => {
                for n in notes {
                    let _ = writeln!(text, "Source:   {n}");
                }
                Some(src)
            }
            Err(e) => return fail(a, r, text, e),
        },
        _ => None,
    };
    let folder_program: Option<Program> = match &source {
        Some(Source::Folder(m)) => Some(Program::single_data(
            m.sectors(),
            a.source
                .as_ref()
                .map_or(String::new(), |s| s.display().to_string()),
        )),
        _ => None,
    };
    let program: Option<&Program> = match &source {
        Some(Source::Image(p, _)) => Some(&**p),
        Some(Source::Folder(_)) => folder_program.as_ref(),
        None => None,
    };
    // Read-only: probe and plan.
    let (p, plan) = {
        let mut ro = match crate::optical::open_device(&a.device, a.timeout_s) {
            Ok(d) => d,
            Err(e) => return fail(a, r, text, e),
        };
        match check_on(a, &mut ro, program) {
            Ok(x) => x,
            Err(e) => return fail(a, r, text, e),
        }
    };
    render_plan(&mut text, &p, plan.as_ref(), program);
    r.identity = Some(p.identity());
    r.drive = Some(p.clone());
    r.program = program.cloned();
    r.plan = plan.clone();
    if a.action == Action::Info {
        return report(a, &r, text, 0);
    }
    let erases = match a.action {
        Action::Blank { .. } | Action::Format => true,
        _ => plan.as_ref().is_some_and(plan::destroys_data),
    };
    if erases && !a.erase {
        return fail(a, r, text, "this erases the disc: add --erase".into());
    }
    if !a.write {
        let _ = write!(
            text,
            "Dry run: nothing written. Add --write --confirm '{}'{} to {}.",
            p.identity(),
            if erases { " --erase" } else { "" },
            match a.action {
                Action::Blank { .. } => "blank it",
                Action::Format => "format it",
                _ => "burn",
            }
        );
        return report(a, &r, text, 0);
    }
    let what = format!(
        "{} the {} in {} ({}).",
        match a.action {
            Action::Blank { .. } => "ERASE (blank)",
            Action::Format => "ERASE (format)",
            _ if erases => "ERASE and write",
            _ if a.simulate => "Simulate writing",
            _ => "Write",
        },
        p.medium.name(),
        a.device.display(),
        p.describe()
    );
    let confirmed = match &a.confirm {
        Some(c) => confirm(&p, c),
        None if !a.json
            && a.progress != ProgressOut::Jsonl
            && std::io::stdin().is_terminal()
            && std::io::stderr().is_terminal() =>
        {
            eprint!("{text}");
            text.clear();
            ask(&p, &what)
        }
        None => Err(format!(
            "not confirmed: pass --confirm '{}' (the drive and medium) to write without a prompt",
            p.identity()
        )),
    };
    if let Err(e) = confirmed {
        return fail(a, r, text, e);
    }
    let stop = match drivesalvage_image::signal::install() {
        Ok(s) => s,
        Err(e) => {
            return fail(
                a,
                r,
                text,
                format!("cannot install the signal handlers: {e}"),
            )
        }
    };
    // ECC augmentation of an ISO image to fill the disc.
    let mut augmented: Option<(Program, program::ImageData)> = None;
    if let (Some(out), Some(src)) = (&a.ecc, &a.source) {
        match augment(a, src, out, &p, stop) {
            Ok((pr, d, line)) => {
                let _ = writeln!(text, "{line}");
                augmented = Some((pr, d));
            }
            Err(e) => return fail(a, r, text, e),
        }
    }
    let mut dev = match drivesalvage_transport::linux::LinuxDevice::open_for_burning(
        &a.device,
        Policy::WriteMedium,
    ) {
        Ok(d) => d,
        Err(e) => {
            let hint = if e.kind() == std::io::ErrorKind::PermissionDenied {
                " (needs read-write access: the cdrom group, or root)"
            } else {
                ""
            };
            return fail(
                a,
                r,
                text,
                format!("cannot open {} for burning: {e}{hint}", a.device.display()),
            );
        }
    };
    dev.set_timeout_ms(a.timeout_s.saturating_mul(1000));
    let mut sink = event_printer(a.progress);
    let identity = p.identity();
    let res = match (&mut augmented, source) {
        (Some((pr, d)), _) => write_on(
            a,
            &mut dev,
            &identity,
            Some(pr),
            Some(d),
            stop,
            &mut sink,
            &mut r,
        ),
        (None, Some(Source::Image(pr, mut d))) => write_on(
            a,
            &mut dev,
            &identity,
            Some(&*pr),
            Some(&mut *d),
            stop,
            &mut sink,
            &mut r,
        ),
        (None, Some(Source::Folder(m))) => match StreamData::new(m.reader()) {
            Ok(mut d) => write_on(
                a,
                &mut dev,
                &identity,
                folder_program.as_ref(),
                Some(&mut d),
                stop,
                &mut sink,
                &mut r,
            ),
            Err(e) => Err(e.message),
        },
        (None, None) => write_on(a, &mut dev, &identity, None, None, stop, &mut sink, &mut r),
    };
    drop(dev);
    if let Err(e) = res {
        return fail(a, r, text, e);
    }
    if a.reload && r.outcome.as_ref().is_some_and(|o| o.simulated) {
        r.after_reload = Some(reload_and_probe(a));
    }
    if stop.load(Ordering::SeqCst) {
        r.signal = drivesalvage_image::signal::received();
    }
    if let Some(o) = &r.outcome {
        for n in &o.notes {
            let _ = writeln!(text, "Note:     {n}");
        }
    }
    if let Some(v) = &r.verify {
        for t in &v.tracks {
            let _ = writeln!(
                text,
                "Verify:   track {} sha256 {} ({}), {} differ, {} unreadable",
                t.number,
                t.disc_sha256,
                if t.mismatched + t.unreadable > 0 {
                    "DIFFERS"
                } else if t.disc_sha256 == t.source_sha256 {
                    "matches"
                } else {
                    "matches at the shift; edges shifted out"
                },
                t.mismatched,
                t.unreadable
            );
        }
        if let Some(s) = &v.audio_shift {
            let _ = writeln!(
                text,
                "Audio:    raw shift {:+} samples (expected {:+}{}){}; write offset corrected: {:+}",
                s.raw_samples,
                s.expected_raw_samples,
                if s.detected { "" } else { ", not found in the audio" },
                s.corrected_samples
                    .map(|c| format!(", {c:+} after read offset {:+}", s.read_offset.unwrap_or(0)))
                    .unwrap_or_default(),
                s.write_offset_applied
            );
        }
        for n in &v.notes {
            let _ = writeln!(text, "Note:     {n}");
        }
        for f in &v.bad_files {
            let _ = writeln!(text, "Bad file: {f}");
        }
    }
    if let Some(e) = &r.error {
        let _ = writeln!(text, "Error:    {e}");
    }
    if let Some(d) = &r.after_reload {
        let _ = writeln!(text, "Reloaded: {d}");
    }
    let _ = write!(text, "Result:   {}", r.result.clone().unwrap_or_default());
    let code = exit_code(a, &r);
    report(a, &r, text, code)
}

/// `--reload`: opens and closes the tray, waits for the drive and probes
/// the disc again (read-only), so the real state replaces the simulated one.
#[cfg(target_os = "linux")]
fn reload_and_probe(a: &BurnArgs) -> String {
    if let Err(e) = drivesalvage_transport::linux::reload_tray(&a.device) {
        return format!(
            "the tray could not be reloaded ({e}); eject and close it by hand, then run `burn {} \
             --info`",
            a.device.display()
        );
    }
    let mut ro = match crate::optical::open_device(&a.device, a.timeout_s) {
        Ok(d) => d,
        Err(e) => return format!("reloaded, but the drive could not be opened again: {e}"),
    };
    // A slot or tray needs a few seconds to spin the disc up again.
    if let Err(e) = probe::wait_ready(&mut ro, Duration::from_millis(500), 120, |_| {}) {
        return format!("reloaded, but the drive is not ready: {e}");
    }
    match probe::probe(&mut ro) {
        Ok(p) => p.describe(),
        Err(e) => format!("reloaded, but the probe failed: {e}"),
    }
}

/// Augments an ISO image with ECC to fill the disc (`--ecc OUT`), then opens
/// the result as the source.
#[cfg(target_os = "linux")]
fn augment(
    a: &BurnArgs,
    src: &Path,
    out: &Path,
    p: &Probe,
    stop: &AtomicBool,
) -> Result<(Program, program::ImageData, String), String> {
    if out.exists() && !a.force {
        return Err(format!("{} exists; --force replaces it", out.display()));
    }
    if !src.is_file() {
        return Err(
            "--ecc augments an ISO image file, not a folder (master it to an ISO first)".into(),
        );
    }
    let capacity = p.capacity.unwrap_or(p.free_blocks);
    let opts = drivesalvage_ecc::AugmentOptions {
        capacity_blocks: capacity,
        roots: None,
        min_roots: 8,
        max_roots: 170,
        creator: format!("{TOOL} {VERSION}"),
        overwrite: a.force,
    };
    let ctl = drivesalvage_ecc::Control {
        cancel: Some(stop),
        ..Default::default()
    };
    let rep =
        drivesalvage_ecc::augment(src, out, &opts, &ctl).map_err(|e| format!("--ecc: {e}"))?;
    let img = drivesalvage_formats::open(out).map_err(|e| format!("{}: {e}", out.display()))?;
    let (pr, d) = program::from_image(&img).map_err(|e| e.message)?;
    Ok((
        pr,
        d,
        format!(
            "ECC:      {} ({:.0}% redundancy, {} bytes added)",
            rep.output, rep.redundancy_percent, rep.ecc_bytes
        ),
    ))
}

#[cfg(test)]
mod tests;
