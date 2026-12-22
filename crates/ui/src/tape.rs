// SPDX-License-Identifier: GPL-3.0-or-later
//! Tape capture: the logic of the Tape capture page over the CLI library's
//! `dv` commands (docs/DV-CAPTURE.md): which camera is there and what to do
//! when none is, the tape's state, the transport buttons, and capture,
//! recovery and MP4 conversion as logged jobs with live progress. Every
//! command goes through `drivesalvage::api` (`run` for short ones, `dv` for
//! the long ones); nothing here talks to a device itself. Tape motion is
//! the `dv` commands' own `TapeMotion` policy; nothing can record.
//!
//! `DRIVESALVAGE_UI_DV_SIM=PRESET` passes `--sim PRESET` to every camera
//! command, so the page works with the simulated camcorder and no hardware.
//!
//! Provenance: original code over our own `dv` JSON output.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::{human, jobs, Result, Update};

/// The environment variable that replaces the camera with the simulator.
pub const SIM_ENV: &str = "DRIVESALVAGE_UI_DV_SIM";
/// Where new tape projects go by default (tests and screenshots).
pub const DIR_ENV: &str = "DRIVESALVAGE_UI_TAPE_DIR";

/// The simulator preset from [`SIM_ENV`], if set.
pub fn sim_preset() -> Option<String> {
    std::env::var(SIM_ENV).ok().filter(|s| !s.trim().is_empty())
}

fn s(x: impl AsRef<str>) -> String {
    x.as_ref().to_owned()
}

fn path_arg(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// Which camera the commands talk to: the simulator, a FireWire node, or
/// (neither) the only camcorder on the bus.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Source {
    pub sim: Option<String>,
    pub device: Option<String>,
}

impl Source {
    /// The simulator from the environment, else the only camcorder.
    pub fn from_env() -> Source {
        Source {
            sim: sim_preset(),
            device: None,
        }
    }

    fn push(&self, argv: &mut Vec<String>) {
        if let Some(p) = &self.sim {
            argv.extend([s("--sim"), p.clone()]);
        } else if let Some(d) = &self.device {
            argv.extend([s("--device"), d.clone()]);
        }
    }
}

// ----------------------------------------------------------------- commands

/// The transport buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Rewind,
    Play,
    Pause,
    Stop,
    FastForward,
}

impl Transport {
    pub const ALL: [Transport; 5] = [
        Transport::Rewind,
        Transport::Play,
        Transport::Pause,
        Transport::Stop,
        Transport::FastForward,
    ];

    /// The `dv control` word.
    pub fn arg(self) -> &'static str {
        match self {
            Transport::Rewind => "rewind",
            Transport::Play => "play",
            Transport::Pause => "pause",
            Transport::Stop => "stop",
            Transport::FastForward => "ff",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Transport::Rewind => "Rewind",
            Transport::Play => "Play",
            Transport::Pause => "Pause",
            Transport::Stop => "Stop",
            Transport::FastForward => "Fast forward",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Transport::Rewind => "media-seek-backward-symbolic",
            Transport::Play => "media-playback-start-symbolic",
            Transport::Pause => "media-playback-pause-symbolic",
            Transport::Stop => "media-playback-stop-symbolic",
            Transport::FastForward => "media-seek-forward-symbolic",
        }
    }
}

/// Where scenes are split.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Split {
    /// At every new recording (date jump, time code break, format change,
    /// recording start): the engine's default.
    #[default]
    Recording,
    /// Only where the recording date and time jumps.
    Date,
    /// One file for the whole tape.
    None,
}

impl Split {
    pub const ALL: [Split; 3] = [Split::Recording, Split::Date, Split::None];

    pub fn label(self) -> &'static str {
        match self {
            Split::Recording => "At every new recording (recommended)",
            Split::Date => "Only where the date and time jump",
            Split::None => "One file for the whole tape",
        }
    }

    fn arg(self) -> Option<&'static str> {
        match self {
            Split::Recording => None,
            Split::Date => Some("date"),
            Split::None => Some("none"),
        }
    }
}

/// The capture options of the page.
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureSettings {
    /// The new project folder (must not exist).
    pub out: PathBuf,
    /// Rewind first; otherwise start where the tape is.
    pub from_start: bool,
    /// Stop after this many seconds of blank tape.
    pub max_blank_s: u32,
    pub split: Split,
    /// The user presses PLAY on the camera (`--no-control`).
    pub manual: bool,
    /// Also write DV-AVI files.
    pub avi: bool,
}

impl CaptureSettings {
    pub fn new(out: PathBuf) -> CaptureSettings {
        CaptureSettings {
            out,
            from_start: true,
            max_blank_s: 10,
            split: Split::Recording,
            manual: false,
            avi: false,
        }
    }
}

/// `dv capture ...` for these settings (JSON Lines progress).
pub fn capture_argv(c: &CaptureSettings, src: &Source) -> Vec<String> {
    let mut a = vec![s("capture"), s("-o"), path_arg(&c.out)];
    if c.manual {
        // Nothing but status queries is sent; the tape is wherever it is.
        a.push(s("--no-control"));
    } else {
        a.extend([s("--from"), s(if c.from_start { "start" } else { "here" })]);
    }
    a.extend([s("--max-blank"), c.max_blank_s.max(1).to_string()]);
    if let Some(r) = c.split.arg() {
        a.extend([s("--split"), s(r)]);
    }
    if c.avi {
        a.push(s("--avi"));
    }
    src.push(&mut a);
    a.extend([s("--progress"), s("jsonl")]);
    a
}

/// `dv recover DIR --passes N ...`.
pub fn recover_argv(dir: &Path, passes: u32, src: &Source) -> Vec<String> {
    let mut a = vec![
        s("recover"),
        path_arg(dir),
        s("--passes"),
        passes.clamp(1, 20).to_string(),
    ];
    src.push(&mut a);
    a.extend([s("--progress"), s("jsonl")]);
    a
}

/// `dv convert DIR` (MP4 copies into DIR/mp4; no camera involved).
pub fn convert_argv(dir: &Path) -> Vec<String> {
    vec![s("convert"), path_arg(dir), s("--progress"), s("jsonl")]
}

/// `dv control WHAT --json`.
pub fn control_argv(what: Transport, src: &Source) -> Vec<String> {
    let mut a = vec![s("control"), s(what.arg())];
    src.push(&mut a);
    a.push(s("--json"));
    a
}

/// `dv list --json`. The simulator stands in for the bus when set.
pub fn list_argv(src: &Source) -> Vec<String> {
    let mut a = vec![s("list")];
    if let Some(p) = &src.sim {
        a.extend([s("--sim"), p.clone()]);
    }
    a.push(s("--json"));
    a
}

/// `dv status --json`.
pub fn status_argv(src: &Source) -> Vec<String> {
    let mut a = vec![s("status")];
    src.push(&mut a);
    a.push(s("--json"));
    a
}

fn full(argv: &[String]) -> Vec<String> {
    let mut v = vec![s("dv")];
    v.extend_from_slice(argv);
    v
}

/// Run a short `dv` command (list, status, control, info) and parse its
/// JSON; a failure is its error message.
fn short(argv: &[String]) -> Result<Value> {
    let d = drivesalvage::api::run(&full(argv));
    if d.code != 0 {
        let e = if d.err.trim().is_empty() {
            d.out.trim()
        } else {
            d.err.trim()
        };
        return Err(e
            .trim_end_matches("(see drivesalvage dv --help)")
            .trim()
            .to_owned());
    }
    serde_json::from_str(&d.out).map_err(|e| format!("dv {}: {e}", argv[0]))
}

// ------------------------------------------------------------------- camera

/// What `dv list` found, for people.
#[derive(Debug, Clone, PartialEq)]
pub enum Camera {
    /// No `/dev/fw*` at all: no FireWire card (or its driver is not loaded).
    NoController {
        hints: Vec<String>,
    },
    /// The card is there, the camera is not (or is off, or not in PLAY).
    NoCamera {
        hints: Vec<String>,
    },
    /// A node cannot be opened: the udev rule and the video group.
    NoPermission {
        hints: Vec<String>,
        udev_rule: String,
    },
    Found(Found),
    /// `dv list` itself failed.
    Error(String),
}

/// A camcorder that can be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// `/dev/fwN` (the simulator's node name with the simulator).
    pub path: String,
    pub vendor: Option<String>,
    pub model: Option<String>,
    pub subunits: Vec<String>,
    pub simulated: bool,
    /// More than one camcorder: the first is used.
    pub others: usize,
}

impl Found {
    /// "Panasonic NV-GS180", or "A camcorder" when the ROM names neither.
    pub fn name(&self) -> String {
        let v: Vec<&str> = [self.vendor.as_deref(), self.model.as_deref()]
            .into_iter()
            .flatten()
            .map(str::trim)
            .filter(|x| !x.is_empty())
            .collect();
        if v.is_empty() {
            "A camcorder".into()
        } else {
            v.join(" ")
        }
    }
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// `dv list --json` for people.
pub fn parse_list(v: &Value, simulated: bool) -> Camera {
    let hints = strings(&v["hints"]);
    let empty = Vec::new();
    let cams: Vec<&Value> = v["cameras"]
        .as_array()
        .unwrap_or(&empty)
        .iter()
        .filter(|c| c["avc"].as_bool().unwrap_or(false))
        .collect();
    if let Some(c) = cams.first() {
        let st = |k: &str| c[k].as_str().map(str::to_owned);
        return Camera::Found(Found {
            path: st("path").unwrap_or_default(),
            vendor: st("vendor"),
            model: st("model"),
            subunits: c["subunits"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x["name"].as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
            simulated,
            others: cams.len() - 1,
        });
    }
    let nodes = v["nodes"].as_array().unwrap_or(&empty);
    let denied = nodes.iter().any(|n| {
        n["open_error"]
            .as_str()
            .is_some_and(|e| e.to_ascii_lowercase().contains("permission"))
    }) || hints
        .iter()
        .any(|h| h.to_ascii_lowercase().contains("permission denied"));
    if denied {
        return Camera::NoPermission {
            hints,
            udev_rule: v["udev_rule"].as_str().unwrap_or_default().to_owned(),
        };
    }
    if nodes.is_empty() {
        Camera::NoController { hints }
    } else {
        Camera::NoCamera { hints }
    }
}

/// A saved `dv list --json` to show instead of asking the bus (testers:
/// the permission and other states without the hardware).
pub const LIST_ENV: &str = "DRIVESALVAGE_UI_DV_LIST";

/// Ask `dv list`.
pub fn list(src: &Source) -> Camera {
    if let Some(p) = std::env::var_os(LIST_ENV) {
        return match std::fs::read(&p).map(|b| serde_json::from_slice::<Value>(&b)) {
            Ok(Ok(v)) => parse_list(&v, false),
            Ok(Err(e)) => Camera::Error(format!("{}: {e}", Path::new(&p).display())),
            Err(e) => Camera::Error(format!("{}: {e}", Path::new(&p).display())),
        };
    }
    match short(&list_argv(src)) {
        Ok(v) => parse_list(&v, src.sim.is_some()),
        Err(e) => Camera::Error(e),
    }
}

/// The commands that give the desktop user access to FireWire camcorders.
pub fn permission_fix(udev_rule: &str) -> String {
    format!(
        "sudo usermod -aG video $USER\n\
         echo '{udev_rule}' \\\n  | sudo tee /etc/udev/rules.d/60-drivesalvage-dv.rules\n\
         sudo udevadm control --reload && sudo udevadm trigger"
    )
}

/// The camera row: a title and what to do, in plain words.
pub fn camera_text(c: &Camera) -> (String, String) {
    match c {
        Camera::NoController { .. } => (
            "No FireWire card found".into(),
            "This computer has no FireWire (IEEE 1394) port that Linux has switched on. Fit a FireWire \
             card (one with a Texas Instruments chip works best), then press Refresh. Laptops need an \
             ExpressCard or Thunderbolt adapter."
                .into(),
        ),
        Camera::NoCamera { .. } => (
            "No camera on the FireWire cable".into(),
            "Connect the camera's DV socket (the small 4-pin one) to the card with a FireWire 400 cable, \
             switch the camera to PLAY / VCR mode with a cassette inside and the mains adapter plugged in, \
             then press Refresh."
                .into(),
        ),
        Camera::NoPermission { .. } => (
            "The camera is there, but this account may not use it".into(),
            "Add yourself to the video group and let that group use FireWire camcorders with the commands \
             below, log out and in again, unplug and replug the camera, then press Refresh."
                .into(),
        ),
        Camera::Found(f) => {
            let mut sub = if f.simulated {
                "A simulated camcorder for trying the page out (no hardware is used)".to_owned()
            } else {
                format!("Connected at {}", f.path)
            };
            if f.others > 0 {
                sub.push_str(&format!(
                    " · {} more camera{} connected; this one is used",
                    f.others,
                    if f.others == 1 { "" } else { "s" }
                ));
            }
            (f.name(), sub)
        }
        Camera::Error(e) => (
            "The FireWire bus could not be read".into(),
            human::error(e),
        ),
    }
}

/// The tape's state from `dv status`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TapeStatus {
    pub transport: Option<String>,
    pub timecode: Option<String>,
    pub cassette: Option<bool>,
    pub signal: Option<String>,
}

/// "00:12:34:05" from `{h, m, s, f}`.
pub fn timecode(v: &Value) -> Option<String> {
    let n = |k: &str| v[k].as_u64();
    Some(format!(
        "{:02}:{:02}:{:02}:{:02}",
        n("h")?,
        n("m")?,
        n("s")?,
        n("f")?
    ))
}

/// "2004-07-14 15:32" from a recording date (seconds dropped: people
/// remember minutes).
pub fn rec_date(v: &Value) -> Option<String> {
    let n = |k: &str| v[k].as_u64();
    Some(format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        n("year")?,
        n("month")?,
        n("day")?,
        n("hour")?,
        n("minute")?
    ))
}

pub fn parse_status(v: &Value) -> TapeStatus {
    TapeStatus {
        transport: v["transport"].as_str().map(str::to_owned),
        timecode: timecode(&v["timecode"]),
        cassette: v["cassette"].as_bool(),
        signal: v["output_signal"].as_str().map(str::to_owned),
    }
}

/// One line: "Cassette inserted · stopped · 00:00:00:00".
pub fn status_line(t: &TapeStatus) -> String {
    let mut v = Vec::new();
    match t.cassette {
        Some(true) => v.push("Cassette inserted".to_owned()),
        Some(false) => v.push("No cassette".to_owned()),
        None => {}
    }
    if let Some(s) = &t.transport {
        let mut s = s.clone();
        if v.is_empty() {
            if let Some(f) = s.get_mut(0..1) {
                f.make_ascii_uppercase();
            }
        }
        v.push(s);
    }
    if let Some(tc) = &t.timecode {
        v.push(format!("time code {tc}"));
    }
    if v.is_empty() {
        "The camera does not report its tape state".into()
    } else {
        v.join(" · ")
    }
}

/// Ask `dv status`.
pub fn status(src: &Source) -> Result<TapeStatus> {
    short(&status_argv(src)).map(|v| parse_status(&v))
}

/// Press a transport button: `dv control`, logged in the app's job index.
/// Returns the tape's state afterwards, in words.
pub fn control(what: Transport, src: &Source) -> Result<String> {
    let argv = control_argv(what, src);
    let r = short(&argv);
    let mut command = vec![s("drivesalvage"), s("dv")];
    command.extend_from_slice(&argv);
    let _ = crate::log(
        None,
        "tape-control",
        match &r {
            Ok(v) => json!({"command": command, "transport": v["transport"], "sent": v["sent"]}),
            Err(e) => json!({"command": command, "error": e}),
        },
    );
    let v = r.map_err(|e| {
        if e.contains("REJECTED") || e.contains("NOT IMPLEMENTED") {
            format!(
                "The camera refused {}: it may not accept remote control. Use the buttons on the camera \
                 and switch on \"Press PLAY on the camera myself\".\n\nDetails: {e}",
                what.label().to_lowercase()
            )
        } else {
            human::error(&e)
        }
    })?;
    Ok(v["transport"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{} sent", what.label())))
}

// --------------------------------------------------------------------- live

/// One progress line of a running capture, recovery or conversion.
#[derive(Debug, Clone, PartialEq)]
pub enum Live {
    Status(String),
    Warning(String),
    Progress(Prog),
    /// A new scene started (0-based `n`).
    Scene {
        n: u32,
        file: String,
        date: Option<String>,
    },
    /// MP4 conversion: file `job` of `jobs` (1-based), seconds done.
    Convert {
        job: u64,
        jobs: u64,
        file: String,
        done: f64,
        total: f64,
    },
}

/// Capture (and recovery) progress.
#[derive(Debug, Clone, PartialEq)]
pub struct Prog {
    /// Capture: frames kept. Recovery: frames improved so far.
    pub frames: u64,
    pub seconds: f64,
    pub timecode: Option<String>,
    pub date: Option<String>,
    pub scene: u64,
    pub damaged: u64,
    pub lost_blocks: u64,
}

/// One JSON line of `--progress jsonl` (the result line is not progress).
pub fn parse_live(line: &str) -> Option<Live> {
    let v: Value = serde_json::from_str(line.trim()).ok()?;
    match v["type"].as_str()? {
        "progress" => {
            let p = &v["progress"];
            if p["kind"].as_str() == Some("progress") {
                Some(Live::Progress(Prog {
                    frames: p["frames"].as_u64().unwrap_or(0),
                    seconds: p["seconds"].as_f64().unwrap_or(0.0),
                    timecode: timecode(&p["timecode"]),
                    date: rec_date(&p["rec"]),
                    scene: p["scene"].as_u64().unwrap_or(0),
                    damaged: p["damaged_frames"].as_u64().unwrap_or(0),
                    lost_blocks: p["lost_blocks"].as_u64().unwrap_or(0),
                }))
            } else if p.get("job").is_some() {
                Some(Live::Convert {
                    job: p["job"].as_u64().unwrap_or(0),
                    jobs: p["jobs"].as_u64().unwrap_or(0),
                    file: p["file"].as_str().unwrap_or_default().to_owned(),
                    done: p["seconds_done"].as_f64().unwrap_or(0.0),
                    total: p["seconds_total"].as_f64().unwrap_or(0.0),
                })
            } else {
                None
            }
        }
        "event" => {
            let e = &v["event"];
            let msg = || e["message"].as_str().unwrap_or_default().to_owned();
            match e["kind"].as_str()? {
                "status" => Some(Live::Status(msg())),
                "warning" => Some(Live::Warning(msg())),
                "scene" => Some(Live::Scene {
                    n: e["n"].as_u64().unwrap_or(0) as u32,
                    file: e["file"].as_str().unwrap_or_default().to_owned(),
                    date: rec_date(&e["rec"]),
                }),
                _ => None,
            }
        }
        _ => None,
    }
}

/// The overall fraction of an MP4 conversion.
pub fn convert_fraction(job: u64, jobs: u64, done: f64, total: f64) -> f64 {
    if jobs == 0 {
        return 0.0;
    }
    let part = if total > 0.0 {
        (done / total).clamp(0.0, 1.0)
    } else {
        0.0
    };
    ((job.saturating_sub(1) as f64 + part) / jobs as f64).clamp(0.0, 1.0)
}

/// A `Write` that hands each complete line to `f`.
pub struct LineSink<F: FnMut(&str)> {
    buf: Vec<u8>,
    f: F,
}

impl<F: FnMut(&str)> LineSink<F> {
    pub fn new(f: F) -> Self {
        LineSink { buf: Vec::new(), f }
    }
}

impl<F: FnMut(&str)> Write for LineSink<F> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(b);
        while let Some(i) = self.buf.iter().position(|&c| c == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=i).collect();
            (self.f)(String::from_utf8_lossy(&line).trim_end());
        }
        // A runaway line without a newline is not progress.
        if self.buf.len() > 1 << 20 {
            self.buf.clear();
        }
        Ok(b.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// ------------------------------------------------------------------- scenes

/// One scene for the list.
#[derive(Debug, Clone, PartialEq)]
pub struct SceneRow {
    /// 0-based.
    pub n: u32,
    /// Relative to the project folder.
    pub file: String,
    pub date: Option<String>,
    pub frames: u64,
    pub seconds: f64,
    pub damaged: u64,
    /// Still being captured.
    pub open: bool,
}

/// "Scene 3 · 2004-07-14 15:32".
pub fn scene_title(r: &SceneRow) -> String {
    match &r.date {
        Some(d) => format!("Scene {} · {d}", r.n + 1),
        None => format!("Scene {} · no recording date", r.n + 1),
    }
}

/// "1 min 20 s · 25 damaged frames".
pub fn scene_subtitle(r: &SceneRow) -> String {
    let mut s = human::duration(r.seconds);
    if r.open {
        s.push_str(" so far");
    }
    if r.damaged > 0 {
        s.push_str(&format!(
            " · {}",
            plural(r.damaged, "damaged frame", "damaged frames")
        ));
    } else if !r.open {
        s.push_str(" · no damage");
    }
    s
}

fn fps(system: &Value) -> f64 {
    match system.as_str() {
        Some("ntsc") => 30_000.0 / 1001.0,
        _ => 25.0,
    }
}

/// The scenes of a capture report or a project (`[Scene]`).
pub fn scenes_of(v: &Value) -> Vec<SceneRow> {
    let empty = Vec::new();
    v.as_array()
        .unwrap_or(&empty)
        .iter()
        .map(|sc| {
            let frames = sc["frames"].as_u64().unwrap_or(0);
            SceneRow {
                n: sc["n"].as_u64().unwrap_or(0) as u32,
                file: sc["file"].as_str().unwrap_or_default().to_owned(),
                date: rec_date(&sc["rec_start"]),
                frames,
                seconds: frames as f64 / fps(&sc["system"]),
                damaged: sc["damaged_frames"].as_u64().unwrap_or(0),
                open: false,
            }
        })
        .collect()
}

/// The scene list while a capture runs: each scene event opens a row, the
/// progress updates the open row's length and damage.
#[derive(Debug, Default)]
pub struct LiveScenes {
    pub rows: Vec<SceneRow>,
    /// Frames and damaged frames of the whole capture when the open scene
    /// started.
    start: (u64, u64),
    last: Option<Prog>,
}

impl LiveScenes {
    pub fn scene(&mut self, n: u32, file: &str, date: Option<String>) {
        let (frames, damaged) = self.last.as_ref().map_or((0, 0), |p| (p.frames, p.damaged));
        if let Some(r) = self.rows.last_mut() {
            r.open = false;
        }
        self.start = (frames, damaged);
        self.rows.push(SceneRow {
            n,
            file: file.to_owned(),
            date,
            frames: 0,
            seconds: 0.0,
            damaged: 0,
            open: true,
        });
    }

    pub fn progress(&mut self, p: &Prog) {
        if let Some(r) = self.rows.last_mut().filter(|r| r.open) {
            r.frames = p.frames.saturating_sub(self.start.0);
            r.seconds = if p.frames > 0 {
                r.frames as f64 * p.seconds / p.frames as f64
            } else {
                0.0
            };
            r.damaged = p.damaged.saturating_sub(self.start.1);
        }
        self.last = Some(p.clone());
    }
}

// ----------------------------------------------------------------- verdicts

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// How a job ended, for the page's colours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Clean,
    Damaged,
    Stopped,
}

/// The capture's verdict in one line.
pub fn capture_verdict(scenes: &[SceneRow], stopped: bool) -> (Tone, String) {
    let n = scenes.len() as u64;
    let bad: Vec<&SceneRow> = scenes.iter().filter(|r| r.damaged > 0).collect();
    let frames: u64 = bad.iter().map(|r| r.damaged).sum();
    if n == 0 {
        return if stopped {
            (
                Tone::Stopped,
                "Stopped before any picture arrived; nothing was saved".into(),
            )
        } else {
            (
                Tone::Stopped,
                "No recordings found: the tape seems blank where it was played. Check that a recorded \
                 cassette is inside and the camera is in PLAY / VCR mode."
                    .into(),
            )
        };
    }
    let scenes_word = plural(n, "scene", "scenes");
    if stopped {
        let mut s = format!("Stopped: {scenes_word} saved so far");
        if frames > 0 {
            s.push_str(&format!(
                ", {}",
                plural(frames, "damaged frame", "damaged frames")
            ));
        }
        return (Tone::Stopped, s);
    }
    if bad.is_empty() {
        let all = if n == 1 {
            "The scene was captured".to_owned()
        } else {
            format!("All {scenes_word} captured")
        };
        (Tone::Clean, format!("{all}, no damage"))
    } else {
        (
            Tone::Damaged,
            format!(
                "{} {} {} — try Recover",
                plural(bad.len() as u64, "scene", "scenes"),
                if bad.len() == 1 { "has" } else { "have" },
                plural(frames, "damaged frame", "damaged frames")
            ),
        )
    }
}

/// The recovery's verdict from the damaged-frame counts before and after.
pub fn recover_verdict(before: u64, after: u64, stopped: bool) -> (Tone, String) {
    if before == 0 {
        return (
            Tone::Clean,
            "Nothing to recover: no frame is damaged".into(),
        );
    }
    let counts = format!("damaged frames {before} → {after}");
    if after == 0 {
        return (
            Tone::Clean,
            format!("Every damaged frame was repaired ({counts})"),
        );
    }
    if stopped {
        return (
            Tone::Stopped,
            format!("Stopped: {counts}; run Recover again to continue"),
        );
    }
    if after < before {
        (Tone::Damaged, format!("Better: {counts}"))
    } else {
        (Tone::Damaged, format!("No better copies found ({counts})"))
    }
}

/// What to try when frames stay damaged after a recovery.
pub const RECOVER_AGAIN: &str =
    "Cleaning the camera's heads (or playing the tape in another camera) and \
    Recover again may help; frames that stay damaged keep the camera's concealment.";

/// MP4 conversion's verdict.
pub fn convert_verdict(converted: u64, skipped: u64, failed: u64, stopped: bool) -> (Tone, String) {
    let mut s = if converted == 0 && skipped > 0 && failed == 0 {
        "The MP4 copies were already made".to_owned()
    } else {
        format!("{} made", plural(converted, "MP4 copy", "MP4 copies"))
    };
    if skipped > 0 && converted > 0 {
        s.push_str(&format!(", {skipped} already there"));
    }
    if failed > 0 {
        s.push_str(&format!(", {failed} failed (see the work log)"));
    }
    if stopped {
        return (Tone::Stopped, format!("Stopped: {s}"));
    }
    (
        if failed > 0 {
            Tone::Damaged
        } else {
            Tone::Clean
        },
        s,
    )
}

/// What to do without ffmpeg.
pub const FFMPEG_MISSING: &str = "MP4 copies need ffmpeg, which is not installed. Install it \
    (sudo apt install ffmpeg) and try again. The captured .dv files are the complete copy of the tape \
    and play in VLC without it.";

/// Whether ffmpeg can be found (as `dv convert` looks for it).
pub fn ffmpeg_installed() -> bool {
    if let Some(p) = std::env::var_os("DRIVESALVAGE_FFMPEG") {
        return Path::new(&p).is_file();
    }
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|d| d.join("ffmpeg").is_file()))
}

// ------------------------------------------------------------------ project

/// A capture project, as `dv info` describes it.
#[derive(Debug, Clone, PartialEq)]
pub struct Project {
    pub dir: PathBuf,
    pub scenes: Vec<SceneRow>,
    pub frames: u64,
    pub seconds: f64,
    pub damaged: u64,
    pub passes: usize,
    /// The camera it was captured from.
    pub camera: Option<String>,
}

impl Project {
    pub fn mp4_dir(&self) -> PathBuf {
        self.dir.join("mp4")
    }

    /// MP4 copies made so far.
    pub fn mp4_count(&self) -> usize {
        std::fs::read_dir(self.mp4_dir())
            .map(|d| {
                d.flatten()
                    .filter(|e| e.path().extension().is_some_and(|x| x == "mp4"))
                    .count()
            })
            .unwrap_or(0)
    }
}

/// `dv info DIR --json` (its `result`) as a project.
pub fn parse_info(v: &Value, dir: &Path) -> Result<Project> {
    let r = &v["result"];
    if r["type"].as_str() != Some("project") {
        return Err(format!("{} is not a tape capture project", dir.display()));
    }
    let p = &r["project"];
    let dev = &p["device"];
    let camera = [dev["vendor"].as_str(), dev["model"].as_str()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    Ok(Project {
        dir: dir.to_owned(),
        scenes: scenes_of(&p["scenes"]),
        frames: r["frames"].as_u64().unwrap_or(0),
        seconds: r["seconds"].as_f64().unwrap_or(0.0),
        damaged: r["damaged_frames"].as_u64().unwrap_or(0),
        passes: p["passes"].as_array().map_or(0, Vec::len),
        camera: (!camera.trim().is_empty()).then_some(camera),
    })
}

/// Open an existing project.
pub fn open_project(dir: &Path) -> Result<Project> {
    let v = short(&[s("info"), path_arg(dir), s("--json")]).map_err(|e| human::error(&e))?;
    parse_info(&v, dir)
}

/// "4 scenes, 1 min 20 s, 25 damaged frames · 2 passes".
pub fn project_summary(p: &Project) -> String {
    let mut s = format!(
        "{}, {}",
        plural(p.scenes.len() as u64, "scene", "scenes"),
        human::duration(p.seconds)
    );
    s.push_str(&if p.damaged > 0 {
        format!(", {}", plural(p.damaged, "damaged frame", "damaged frames"))
    } else {
        ", no damage".into()
    });
    if p.passes > 1 {
        s.push_str(&format!(" · {} recovery passes", p.passes - 1));
    }
    if let Some(c) = &p.camera {
        s.push_str(&format!(" · from {c}"));
    }
    s
}

/// The default folder new tape projects go into: `DRIVESALVAGE_UI_TAPE_DIR`,
/// else `Videos/Tapes` in the home folder.
pub fn default_parent() -> PathBuf {
    if let Some(p) = std::env::var_os(DIR_ENV) {
        return PathBuf::from(p);
    }
    let home = std::env::var_os("HOME").map_or_else(|| PathBuf::from("."), PathBuf::from);
    home.join("Videos").join("Tapes")
}

/// The first `tapeNN` that does not exist in `parent`.
pub fn next_name(parent: &Path) -> String {
    (1..10_000)
        .map(|n| format!("tape{n:02}"))
        .find(|n| !parent.join(n).exists())
        .unwrap_or_else(|| format!("tape-{}", crate::clock::stamp(&crate::clock::now())))
}

/// The project folder for a tape name, or why it cannot be used.
pub fn project_dir(parent: &Path, name: &str) -> std::result::Result<PathBuf, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Give the tape a name".into());
    }
    let p = parent.join(crate::safe_label(name));
    if p.exists() {
        return Err(format!(
            "{} already exists: choose another name (nothing is replaced)",
            p.display()
        ));
    }
    Ok(p)
}

// --------------------------------------------------------------------- jobs

/// What a job tells the page.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub tone: Tone,
    pub verdict: String,
    /// The project afterwards (capture, recover), re-read.
    pub project: Option<Project>,
    /// The engine's reason for stopping, for the status line.
    pub detail: String,
}

/// Run one long `dv` command as a logged step: progress lines go to `live`
/// (scene, status and warning events are also logged; progress at most a
/// few times a second), the result line is returned.
fn long_step(
    c: &mut jobs::Ctx<'_>,
    name: &str,
    argv: &[String],
    live: &mut dyn FnMut(Live),
) -> Result<Value> {
    let t = c.step(name, &full(argv))?;
    let folder = c.folder.clone();
    let mut last = Instant::now() - Duration::from_secs(1);
    let d = {
        let mut sink = LineSink::new(|line: &str| {
            let Some(l) = parse_live(line) else { return };
            match &l {
                Live::Progress(_) | Live::Convert { .. } => {
                    if last.elapsed() < Duration::from_millis(150) {
                        return;
                    }
                    last = Instant::now();
                }
                Live::Status(m) => {
                    let _ = crate::log(Some(&folder), "status", json!(m));
                }
                Live::Warning(m) => {
                    let _ = crate::log(Some(&folder), "warning", json!(m));
                }
                Live::Scene { n, file, date } => {
                    let _ = crate::log(
                        Some(&folder),
                        "scene",
                        json!({"scene": n + 1, "file": file, "recorded": date}),
                    );
                }
            }
            live(l);
        });
        drivesalvage::api::dv(argv, c.stop, &mut sink)
    };
    if d.code != 0 && d.out.trim().is_empty() {
        let e = d.err.trim().to_owned();
        let _ = c.log("error", json!({"step": name, "error": e, "code": d.code}));
        return Err(e);
    }
    let v: Value = serde_json::from_str(d.out.trim()).map_err(|_| {
        let e = if d.err.trim().is_empty() {
            &d.out
        } else {
            &d.err
        };
        e.trim().to_owned()
    })?;
    c.end(name, t, &json!({"code": d.code, "result": v["result"]}))?;
    Ok(v)
}

fn stopped_err(stop: &AtomicBool, e: String) -> String {
    if stop.load(Ordering::Relaxed) {
        format!("Cancelled before any picture was captured; nothing was saved. ({e})")
    } else {
        e
    }
}

/// Capture a tape into a new project folder.
pub fn run_capture(
    o: &CaptureSettings,
    src: &Source,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
    live: &mut dyn FnMut(Live),
) -> Result<Outcome> {
    let folder = jobs::state_job_folder("tape-capture")?;
    let label = o
        .out
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let argv = capture_argv(o, src);
    jobs::run(
        "tape-capture",
        &label,
        &folder,
        json!({"project": o.out, "simulated": src.sim, "device": src.device,
               "from_start": o.from_start, "manual": o.manual, "max_blank_s": o.max_blank_s,
               "split": format!("{:?}", o.split), "avi": o.avi}),
        stop,
        update,
        |c| {
            if o.out.exists() {
                return Err(format!(
                    "{} already exists: choose a new name (nothing is replaced)",
                    o.out.display()
                ));
            }
            if let Some(p) = o.out.parent() {
                std::fs::create_dir_all(p).map_err(|e| format!("{}: {e}", p.display()))?;
            }
            let v = long_step(c, "Capture the tape", &argv, live)
                .map_err(|e| stopped_err(c.stop, e))?;
            let r = &v["result"];
            let scenes = scenes_of(&r["scenes"]);
            let why = r["stopped_because"].as_str().unwrap_or_default().to_owned();
            let stopped = why.contains("operator");
            let (tone, verdict) = capture_verdict(&scenes, stopped);
            let project = Project {
                dir: o.out.clone(),
                frames: r["frames"].as_u64().unwrap_or(0),
                seconds: r["seconds"].as_f64().unwrap_or(0.0),
                damaged: r["damaged_frames"].as_u64().unwrap_or(0),
                scenes,
                passes: 1,
                camera: None,
            };
            let project = open_project(&o.out).unwrap_or(project);
            Ok(Outcome {
                tone,
                verdict,
                project: Some(project),
                detail: capture_detail(&why, r),
            })
        },
        |x| x.verdict.clone(),
    )
}

fn capture_detail(why: &str, r: &Value) -> String {
    let mut s = if why.is_empty() {
        String::new()
    } else {
        let mut w = why.to_owned();
        if let Some(f) = w.get_mut(0..1) {
            f.make_ascii_uppercase();
        }
        w
    };
    let lost = r["lost_data_blocks"].as_u64().unwrap_or(0);
    if lost > 0 {
        s.push_str(&format!(
            "; {} lost on the FireWire cable",
            plural(lost, "data block", "data blocks")
        ));
    }
    if let Some(a) = r["avi_files"].as_array().filter(|a| !a.is_empty()) {
        s.push_str(&format!(
            "; {} written",
            plural(a.len() as u64, "AVI file", "AVI files")
        ));
    }
    s
}

/// Re-read the damaged frames of a project.
pub fn run_recover(
    dir: &Path,
    passes: u32,
    src: &Source,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
    live: &mut dyn FnMut(Live),
) -> Result<Outcome> {
    let folder = jobs::state_job_folder("tape-recover")?;
    let label = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let argv = recover_argv(dir, passes, src);
    jobs::run(
        "tape-recover",
        &label,
        &folder,
        json!({"project": dir, "passes": passes, "simulated": src.sim, "device": src.device}),
        stop,
        update,
        |c| {
            let v = long_step(c, "Recover damaged frames", &argv, live)?;
            let r = &v["result"];
            let before = r["damaged_frames_before"].as_u64().unwrap_or(0);
            let after = r["damaged_frames_after"].as_u64().unwrap_or(0);
            let why = r["stopped_because"].as_str().unwrap_or_default();
            let (tone, verdict) = recover_verdict(before, after, why.contains("operator"));
            let mut detail = format!(
                "{} run; {} fully repaired, {} improved.",
                plural(r["passes_run"].as_u64().unwrap_or(0), "pass", "passes"),
                plural(
                    r["frames_fully_repaired"].as_u64().unwrap_or(0),
                    "frame",
                    "frames"
                ),
                r["frames_improved"].as_u64().unwrap_or(0)
            );
            if tone == Tone::Damaged {
                detail.push(' ');
                detail.push_str(RECOVER_AGAIN);
            }
            Ok(Outcome {
                tone,
                verdict,
                project: open_project(dir).ok(),
                detail,
            })
        },
        |x| x.verdict.clone(),
    )
}

/// Make MP4 copies of every scene (`DIR/mp4`).
pub fn run_convert(
    dir: &Path,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
    live: &mut dyn FnMut(Live),
) -> Result<Outcome> {
    let folder = jobs::state_job_folder("tape-convert")?;
    let label = dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let argv = convert_argv(dir);
    jobs::run(
        "tape-convert",
        &label,
        &folder,
        json!({"project": dir}),
        stop,
        update,
        |c| {
            if !ffmpeg_installed() {
                c.log(
                    "error",
                    json!({"step": "Make MP4 copies", "error": "ffmpeg not found"}),
                )?;
                return Err(FFMPEG_MISSING.into());
            }
            let v = long_step(c, "Make MP4 copies", &argv, live)?;
            let r = &v["result"];
            let n = |k: &str| r[k].as_u64().unwrap_or(0);
            let (tone, verdict) = convert_verdict(
                n("converted"),
                n("skipped"),
                n("failed"),
                r["stopped"].as_bool().unwrap_or(false),
            );
            let errors: Vec<String> = r["files"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|f| f["error"].as_str().map(str::to_owned))
                        .take(3)
                        .collect()
                })
                .unwrap_or_default();
            Ok(Outcome {
                tone,
                verdict,
                project: None,
                detail: if errors.is_empty() {
                    format!("In {}", dir.join("mp4").display())
                } else {
                    errors.join("; ")
                },
            })
        },
        |x| x.verdict.clone(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sim(p: &str) -> Source {
        Source {
            sim: Some(p.into()),
            device: None,
        }
    }

    #[test]
    fn argv_for_every_command() {
        let mut c = CaptureSettings::new("/v/tape01".into());
        assert_eq!(
            capture_argv(&c, &sim("demo")).join(" "),
            "capture -o /v/tape01 --from start --max-blank 10 --sim demo --progress jsonl"
        );
        c.from_start = false;
        c.split = Split::None;
        c.avi = true;
        c.max_blank_s = 0;
        let dev = Source {
            sim: None,
            device: Some("/dev/fw1".into()),
        };
        assert_eq!(
            capture_argv(&c, &dev).join(" "),
            "capture -o /v/tape01 --from here --max-blank 1 --split none --avi --device /dev/fw1 \
             --progress jsonl"
        );
        c.manual = true;
        c.split = Split::Date;
        let a = capture_argv(&c, &Source::default()).join(" ");
        assert!(a.contains("--no-control") && !a.contains("--from"), "{a}");
        assert!(a.contains("--split date"), "{a}");
        assert_eq!(
            recover_argv(Path::new("/v/t"), 0, &sim("damaged:4")).join(" "),
            "recover /v/t --passes 1 --sim damaged:4 --progress jsonl"
        );
        assert_eq!(
            convert_argv(Path::new("/v/t")).join(" "),
            "convert /v/t --progress jsonl"
        );
        assert_eq!(
            control_argv(Transport::FastForward, &sim("demo")).join(" "),
            "control ff --sim demo --json"
        );
        assert_eq!(list_argv(&dev).join(" "), "list --json");
        assert_eq!(
            status_argv(&dev).join(" "),
            "status --device /dev/fw1 --json"
        );
        // Every argv the page builds parses as a dv command.
        for a in [
            capture_argv(&c, &sim("demo")),
            recover_argv(Path::new("/v/t"), 3, &sim("demo")),
            control_argv(Transport::Rewind, &sim("demo")),
            list_argv(&sim("demo")),
            status_argv(&sim("demo")),
            convert_argv(Path::new("/v/t")),
        ] {
            assert!(
                drivesalvage::dv::parse(&a).is_ok_and(|c| c.is_some()),
                "{a:?}"
            );
        }
        for t in Transport::ALL {
            assert!(drivesalvage::dv::parse(&control_argv(t, &sim("demo"))).is_ok());
        }
    }

    #[test]
    fn list_states_in_plain_language() {
        let none =
            json!({"nodes": [], "cameras": [], "hints": ["No /dev/fw* nodes"], "udev_rule": "R"});
        assert!(matches!(
            parse_list(&none, false),
            Camera::NoController { .. }
        ));
        assert!(camera_text(&parse_list(&none, false))
            .0
            .contains("No FireWire card"));
        let ctl =
            json!({"nodes": [{"path": "/dev/fw0", "is_local": true}], "cameras": [], "hints": []});
        assert!(matches!(parse_list(&ctl, false), Camera::NoCamera { .. }));
        let denied = json!({"nodes": [{"path": "/dev/fw0"}, {"path": "/dev/fw1",
            "open_error": "Permission denied (os error 13)"}], "cameras": [], "hints": ["x"],
            "udev_rule": "SUBSYSTEM==\"firewire\""});
        let c = parse_list(&denied, false);
        let Camera::NoPermission { udev_rule, .. } = &c else {
            panic!("{c:?}")
        };
        assert!(permission_fix(udev_rule).contains("60-drivesalvage-dv.rules"));
        assert!(permission_fix(udev_rule).contains("usermod -aG video"));
        let found = json!({"nodes": [], "cameras": [
            {"path": "/dev/fw1", "vendor": "Panasonic", "model": "NV-GS180", "avc": true,
             "subunits": [{"name": "tape recorder/player"}]},
            {"path": "/dev/fw2", "vendor": "Canon", "model": "MV890", "avc": true, "subunits": []},
            {"path": "/dev/fw3", "avc": false, "subunits": []}]});
        let Camera::Found(f) = parse_list(&found, false) else {
            panic!()
        };
        assert_eq!(f.name(), "Panasonic NV-GS180");
        assert_eq!(f.subunits, vec!["tape recorder/player".to_owned()]);
        let (t, sub) = camera_text(&Camera::Found(f));
        assert_eq!(t, "Panasonic NV-GS180");
        assert!(
            sub.contains("/dev/fw1") && sub.contains("1 more camera"),
            "{sub}"
        );
    }

    #[test]
    fn status_and_live_lines_parse() {
        let st = parse_status(&json!({"transport": "stopped", "cassette": true,
            "timecode": {"h": 0, "m": 12, "s": 34, "f": 5}}));
        assert_eq!(
            status_line(&st),
            "Cassette inserted · stopped · time code 00:12:34:05"
        );
        assert_eq!(
            status_line(&TapeStatus::default()),
            "The camera does not report its tape state"
        );
        let p = parse_live(
            r#"{"type":"progress","progress":{"kind":"progress","frames":50,"seconds":2.0,"timecode":{"h":0,"m":0,"s":2,"f":0},"rec":{"year":2004,"month":7,"day":14,"hour":15,"minute":32,"second":10},"scene":1,"damaged_frames":3,"lost_blocks":0}}"#,
        );
        let Some(Live::Progress(p)) = p else {
            panic!("{p:?}")
        };
        assert_eq!(p.timecode.as_deref(), Some("00:00:02:00"));
        assert_eq!(p.date.as_deref(), Some("2004-07-14 15:32"));
        assert_eq!((p.frames, p.damaged), (50, 3));
        assert_eq!(
            parse_live(
                r#"{"type":"event","event":{"kind":"scene","n":2,"file":"scenes/a.dv","cut":"date_jump","rec":null}}"#
            ),
            Some(Live::Scene {
                n: 2,
                file: "scenes/a.dv".into(),
                date: None
            })
        );
        assert_eq!(
            parse_live(r#"{"type":"event","event":{"kind":"warning","message":"bus reset"}}"#),
            Some(Live::Warning("bus reset".into()))
        );
        let c = parse_live(
            r#"{"type":"progress","progress":{"job":2,"jobs":4,"file":"x.dv","seconds_done":5.0,"seconds_total":10.0}}"#,
        );
        assert!(matches!(
            c,
            Some(Live::Convert {
                job: 2,
                jobs: 4,
                ..
            })
        ));
        assert!((convert_fraction(2, 4, 5.0, 10.0) - 0.375).abs() < 1e-9);
        assert_eq!(convert_fraction(1, 0, 0.0, 0.0), 0.0);
        assert_eq!(parse_live(r#"{"type":"result","result":{}}"#), None);
        assert_eq!(parse_live("not json"), None);
        // Lines split across writes, several in one write.
        let mut got = Vec::new();
        {
            let mut w = LineSink::new(|l: &str| got.push(l.to_owned()));
            w.write_all(b"{\"a\":").unwrap();
            w.write_all(b"1}\nsecond\nthi").unwrap();
            w.write_all(b"rd\n").unwrap();
        }
        assert_eq!(got, vec!["{\"a\":1}", "second", "third"]);
    }

    #[test]
    fn scenes_fill_in_while_capturing() {
        let mut l = LiveScenes::default();
        let prog = |frames, damaged| Prog {
            frames,
            seconds: frames as f64 / 25.0,
            timecode: None,
            date: None,
            scene: 1,
            damaged,
            lost_blocks: 0,
        };
        l.scene(0, "scenes/a.dv", Some("2004-07-14 15:32".into()));
        l.progress(&prog(250, 2));
        l.scene(1, "scenes/b.dv", None);
        l.progress(&prog(300, 5));
        assert_eq!(l.rows.len(), 2);
        assert!(!l.rows[0].open && l.rows[1].open);
        assert_eq!((l.rows[0].frames, l.rows[0].damaged), (250, 2));
        assert_eq!((l.rows[1].frames, l.rows[1].damaged), (50, 3));
        assert!((l.rows[1].seconds - 2.0).abs() < 1e-9);
        assert_eq!(scene_title(&l.rows[0]), "Scene 1 · 2004-07-14 15:32");
        assert_eq!(scene_title(&l.rows[1]), "Scene 2 · no recording date");
        assert_eq!(scene_subtitle(&l.rows[0]), "10 s · 2 damaged frames");
        assert_eq!(scene_subtitle(&l.rows[1]), "2 s so far · 3 damaged frames");
        let rows = scenes_of(&json!([{"n": 0, "file": "scenes/a.dv", "frames": 3000,
            "system": "pal", "damaged_frames": 0,
            "rec_start": {"year": 2005, "month": 1, "day": 2, "hour": 3, "minute": 4, "second": 5}}]));
        assert_eq!(scene_subtitle(&rows[0]), "2 min 00 s · no damage");
    }

    fn row(damaged: u64) -> SceneRow {
        SceneRow {
            n: 0,
            file: String::new(),
            date: None,
            frames: 100,
            seconds: 4.0,
            damaged,
            open: false,
        }
    }

    #[test]
    fn verdicts_are_plain_language() {
        let clean: Vec<SceneRow> = (0..14).map(|_| row(0)).collect();
        assert_eq!(
            capture_verdict(&clean, false),
            (Tone::Clean, "All 14 scenes captured, no damage".into())
        );
        let mut some = clean.clone();
        some[1].damaged = 10;
        some[4].damaged = 10;
        some[9].damaged = 5;
        assert_eq!(
            capture_verdict(&some, false),
            (
                Tone::Damaged,
                "3 scenes have 25 damaged frames — try Recover".into()
            )
        );
        assert_eq!(
            capture_verdict(&[row(1)], false).1,
            "1 scene has 1 damaged frame — try Recover"
        );
        assert_eq!(
            capture_verdict(&[row(0)], false).1,
            "The scene was captured, no damage"
        );
        assert_eq!(capture_verdict(&some[..2], true).0, Tone::Stopped);
        assert_eq!(
            capture_verdict(&some[..2], true).1,
            "Stopped: 2 scenes saved so far, 10 damaged frames"
        );
        assert!(capture_verdict(&[], false)
            .1
            .starts_with("No recordings found"));
        assert_eq!(
            recover_verdict(25, 0, false),
            (
                Tone::Clean,
                "Every damaged frame was repaired (damaged frames 25 → 0)".into()
            )
        );
        assert_eq!(
            recover_verdict(25, 7, false),
            (Tone::Damaged, "Better: damaged frames 25 → 7".into())
        );
        assert_eq!(recover_verdict(25, 25, false).0, Tone::Damaged);
        assert_eq!(recover_verdict(0, 0, false).0, Tone::Clean);
        assert_eq!(recover_verdict(25, 9, true).0, Tone::Stopped);
        assert_eq!(
            convert_verdict(4, 0, 0, false),
            (Tone::Clean, "4 MP4 copies made".into())
        );
        assert_eq!(convert_verdict(1, 0, 0, false).1, "1 MP4 copy made");
        assert_eq!(
            convert_verdict(0, 4, 0, false).1,
            "The MP4 copies were already made"
        );
        assert_eq!(convert_verdict(3, 0, 1, false).0, Tone::Damaged);
        assert_eq!(convert_verdict(2, 0, 0, true).0, Tone::Stopped);
        assert!(FFMPEG_MISSING.contains("sudo apt install ffmpeg"));
    }

    #[test]
    fn project_names_never_reuse_a_folder() {
        let t = std::env::temp_dir().join(format!("ds-ui-tape-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        std::fs::create_dir_all(t.join("tape01")).unwrap();
        assert_eq!(next_name(&t), "tape02");
        assert!(project_dir(&t, "tape01").is_err());
        assert!(project_dir(&t, "  ").is_err());
        assert_eq!(
            project_dir(&t, "Summer 2004").unwrap(),
            t.join("Summer_2004")
        );
        std::fs::remove_dir_all(&t).unwrap();
    }

    /// The whole flow against the simulated camcorder: list, status, a
    /// transport button, a capture with damage, recovery, the project read
    /// back, and convert without ffmpeg.
    #[test]
    fn simulated_camera_end_to_end() {
        let t = std::env::temp_dir().join(format!("ds-ui-tape-sim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&t);
        let src = sim("damaged:2");
        let Camera::Found(f) = list(&src) else {
            panic!("no simulated camera")
        };
        assert!(f.simulated && f.name().contains("SIMULATED"), "{f:?}");
        let st = status(&src).unwrap();
        assert_eq!(st.cassette, Some(true));
        assert!(control(Transport::Play, &src).is_ok());

        let out = t.join("tapes").join("tape01");
        let o = CaptureSettings::new(out.clone());
        let stop = AtomicBool::new(false);
        let mut lives = Vec::new();
        let r = run_capture(&o, &src, &stop, &mut |_| {}, &mut |l| lives.push(l)).unwrap();
        assert!(lives.iter().any(|l| matches!(l, Live::Scene { .. })));
        assert!(lives.iter().any(|l| matches!(l, Live::Progress(_))));
        let p = r.project.clone().unwrap();
        assert_eq!(p.scenes.len(), 4, "{r:?}");
        assert_eq!(r.tone, Tone::Damaged, "{}", r.verdict);
        assert!(r.verdict.ends_with("try Recover"), "{}", r.verdict);
        assert!(p.damaged > 0);
        // Never into the same folder again.
        let again = run_capture(&o, &src, &stop, &mut |_| {}, &mut |_| {});
        assert!(again.unwrap_err().contains("already exists"));

        let r = run_recover(&out, 3, &src, &stop, &mut |_| {}, &mut |_| {}).unwrap();
        let q = r.project.unwrap();
        assert!(q.damaged < p.damaged, "{} -> {}", p.damaged, q.damaged);
        assert!(r.verdict.contains(" → "), "{}", r.verdict);
        assert!(q.passes > p.passes, "{} -> {}", p.passes, q.passes);
        assert!(project_summary(&q).starts_with("4 scenes"));
        let back = open_project(&out).unwrap();
        assert_eq!(back.scenes.len(), 4);
        assert!(open_project(&t).is_err());

        // Without ffmpeg: the plain message, nothing else.
        std::env::set_var("DRIVESALVAGE_FFMPEG", t.join("no-ffmpeg"));
        let e = run_convert(&out, &stop, &mut |_| {}, &mut |_| {}).unwrap_err();
        std::env::remove_var("DRIVESALVAGE_FFMPEG");
        assert_eq!(e, FFMPEG_MISSING);
        assert!(!out.join("mp4").exists());

        // Cancel: a clean stop with the project saved.
        let out2 = t.join("tapes").join("tape02");
        let stop = AtomicBool::new(false);
        let mut n = 0;
        let r = run_capture(
            &CaptureSettings::new(out2.clone()),
            &sim("demo:60"),
            &stop,
            &mut |_| {},
            &mut |l| {
                if matches!(l, Live::Progress(_)) {
                    n += 1;
                    if n >= 2 {
                        stop.store(true, Ordering::Relaxed);
                    }
                }
            },
        )
        .unwrap();
        assert_eq!(r.tone, Tone::Stopped, "{}", r.verdict);
        assert!(r.verdict.starts_with("Stopped:"), "{}", r.verdict);
        assert!(out2.join("project.json").exists());
        std::fs::remove_dir_all(&t).unwrap();
    }
}
