// SPDX-License-Identifier: GPL-3.0-or-later
//! `drivesalvage dv ...`: capture from DV/HDV camcorders over FireWire
//! (IEEE 1394), the engine is `drivesalvage-dv` on `drivesalvage-firewire`.
//!
//! Provenance: original code; it parses arguments and renders results. The
//! camcorder is reached only through `drivesalvage_firewire::Camcorder`,
//! whose compile-time allow-list and policy gate every AV/C command:
//! status queries are `Read`; PLAY/WIND and the output plug connection are
//! `TapeMotion` (policy `ReadOnlyWithTapeMotion`, used by `control`,
//! `capture` and `recover` only). Nothing that records exists in that path.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::Serialize;

use drivesalvage_core::Policy;
use drivesalvage_dv::capture::{self, CaptureOptions, CaptureReport, Event};
use drivesalvage_dv::convert::{self, ConvertOptions, ConvertReport, Deinterlace};
use drivesalvage_dv::info::{self, Info};
use drivesalvage_dv::recover::{self, RecoverOptions, RecoverReport};
use drivesalvage_dv::scene::SceneRules;
use drivesalvage_dv::synth::{SynthTape, TapeSpec};
use drivesalvage_firewire::avc::{self, SubunitEntry, TimeCode, UnitInfo};
use drivesalvage_firewire::cmp::PcrInfo;
use drivesalvage_firewire::sim::{SimBus, SimConfig};
use drivesalvage_firewire::{rom, Bus, Camcorder, NodeInfo};

use crate::{to_json, Done, TOOL, VERSION};

/// `--progress`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    Text,
    Jsonl,
    None,
}

/// Which camcorder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A FireWire node (`/dev/fwN`), or the only AV/C unit on the bus.
    Device(Option<String>),
    /// The simulated camcorder with a synthetic tape (`demo`, `damaged`, ...).
    Sim(String),
}

/// Transport commands of `dv control`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Play,
    Pause,
    Stop,
    Rewind,
    FastForward,
    Reverse,
    NextFrame,
    PrevFrame,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DvCmd {
    List {
        json: bool,
        source: Source,
    },
    Status {
        source: Source,
        json: bool,
    },
    Control {
        source: Source,
        what: Control,
        json: bool,
    },
    Capture {
        source: Source,
        o: Box<CaptureOptions>,
        progress: Progress,
        json: bool,
    },
    Recover {
        source: Source,
        dir: PathBuf,
        o: RecoverOptions,
        progress: Progress,
        json: bool,
    },
    Convert {
        input: PathBuf,
        o: ConvertOptions,
        progress: Progress,
        json: bool,
    },
    Info {
        path: PathBuf,
        json: bool,
    },
    Avi {
        src: PathBuf,
        dst: PathBuf,
        json: bool,
    },
}

pub const HELP: &str = "\
Usage:
    drivesalvage dv list [--sim PRESET] [--json]
    drivesalvage dv status [--device /dev/fwN | --sim PRESET] [--json]
    drivesalvage dv control play|pause|stop|rewind|ff|reverse|next-frame|prev-frame
                       [--device /dev/fwN | --sim PRESET] [--json]
    drivesalvage dv capture -o <DIR> [--from start|here] [--no-control]
                       [--channel N] [--max-blank S] [--max-time S]
                       [--split date,timecode,format,rec-start|none] [--date-gap S]
                       [--avi] [--device /dev/fwN | --sim PRESET]
                       [--progress text|jsonl|none] [--json]
    drivesalvage dv recover <DIR> [--passes N] [--preroll S] [--postroll S]
                       [--channel N] [--device /dev/fwN | --sim PRESET]
                       [--progress text|jsonl|none] [--json]
    drivesalvage dv convert <DIR|FILE.dv> [-o DIR] [--deinterlace bwdif|yadif|none]
                       [--crf N] [--preset P] [--audio-pair 1|2] [--ffmpeg PATH]
                       [--force] [--progress text|jsonl|none] [--json]
    drivesalvage dv info <FILE.dv|FILE.avi|FILE.m2t|DIR> [--json]
    drivesalvage dv avi <FILE.dv> -o <FILE.avi> [--json]

Commands:
    list     FireWire nodes, camcorders (vendor, model, AV/C subunits) and why a
             node cannot be opened (permissions, with the udev rule to fix it).
    status   Transport state, time code, cassette, output signal and plug.
    control  Move the tape (PLAY, PAUSE, STOP, rewind, fast forward, reverse,
             frame steps). Never RECORD: no recording command exists here.
    capture  Play the tape (from the start by default) into a new project
             folder: one raw .dv file per scene (split where the recording
             date/time jumps, the time code breaks, the format changes or
             recorded tape follows blank tape), named by recording date; a
             frame index, a work log; stops at the end of the recordings
             (--max-blank seconds of blank tape, default 10) or the tape.
             --no-control: press PLAY on the camera yourself; nothing but
             status queries is sent. HDV tapes are written as capture.m2t.
    recover  Re-read the damaged frames of a capture (dropouts, head clogs,
             frames lost on the bus) over several passes and keep, block by
             block, the best copy; frames only get better. Reports what was
             repaired and what stays damaged.
    convert  MP4 (H.264 + AAC) per scene through ffmpeg (optional): de-
             interlaced, aspect from the DV flags, recording date as
             creation_time. The .dv files stay the archive.
    info     Scenes, dates, time codes, audio mode and damage of a file or
             capture project.
    avi      Rewrap a raw .dv file as DV-AVI type 2 (OpenDML, >1 GiB).

Options:
    --device /dev/fwN   The camcorder's node (default: the only AV/C unit).
    --sim PRESET[:S]    A simulated camcorder (no hardware): demo, clean,
                        demo-ntsc, damaged, damaged-ntsc, hdv; S seconds per
                        scene (default 20).
    --from start|here   capture: rewind first (default), or start where the
                        tape is.
    --channel N         Listen on isochronous channel N without plug control.
    --force             convert: replace existing MP4 files.

The camera must be in VCR/PLAY mode with the cassette inserted. See
docs/DV-CAPTURE.md for hardware, permissions and a first-run checklist.
";

fn num<T: std::str::FromStr>(flag: &str, v: Option<&String>) -> Result<T, String> {
    let v = v.ok_or_else(|| format!("{flag} needs a value"))?;
    v.parse()
        .map_err(|_| format!("{flag}: invalid value '{v}'"))
}

fn parse_progress(v: Option<&String>) -> Result<Progress, String> {
    match v.map(String::as_str) {
        Some("text") => Ok(Progress::Text),
        Some("jsonl") => Ok(Progress::Jsonl),
        Some("none") => Ok(Progress::None),
        other => Err(format!(
            "--progress: expected text, jsonl or none, got {other:?}"
        )),
    }
}

fn parse_split(s: &str) -> Result<SceneRules, String> {
    let mut r = SceneRules::none();
    if s == "none" {
        return Ok(r);
    }
    for w in s.split(',') {
        match w.trim() {
            "date" => r.by_date = true,
            "timecode" | "tc" => r.by_timecode = true,
            "format" => r.by_format = true,
            "rec-start" => r.by_rec_start = true,
            other => {
                return Err(format!(
                    "--split: unknown rule '{other}' (date, timecode, format, rec-start, none)"
                ))
            }
        }
    }
    Ok(r)
}

fn parse_control(s: &str) -> Option<Control> {
    Some(match s {
        "play" => Control::Play,
        "pause" => Control::Pause,
        "stop" => Control::Stop,
        "rewind" | "rew" => Control::Rewind,
        "ff" | "fast-forward" => Control::FastForward,
        "reverse" => Control::Reverse,
        "next-frame" => Control::NextFrame,
        "prev-frame" | "previous-frame" => Control::PrevFrame,
        _ => return None,
    })
}

/// Parses the arguments after `dv`; `Ok(None)` for help.
pub fn parse(args: &[String]) -> Result<Option<DvCmd>, String> {
    let Some(cmd) = args.first().map(String::as_str) else {
        return Ok(None);
    };
    if matches!(cmd, "-h" | "--help" | "help") {
        return Ok(None);
    }
    let mut json = false;
    let mut device: Option<String> = None;
    let mut sim: Option<String> = None;
    let mut progress = Progress::Text;
    let mut out: Option<PathBuf> = None;
    let mut pos: Vec<String> = Vec::new();
    let mut cap = CaptureOptions::default();
    let mut from: Option<String> = None;
    let mut rec = RecoverOptions::default();
    let mut conv = ConvertOptions::default();
    let mut channel: Option<u8> = None;
    let mut it = args[1..].iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => return Ok(None),
            "--json" => json = true,
            "--device" => {
                device = Some(it.next().ok_or("--device needs a node (/dev/fwN)")?.clone())
            }
            "--sim" => {
                sim = Some(
                    it.next()
                        .ok_or("--sim needs a preset (demo, damaged, ...)")?
                        .clone(),
                )
            }
            "--progress" => progress = parse_progress(it.next())?,
            "-o" | "--out" => out = Some(PathBuf::from(it.next().ok_or("-o needs a path")?)),
            "--from" => from = Some(it.next().ok_or("--from needs start or here")?.clone()),
            "--no-control" => cap.control = false,
            "--channel" => {
                let c: u8 = num("--channel", it.next())?;
                if c > 63 {
                    return Err("--channel: 0..63".into());
                }
                channel = Some(c);
            }
            "--max-blank" => cap.max_blank_s = num("--max-blank", it.next())?,
            "--max-time" => cap.max_seconds = Some(num("--max-time", it.next())?),
            "--split" => cap.rules = parse_split(it.next().ok_or("--split needs rules")?)?,
            "--date-gap" => cap.rules.date_gap_s = num("--date-gap", it.next())?,
            "--avi" => cap.avi = true,
            "--passes" => rec.passes = num("--passes", it.next())?,
            "--preroll" => rec.preroll_s = num("--preroll", it.next())?,
            "--postroll" => rec.postroll_s = num("--postroll", it.next())?,
            "--deinterlace" => {
                let v = it
                    .next()
                    .ok_or("--deinterlace needs bwdif, yadif or none")?;
                conv.deinterlace =
                    Deinterlace::parse(v).ok_or_else(|| format!("--deinterlace: unknown '{v}'"))?;
            }
            "--crf" => conv.crf = num("--crf", it.next())?,
            "--preset" => conv.preset = it.next().ok_or("--preset needs a value")?.clone(),
            "--audio-pair" => {
                conv.audio_pair = num("--audio-pair", it.next())?;
                if !(1..=2).contains(&conv.audio_pair) {
                    return Err("--audio-pair: 1 or 2".into());
                }
            }
            "--ffmpeg" => {
                conv.ffmpeg = Some(PathBuf::from(it.next().ok_or("--ffmpeg needs a path")?))
            }
            "--force" => conv.force = true,
            s if s.starts_with('-') => return Err(format!("dv {cmd}: unknown option {s}")),
            s => pos.push(s.to_string()),
        }
    }
    if device.is_some() && sim.is_some() {
        return Err("--device and --sim exclude each other".into());
    }
    let source = match sim {
        Some(s) => {
            if TapeSpec::preset(&s).is_none() {
                return Err(format!("--sim: unknown preset '{s}' (demo, clean, demo-ntsc, damaged, damaged-ntsc, hdv[:SECONDS])"));
            }
            Source::Sim(s)
        }
        None => Source::Device(device),
    };
    let one = |what: &str| -> Result<PathBuf, String> {
        match pos.as_slice() {
            [p] => Ok(PathBuf::from(p)),
            [] => Err(format!("dv {cmd}: {what} is missing")),
            _ => Err(format!("dv {cmd}: unexpected argument {}", pos[1])),
        }
    };
    let none = || -> Result<(), String> {
        match pos.first() {
            Some(p) => Err(format!("dv {cmd}: unexpected argument {p}")),
            None => Ok(()),
        }
    };
    Ok(Some(match cmd {
        "list" => {
            none()?;
            DvCmd::List { json, source }
        }
        "status" => {
            none()?;
            DvCmd::Status { source, json }
        }
        "control" => {
            let w = match pos.as_slice() {
                [w] => w.as_str(),
                _ => return Err("dv control: one of play, pause, stop, rewind, ff, reverse, next-frame, prev-frame".into()),
            };
            let what = parse_control(w).ok_or_else(|| format!("dv control: unknown '{w}'"))?;
            DvCmd::Control { source, what, json }
        }
        "capture" => {
            none()?;
            cap.out = out.ok_or("dv capture: -o <DIR> (a new project folder) is required")?;
            cap.channel = channel;
            cap.from_start = match from.as_deref() {
                None => cap.control,
                Some("start") if !cap.control => {
                    return Err("--from start needs transport control (drop --no-control)".into())
                }
                Some("start") => true,
                Some("here") => false,
                Some(o) => return Err(format!("--from: start or here, not '{o}'")),
            };
            DvCmd::Capture {
                source,
                o: Box::new(cap),
                progress,
                json,
            }
        }
        "recover" => {
            rec.channel = channel;
            if rec.passes == 0 {
                return Err("--passes: at least 1".into());
            }
            DvCmd::Recover {
                source,
                dir: one("the project folder")?,
                o: rec,
                progress,
                json,
            }
        }
        "convert" => {
            conv.out = out;
            DvCmd::Convert {
                input: one("the project folder or .dv file")?,
                o: conv,
                progress,
                json,
            }
        }
        "info" => DvCmd::Info {
            path: one("the file or project folder")?,
            json,
        },
        "avi" => DvCmd::Avi {
            src: one("the .dv file")?,
            dst: out.ok_or("dv avi: -o <FILE.avi> is required")?,
            json,
        },
        other => return Err(format!("unknown dv command '{other}'")),
    }))
}

fn usage(e: String) -> Done {
    Done {
        out: String::new(),
        err: format!("{e}\n(see drivesalvage dv --help)"),
        code: 2,
    }
}

fn long_running(c: &DvCmd) -> Option<Progress> {
    match c {
        DvCmd::Capture { progress, .. }
        | DvCmd::Recover { progress, .. }
        | DvCmd::Convert { progress, .. } => Some(*progress),
        _ => None,
    }
}

/// The command line: Ctrl-C ends a capture, recovery or conversion cleanly
/// (the project is saved); progress goes to standard error (text) or
/// standard output (`--progress jsonl`).
pub fn run(args: &[String]) -> Done {
    let parsed = parse(args);
    let lr = parsed
        .as_ref()
        .ok()
        .and_then(|c| c.as_ref())
        .and_then(long_running);
    if lr.is_some() {
        #[cfg(target_os = "linux")]
        let _ = drivesalvage_transport::linux::catch_sigint();
    }
    let mut live = std::io::stdout();
    let mut err = std::io::stderr();
    let sink: &mut dyn Write = if lr == Some(Progress::Jsonl) {
        &mut live
    } else {
        &mut err
    };
    run_with(args, &sigint, sink)
}

fn sigint() -> bool {
    #[cfg(target_os = "linux")]
    {
        drivesalvage_transport::linux::sigint_received()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Any `dv` command in process: `stop` ends a capture, recovery or
/// conversion cleanly; `live` receives its progress. For the desktop app.
pub fn run_with(args: &[String], stop: &dyn Fn() -> bool, live: &mut dyn Write) -> Done {
    match parse(args) {
        Ok(None) => Done::ok(HELP.into()),
        Ok(Some(c)) => exec(c, stop, live),
        Err(e) => usage(e),
    }
}

fn exec(c: DvCmd, stop: &dyn Fn() -> bool, live: &mut dyn Write) -> Done {
    match c {
        DvCmd::List { json, source } => list(&source, json),
        DvCmd::Status { source, json } => {
            with_camera(&source, Policy::ReadOnly, &mut |cam| status(cam, json))
        }
        DvCmd::Control { source, what, json } => {
            with_camera(&source, Policy::ReadOnlyWithTapeMotion, &mut |cam| {
                control(cam, what, json)
            })
        }
        DvCmd::Capture {
            source,
            o,
            progress,
            json,
        } => with_camera(&source, Policy::ReadOnlyWithTapeMotion, &mut |cam| {
            capture_cmd(cam, &o, progress, json, stop, live)
        }),
        DvCmd::Recover {
            source,
            dir,
            o,
            progress,
            json,
        } => {
            if !dir.join(drivesalvage_dv::project::PROJECT_FILE).exists() {
                return Done::fail(format!(
                    "{} is not a capture project (no project.json)",
                    dir.display()
                ));
            }
            with_camera(&source, Policy::ReadOnlyWithTapeMotion, &mut |cam| {
                recover_cmd(cam, &dir, &o, progress, json, stop, live)
            })
        }
        DvCmd::Convert {
            input,
            o,
            progress,
            json,
        } => convert_cmd(&input, &o, progress, json, stop, live),
        DvCmd::Info { path, json } => info_cmd(&path, json, stop),
        DvCmd::Avi { src, dst, json } => avi_cmd(&src, &dst, json, stop),
    }
}

// ------------------------------------------------------------------ devices

/// udev rule giving the `video` group access to AV/C units (specifier
/// 00A02Dh, version 01xxxxh: IEEE 1394 Trade Association AV/C).
pub const UDEV_RULE: &str =
    r#"SUBSYSTEM=="firewire", ATTR{units}=="*0x00a02d:0x01*", GROUP="video", MODE="0660""#;

fn sim_session() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(1, |d| (d.as_secs() % 1_000_000) as u32)
}

type CamFn<'a> = dyn FnMut(&mut Camcorder<'_, dyn Bus>) -> Done + 'a;

fn with_camera(source: &Source, policy: Policy, f: &mut CamFn<'_>) -> Done {
    match source {
        Source::Sim(preset) => {
            let Some(spec) = TapeSpec::preset(preset) else {
                return Done::fail(format!("unknown simulation preset {preset}"));
            };
            let mut bus = SimBus::new(
                SimConfig {
                    session: sim_session(),
                    ..SimConfig::default()
                },
                Box::new(SynthTape::new(spec)),
            );
            let node = match bus.nodes() {
                Ok(n) => n.into_iter().find(|n| !n.local),
                Err(e) => return Done::fail(e.to_string()),
            };
            let Some(node) = node else {
                return Done::fail("the simulated bus has no camcorder");
            };
            let mut cam = Camcorder::new(&mut bus as &mut dyn Bus, node, policy);
            f(&mut cam)
        }
        Source::Device(path) => real_camera(path.as_deref(), policy, f),
    }
}

#[cfg(target_os = "linux")]
fn real_camera(path: Option<&str>, policy: Policy, f: &mut CamFn<'_>) -> Done {
    use drivesalvage_firewire::linux::LinuxBus;
    let mut bus = LinuxBus::open();
    let nodes = match bus.nodes() {
        Ok(n) => n,
        Err(e) => return Done::fail(format!("FireWire: {e}")),
    };
    let node = match path {
        Some(p) => match nodes.iter().find(|n| n.path == p) {
            Some(n) if n.local => {
                return Done::fail(format!(
                    "{p} is the FireWire controller itself, not the camcorder; see dv list"
                ))
            }
            Some(n) => n.clone(),
            None => {
                return Done::fail(format!(
                    "{p} cannot be opened or is not a FireWire node.\n{}",
                    access_hints().join("\n")
                ))
            }
        },
        None => {
            let cams: Vec<&NodeInfo> = nodes
                .iter()
                .filter(|n| !n.local && rom::parse(&n.rom).is_avc())
                .collect();
            match cams.as_slice() {
                [n] => (*n).clone(),
                [] => {
                    return Done::fail(format!(
                        "no AV/C camcorder found on the FireWire bus.\n{}",
                        access_hints().join("\n")
                    ))
                }
                many => {
                    let names: Vec<&str> = many.iter().map(|n| n.path.as_str()).collect();
                    return Done::fail(format!(
                        "several AV/C units ({}); choose one with --device",
                        names.join(", ")
                    ));
                }
            }
        }
    };
    let mut cam = Camcorder::new(&mut bus as &mut dyn Bus, node, policy);
    f(&mut cam)
}

#[cfg(not(target_os = "linux"))]
fn real_camera(_: Option<&str>, _: Policy, _: &mut CamFn<'_>) -> Done {
    Done::fail(
        "FireWire capture is supported on Linux only (firewire-ohci); --sim works everywhere",
    )
}

/// Why no camcorder can be used, and what to do.
#[cfg(target_os = "linux")]
pub fn access_hints() -> Vec<String> {
    let scan = drivesalvage_firewire::linux::scan();
    let mut v = Vec::new();
    if scan.is_empty() {
        v.push(
            "No /dev/fw* nodes: no FireWire controller is active. Install a FireWire card (TI or VIA chipset), \
             check `lsmod | grep firewire_ohci` and `dmesg | grep -i firewire`."
                .into(),
        );
        return v;
    }
    let remote: Vec<_> = scan.iter().filter(|n| n.is_local != Some(true)).collect();
    if remote.is_empty() {
        v.push(
            "Only the controller is on the bus: connect the camcorder (4-pin DV port to the card's 6-pin port), \
             switch it on in VCR/PLAY mode with a cassette inserted."
                .into(),
        );
    }
    for n in &scan {
        if let Some(e) = &n.open_error {
            v.push(format!(
                "{}: {e} (owner uid {}, group {}, mode {})",
                n.path, n.owner_uid, n.group, n.mode
            ));
        }
    }
    if scan.iter().any(|n| {
        n.open_error
            .as_deref()
            .is_some_and(|e| e.contains("ermission"))
    }) {
        v.push(format!(
            "Permission denied: add yourself to the video group (`sudo usermod -aG video $USER`, then log in again) \
             and make sure AV/C units belong to it, e.g. /etc/udev/rules.d/60-drivesalvage-dv.rules:\n    {UDEV_RULE}\n\
             then `sudo udevadm control --reload && sudo udevadm trigger` and replug the camera."
        ));
    }
    v
}

#[cfg(not(target_os = "linux"))]
pub fn access_hints() -> Vec<String> {
    vec!["FireWire capture is supported on Linux only".into()]
}

// --------------------------------------------------------------------- list

#[derive(Serialize)]
struct CameraOut {
    path: String,
    guid: String,
    vendor: Option<String>,
    model: Option<String>,
    avc: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    unit: Option<UnitInfo>,
    subunits: Vec<SubunitEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize)]
struct ListOut {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    #[cfg(target_os = "linux")]
    nodes: Vec<drivesalvage_firewire::linux::NodeScan>,
    cameras: Vec<CameraOut>,
    hints: Vec<String>,
    udev_rule: &'static str,
}

fn describe_camera(cam: &mut Camcorder<'_, dyn Bus>) -> CameraOut {
    let r = rom::parse(&cam.node().rom);
    let mut c = CameraOut {
        path: cam.node().path.clone(),
        guid: r.guid.clone(),
        vendor: r.vendor_name.clone(),
        model: r.model_name.clone(),
        avc: r.is_avc(),
        unit: None,
        subunits: Vec::new(),
        error: None,
    };
    match cam.unit_info() {
        Ok(u) => c.unit = u,
        Err(e) => c.error = Some(e.to_string()),
    }
    if let Ok(s) = cam.subunits() {
        c.subunits = s;
    }
    c
}

fn list(source: &Source, json: bool) -> Done {
    let mut cameras = Vec::new();
    let mut hints = Vec::new();
    #[cfg(target_os = "linux")]
    let mut nodes = Vec::new();
    match source {
        Source::Sim(_) => {
            let d = with_camera(source, Policy::ReadOnly, &mut |cam| {
                cameras.push(describe_camera(cam));
                Done::ok(String::new())
            });
            if d.code != 0 {
                return d;
            }
        }
        Source::Device(_) => {
            #[cfg(target_os = "linux")]
            {
                use drivesalvage_firewire::linux::LinuxBus;
                nodes = drivesalvage_firewire::linux::scan();
                let mut bus = LinuxBus::open();
                let found = bus.nodes().unwrap_or_default();
                for n in found.into_iter().filter(|n| !n.local) {
                    let mut cam = Camcorder::new(&mut bus as &mut dyn Bus, n, Policy::ReadOnly);
                    cameras.push(describe_camera(&mut cam));
                }
            }
            if cameras.iter().all(|c| !c.avc) {
                hints = access_hints();
            }
        }
    }
    let o = ListOut {
        tool: TOOL,
        version: VERSION,
        command: "dv list",
        #[cfg(target_os = "linux")]
        nodes,
        cameras,
        hints,
        udev_rule: UDEV_RULE,
    };
    if json {
        return Done::ok(to_json(&o));
    }
    let mut s = String::new();
    #[cfg(target_os = "linux")]
    for n in &o.nodes {
        s += &format!(
            "{}  {}  {}:{} {}  {}{}\n",
            n.path,
            if n.is_local == Some(true) {
                "controller"
            } else {
                "device"
            },
            n.owner_uid,
            n.group,
            n.mode,
            [n.sysfs_vendor.as_deref(), n.sysfs_model.as_deref()]
                .iter()
                .flatten()
                .copied()
                .collect::<Vec<_>>()
                .join(" "),
            n.open_error
                .as_deref()
                .map(|e| format!("  ({e})"))
                .unwrap_or_default()
        );
    }
    for c in &o.cameras {
        s += &format!(
            "camcorder {}: {} {} (GUID {}){}\n",
            c.path,
            c.vendor.as_deref().unwrap_or("?"),
            c.model.as_deref().unwrap_or("?"),
            c.guid,
            if c.avc { "" } else { ", not an AV/C unit" }
        );
        for su in &c.subunits {
            s += &format!("    subunit: {}\n", su.name);
        }
        if let Some(e) = &c.error {
            s += &format!("    error: {e}\n");
        }
    }
    if o.cameras.is_empty() {
        s += "no camcorder found\n";
    }
    for h in &o.hints {
        s += &format!("{h}\n");
    }
    Done::ok(s)
}

// ------------------------------------------------------------------- status

#[derive(Serialize)]
struct StatusOut {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    camera: CameraOut,
    transport: Option<String>,
    timecode: Option<TimeCode>,
    cassette: Option<bool>,
    output_signal: Option<String>,
    output_plug: Option<PcrInfo>,
    notes: Vec<String>,
}

fn status(cam: &mut Camcorder<'_, dyn Bus>, json: bool) -> Done {
    let camera = describe_camera(cam);
    let mut notes = Vec::new();
    let mut note = |what: &str, e: &dyn std::fmt::Display| notes.push(format!("{what}: {e}"));
    let transport = match cam.transport_state() {
        Ok(s) => s.map(|s| s.describe()),
        Err(e) => {
            note("transport state", &e);
            None
        }
    };
    let timecode = cam.time_code().unwrap_or_else(|e| {
        note("time code", &e);
        None
    });
    let cassette = match cam.medium_info() {
        Ok(m) => m.and_then(|m| m.tape_present()),
        Err(e) => {
            note("medium info", &e);
            None
        }
    };
    let output_signal = cam
        .output_signal_mode()
        .ok()
        .flatten()
        .map(|m| avc::signal_mode_name(m).to_string());
    let output_plug = cam.read_opcr(0).ok().map(|p| p.describe());
    let o = StatusOut {
        tool: TOOL,
        version: VERSION,
        command: "dv status",
        camera,
        transport,
        timecode,
        cassette,
        output_signal,
        output_plug,
        notes,
    };
    if json {
        return Done::ok(to_json(&o));
    }
    let mut s = format!(
        "{} {} at {} (GUID {})\n",
        o.camera.vendor.as_deref().unwrap_or("?"),
        o.camera.model.as_deref().unwrap_or("?"),
        o.camera.path,
        o.camera.guid
    );
    s += &format!(
        "  transport:     {}\n",
        o.transport.as_deref().unwrap_or("not reported")
    );
    s += &format!(
        "  time code:     {}\n",
        o.timecode
            .map(|t| t.to_string())
            .unwrap_or_else(|| "not reported".into())
    );
    s += &format!(
        "  cassette:      {}\n",
        match o.cassette {
            Some(true) => "inserted",
            Some(false) => "none",
            None => "not reported",
        }
    );
    s += &format!(
        "  output signal: {}\n",
        o.output_signal.as_deref().unwrap_or("not reported")
    );
    if let Some(p) = &o.output_plug {
        s += &format!(
            "  output plug:   {}\n",
            serde_json::to_string(p).unwrap_or_default()
        );
    }
    for n in &o.notes {
        s += &format!("  note: {n}\n");
    }
    Done::ok(s)
}

// ------------------------------------------------------------------ control

fn control(cam: &mut Camcorder<'_, dyn Bus>, what: Control, json: bool) -> Done {
    let r = match what {
        Control::Play => cam.play(),
        Control::Pause => cam.pause(),
        Control::Stop => cam.stop(),
        Control::Rewind => cam.rewind(),
        Control::FastForward => cam.fast_forward(),
        Control::Reverse => cam.reverse(),
        Control::NextFrame => cam.next_frame(),
        Control::PrevFrame => cam.previous_frame(),
    };
    if let Err(e) = r {
        return Done::fail(format!("dv control: {e}"));
    }
    let state = cam.transport_state().ok().flatten().map(|s| s.describe());
    let log = cam.take_log();
    if json {
        #[derive(Serialize)]
        struct O<'a> {
            tool: &'static str,
            version: &'static str,
            command: &'static str,
            sent: &'a [drivesalvage_firewire::unit::LogEntry],
            transport: Option<String>,
        }
        return Done::ok(to_json(&O {
            tool: TOOL,
            version: VERSION,
            command: "dv control",
            sent: &log,
            transport: state,
        }));
    }
    let mut s = String::new();
    for e in log
        .iter()
        .filter(|e| e.effect != drivesalvage_core::Effect::Read)
    {
        s += &format!("{}: {}\n", e.command, e.result);
    }
    s += &format!(
        "transport: {}\n",
        state.as_deref().unwrap_or("not reported")
    );
    Done::ok(s)
}

// ------------------------------------------------------- capture / recover

fn emit(live: &mut dyn Write, mode: Progress, e: &Event) {
    let _ = match mode {
        Progress::Jsonl => {
            let v = match e {
                Event::Progress { .. } => serde_json::json!({"type": "progress", "progress": e}),
                _ => serde_json::json!({"type": "event", "event": e}),
            };
            writeln!(live, "{v}")
        }
        Progress::Text => writeln!(live, "{}", event_line(e)),
        Progress::None => Ok(()),
    };
    let _ = live.flush();
}

fn event_line(e: &Event) -> String {
    match e {
        Event::Status { message } => message.clone(),
        Event::Warning { message } => format!("warning: {message}"),
        Event::Scene { n, file, cut, .. } => format!("scene {}: {file} ({})", n + 1, cut.describe()),
        Event::Progress {
            frames,
            seconds,
            timecode,
            rec,
            scene,
            damaged_frames,
            lost_blocks,
        } if timecode.is_none() && rec.is_none() => format!(
            "{frames} frames ({seconds:.0} s)  blank tape  damaged {damaged_frames}  lost blocks {lost_blocks}"
        ),
        Event::Progress {
            frames,
            seconds,
            timecode,
            rec,
            scene,
            damaged_frames,
            lost_blocks,
        } => format!(
            "{frames} frames ({seconds:.0} s)  scene {scene}  TC {}  {}  damaged {damaged_frames}  lost blocks {lost_blocks}",
            timecode.map(|t| t.to_string()).unwrap_or_else(|| "--:--:--:--".into()),
            rec.map(|r| r.to_string()).unwrap_or_default()
        ),
    }
}

fn finish<T: Serialize>(
    command: &'static str,
    r: &T,
    mode: Progress,
    json: bool,
    text: String,
    code: u8,
) -> Done {
    #[derive(Serialize)]
    struct O<'a, T> {
        tool: &'static str,
        version: &'static str,
        command: &'static str,
        result: &'a T,
    }
    let o = O {
        tool: TOOL,
        version: VERSION,
        command,
        result: r,
    };
    let out = if mode == Progress::Jsonl {
        let mut v = serde_json::to_value(&o).unwrap_or_default();
        v["type"] = "result".into();
        v.to_string()
    } else if json {
        to_json(&o)
    } else {
        text
    };
    Done {
        out,
        err: String::new(),
        code,
    }
}

fn render_capture(r: &CaptureReport) -> String {
    let mut s = format!(
        "captured {} frames ({:.1} s) into {} ({:?}, {}); {}\n",
        r.frames,
        r.seconds,
        r.project,
        r.kind,
        r.system.map_or("?", |s| s.name()),
        r.stopped_because
    );
    for sc in &r.scenes {
        s += &format!(
            "  {:>3}  {}  {} frames  {}  {}{}\n",
            sc.n + 1,
            sc.file,
            sc.frames,
            sc.rec_start
                .map(|d| d.to_string())
                .unwrap_or_else(|| "no date".into()),
            sc.aspect.map_or("", |a| a.name()),
            if sc.damaged_frames > 0 {
                format!("  {} damaged frames", sc.damaged_frames)
            } else {
                String::new()
            }
        );
    }
    s += &format!(
        "blank frames skipped: {}; damaged frames: {}; data blocks lost on the bus: {}\n",
        r.blank_frames, r.damaged_frames, r.lost_data_blocks
    );
    for f in &r.avi_files {
        s += &format!("  AVI: {f}\n");
    }
    for n in &r.notes {
        s += &format!("note: {n}\n");
    }
    if r.damaged_frames > 0 {
        s += &format!(
            "run `drivesalvage dv recover {}` to re-read the damaged frames\n",
            r.project
        );
    }
    s
}

fn capture_cmd(
    cam: &mut Camcorder<'_, dyn Bus>,
    o: &CaptureOptions,
    mode: Progress,
    json: bool,
    stop: &dyn Fn() -> bool,
    live: &mut dyn Write,
) -> Done {
    match capture::capture(cam, o, stop, &mut |e| emit(live, mode, &e)) {
        Ok(r) => {
            let text = render_capture(&r);
            finish("dv capture", &r, mode, json, text, 0)
        }
        Err(e) => Done::fail(format!("dv capture: {e}")),
    }
}

fn render_recover(r: &RecoverReport) -> String {
    let mut s = format!(
        "{}: {} passes; damaged frames {} -> {} ({} fully repaired, {} improved, {} blocks recovered); {}\n",
        r.project,
        r.passes_run,
        r.damaged_frames_before,
        r.damaged_frames_after,
        r.frames_fully_repaired,
        r.frames_improved,
        r.blocks_recovered,
        r.stopped_because
    );
    for g in &r.ranges {
        s += &format!(
            "  frames {}-{} (TC {}): damaged {} -> {}, bad blocks {} -> {}, read {} times\n",
            g.first,
            g.last,
            g.start_tc.as_deref().unwrap_or("?"),
            g.damaged_before,
            g.damaged_after,
            g.blocks_before,
            g.blocks_after,
            g.reads
        );
        for n in &g.notes {
            s += &format!("      {n}\n");
        }
    }
    if r.damaged_frames_after > 0 {
        s += "frames still damaged keep the camera's concealment; cleaning the heads and another \
              `dv recover` may help\n";
    }
    s
}

fn recover_cmd(
    cam: &mut Camcorder<'_, dyn Bus>,
    dir: &Path,
    o: &RecoverOptions,
    mode: Progress,
    json: bool,
    stop: &dyn Fn() -> bool,
    live: &mut dyn Write,
) -> Done {
    match recover::recover(cam, dir, o, stop, &mut |e| emit(live, mode, &e)) {
        Ok(r) => {
            let text = render_recover(&r);
            finish("dv recover", &r, mode, json, text, 0)
        }
        Err(e) => Done::fail(format!("dv recover: {e}")),
    }
}

// ------------------------------------------------------------------ convert

fn convert_cmd(
    input: &Path,
    o: &ConvertOptions,
    mode: Progress,
    json: bool,
    stop: &dyn Fn() -> bool,
    live: &mut dyn Write,
) -> Done {
    let jobs = match convert::plan(input, o) {
        Ok(j) => j,
        Err(e) => return Done::fail(format!("dv convert: {e}")),
    };
    let mut last = -1.0f64;
    let r: ConvertReport = match convert::convert(&jobs, o, stop, &mut |p| {
        let _ = match mode {
            Progress::Jsonl => writeln!(
                live,
                "{}",
                serde_json::json!({"type": "progress", "progress": p})
            ),
            Progress::Text if p.seconds_done - last >= 5.0 || p.seconds_done < last => {
                last = p.seconds_done;
                writeln!(
                    live,
                    "[{}/{}] {}: {:.0}/{:.0} s",
                    p.job, p.jobs, p.file, p.seconds_done, p.seconds_total
                )
            }
            _ => Ok(()),
        };
        let _ = live.flush();
    }) {
        Ok(r) => r,
        Err(e) => return Done::fail(format!("dv convert: {e}")),
    };
    let mut text = String::new();
    for f in &r.files {
        text += &match (&f.error, f.ok) {
            (_, true) => format!("{} -> {} ({:.1} MB)\n", f.src, f.dst, f.bytes as f64 / 1e6),
            (Some(e), _) => format!("{}: {e}\n", f.src),
            (None, false) => format!("{}: failed\n", f.src),
        };
    }
    text += &format!(
        "{} converted, {} skipped, {} failed{}\n",
        r.converted,
        r.skipped,
        r.failed,
        if r.stopped { " (stopped)" } else { "" }
    );
    let code = u8::from(r.failed > 0 || r.stopped);
    finish("dv convert", &r, mode, json, text, code)
}

// --------------------------------------------------------------- info / avi

fn render_info(i: &Info) -> String {
    match i {
        Info::Dv(d) => {
            let mut s = format!(
                "{} ({}): {} frames, {:.1} s, {}; {} scenes; {} blank, {} damaged frames ({} video blocks with errors, {} concealed; {} audio blocks)\n",
                d.path,
                d.container,
                d.frames,
                d.seconds,
                d.system.map_or("?", |s| s.name()),
                d.scenes.len(),
                d.blank_frames,
                d.damaged_frames,
                d.video_error_blocks,
                d.concealed_blocks,
                d.audio_error_blocks
            );
            for sc in &d.scenes {
                s += &format!(
                    "  {:>3}  frame {:>7}  {:>6} frames  {}  TC {}  {}  {}  {}\n",
                    sc.n + 1,
                    sc.first_frame,
                    sc.frames,
                    sc.rec_start.map(|r| r.to_string()).unwrap_or_else(|| "no date".into()),
                    sc.tc_start.map(|t| t.to_string()).unwrap_or_else(|| "?".into()),
                    sc.aspect.map_or("?", |a| a.name()),
                    sc.audio
                        .map(|a| format!("{} Hz {}-bit {} ch", a.rate, a.bits, a.channels))
                        .unwrap_or_else(|| "no audio".into()),
                    if sc.damaged_frames > 0 {
                        format!("{} damaged", sc.damaged_frames)
                    } else {
                        String::new()
                    }
                );
            }
            for n in &d.notes {
                s += &format!("note: {n}\n");
            }
            s
        }
        Info::Ts(t) => format!(
            "{}: MPEG-2 transport stream, {} packets, {} sync errors, {} continuity errors, PIDs {:?}{}\n",
            t.path,
            t.packets,
            t.bad_sync,
            t.cc_errors,
            t.pids,
            if t.trailing_bytes > 0 {
                format!(", {} trailing bytes", t.trailing_bytes)
            } else {
                String::new()
            }
        ),
        Info::Project(p) => {
            let mut s = format!(
                "{}: capture project, {} frames ({:.1} s), {} scenes, {} damaged frames, {} passes\n",
                p.path,
                p.frames,
                p.seconds,
                p.project.scenes.len(),
                p.damaged_frames,
                p.project.passes.len()
            );
            if !p.project.device.node.is_empty() {
                s += &format!(
                    "  device: {} {} (GUID {})\n",
                    p.project.device.vendor.as_deref().unwrap_or("?"),
                    p.project.device.model.as_deref().unwrap_or("?"),
                    p.project.device.guid
                );
            }
            for sc in &p.project.scenes {
                s += &format!(
                    "  {:>3}  {}  {} frames  {}  {}{}\n",
                    sc.n + 1,
                    sc.file,
                    sc.frames,
                    sc.rec_start.map(|d| d.to_string()).unwrap_or_else(|| "no date".into()),
                    sc.aspect.map_or("", |a| a.name()),
                    if sc.damaged_frames > 0 {
                        format!("  {} damaged", sc.damaged_frames)
                    } else {
                        String::new()
                    }
                );
            }
            for ps in &p.project.passes {
                s += &format!(
                    "  pass {} ({}): {} frames received, {} improved, {} blocks\n",
                    ps.n, ps.kind, ps.frames_received, ps.frames_improved, ps.blocks_improved
                );
            }
            s
        }
    }
}

fn info_cmd(path: &Path, json: bool, stop: &dyn Fn() -> bool) -> Done {
    match info::info(path, stop) {
        Ok(i) => {
            let text = render_info(&i);
            finish("dv info", &i, Progress::None, json, text, 0)
        }
        Err(e) => Done::fail(format!("dv info: {e}")),
    }
}

fn avi_cmd(src: &Path, dst: &Path, json: bool, stop: &dyn Fn() -> bool) -> Done {
    match capture::dv_to_avi(src, dst, drivesalvage_dv::avi::RIFF_LIMIT, stop) {
        Ok(st) => {
            let text = format!(
                "{} -> {}: {} frames, {} RIFF segments, {} bytes\n",
                src.display(),
                dst.display(),
                st.frames,
                st.riff_segments,
                st.bytes
            );
            finish("dv avi", &st, Progress::None, json, text, 0)
        }
        Err(e) => Done::fail(format!("dv avi: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses() {
        assert_eq!(parse(&args(&[])).unwrap(), None);
        assert!(matches!(
            parse(&args(&["control", "ff", "--sim", "demo"])).unwrap(),
            Some(DvCmd::Control {
                what: Control::FastForward,
                ..
            })
        ));
        let Some(DvCmd::Capture { o, .. }) = parse(&args(&[
            "capture",
            "-o",
            "x",
            "--split",
            "date,format",
            "--max-time",
            "5",
        ]))
        .unwrap() else {
            panic!()
        };
        assert!(o.from_start && o.control && o.rules.by_date && !o.rules.by_timecode);
        assert_eq!(o.max_seconds, Some(5.0));
        assert!(parse(&args(&[
            "capture",
            "-o",
            "x",
            "--no-control",
            "--from",
            "start"
        ]))
        .is_err());
        assert!(parse(&args(&["capture"])).is_err());
        assert!(parse(&args(&["control", "record"])).is_err());
        assert!(parse(&args(&["list", "--sim", "nope"])).is_err());
        assert!(parse(&args(&["status", "--sim", "demo", "--device", "/dev/fw1"])).is_err());
    }

    fn run_jsonl(a: &[&str]) -> (Done, Vec<serde_json::Value>) {
        let mut live = Vec::new();
        let d = run_with(&args(a), &|| false, &mut live);
        let lines = String::from_utf8(live)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        (d, lines)
    }

    #[test]
    fn simulated_capture_recover_info() {
        let t = TempDir::new("dv");
        let proj = t.path().join("tape");
        let p = proj.to_str().unwrap();
        let d = run_with(
            &args(&["list", "--sim", "demo", "--json"]),
            &|| false,
            &mut std::io::sink(),
        );
        assert_eq!(d.code, 0, "{}", d.err);
        let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(v["cameras"][0]["model"], "SIMULATED DV CAMCORDER");
        let d = run_with(
            &args(&["status", "--sim", "demo"]),
            &|| false,
            &mut std::io::sink(),
        );
        assert!(d.out.contains("cassette:      inserted"), "{}", d.out);
        let d = run_with(
            &args(&["control", "play", "--sim", "demo"]),
            &|| false,
            &mut std::io::sink(),
        );
        assert!(d.out.contains("PLAY FORWARD: ACCEPTED"), "{}", d.out);

        let (d, lines) = run_jsonl(&[
            "capture",
            "-o",
            p,
            "--sim",
            "damaged:2",
            "--progress",
            "jsonl",
        ]);
        assert_eq!(d.code, 0, "{}", d.err);
        let res: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(res["type"], "result");
        assert_eq!(res["result"]["scenes"].as_array().unwrap().len(), 4);
        assert!(lines.iter().any(|l| l["type"] == "progress"));
        assert!(lines
            .iter()
            .any(|l| l["type"] == "event" && l["event"]["kind"] == "scene"));
        // Never into an existing folder.
        let d = run_with(
            &args(&["capture", "-o", p, "--sim", "demo:1"]),
            &|| false,
            &mut std::io::sink(),
        );
        assert_eq!(d.code, 1);
        assert!(d.err.contains("already exists"), "{}", d.err);

        let d = run_with(
            &args(&["recover", p, "--sim", "damaged:2", "--json"]),
            &|| false,
            &mut std::io::sink(),
        );
        assert_eq!(d.code, 0, "{}", d.err);
        let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert!(
            v["result"]["damaged_frames_after"].as_u64()
                < v["result"]["damaged_frames_before"].as_u64()
        );

        let d = run_with(&args(&["info", p]), &|| false, &mut std::io::sink());
        assert!(
            d.out.contains("capture project") && d.out.contains("pass 2 (recover)"),
            "{}",
            d.out
        );
        let (pj, _) = drivesalvage_dv::project::load(&proj).unwrap();
        let scene = proj.join(&pj.scenes[0].file);
        let d = run_with(
            &args(&["info", scene.to_str().unwrap(), "--json"]),
            &|| false,
            &mut std::io::sink(),
        );
        let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(v["result"]["type"], "dv");
        let avi = t.path().join("s.avi");
        let d = run_with(
            &args(&["avi", scene.to_str().unwrap(), "-o", avi.to_str().unwrap()]),
            &|| false,
            &mut std::io::sink(),
        );
        assert_eq!(d.code, 0, "{}", d.err);
        let d = run_with(
            &args(&["avi", scene.to_str().unwrap(), "-o", avi.to_str().unwrap()]),
            &|| false,
            &mut std::io::sink(),
        );
        assert_eq!(d.code, 1, "never overwrites");
        let d = run_with(
            &args(&["recover", t.path().to_str().unwrap(), "--sim", "demo"]),
            &|| false,
            &mut std::io::sink(),
        );
        assert!(d.err.contains("not a capture project"), "{}", d.err);
    }

    #[test]
    fn stop_ends_a_capture_with_a_saved_project() {
        let t = TempDir::new("dvstop");
        let proj = t.path().join("tape");
        let n = std::cell::Cell::new(0);
        let stop = || {
            n.set(n.get() + 1);
            n.get() > 200
        };
        let d = run_with(
            &args(&[
                "capture",
                "-o",
                proj.to_str().unwrap(),
                "--sim",
                "demo:5",
                "--progress",
                "none",
            ]),
            &stop,
            &mut std::io::sink(),
        );
        assert_eq!(d.code, 0, "{}", d.err);
        assert!(d.out.contains("stopped by the operator"), "{}", d.out);
        assert!(drivesalvage_dv::project::load(&proj).is_ok());
    }
}
