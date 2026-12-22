// SPDX-License-Identifier: GPL-3.0-or-later
//! `dv capture`: play a tape and write its recordings into a capture project.
//!
//! Steps: create the project folder (never an existing one); read the
//! camera's state; optionally rewind to the start; connect its output plug
//! (or listen on a fixed channel); start reception; PLAY (unless the
//! operator plays the tape by hand); assemble frames; skip blank tape; split
//! scenes; write every frame to its scene file and the index; stop at the end
//! of the tape, after a long blank stretch, at a time limit or on request;
//! STOP the tape, disconnect, and write the project and the work log.
//!
//! Everything sent to the camera goes through
//! [`drivesalvage_firewire::Camcorder`] (allow-list and policy): status
//! queries, PLAY, WIND rewind/stop and the plug connection. Nothing that
//! records or writes to the tape exists in that path.
//!
//! Provenance: original code over [`drivesalvage_firewire`] (AV/C Tape
//! Recorder/Player Subunit commands, IEC 61883-1 plug connection) and this
//! crate's parsers; the sequence is our own design (docs/DV-CAPTURE.md).

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;

use drivesalvage_firewire::avc::TimeCode;
use drivesalvage_firewire::unit::{Connection, ConnectionMode};
use drivesalvage_firewire::{rom, Bus, Camcorder, IsoEvent};

use crate::assemble::{self, DvAssembler, HdvAssembler, StreamKind};
use crate::avi;
use crate::dif::System;
use crate::frame::{self, FrameInfo};
use crate::packs::RecDateTime;
use crate::project::{self, DeviceRecord, FrameRec, Pass, Project, Scene, WorkLog};
use crate::scene::{Cut, SceneRules, Splitter};

/// How to capture.
#[derive(Debug, Clone, PartialEq)]
pub struct CaptureOptions {
    /// The project folder to create.
    pub out: PathBuf,
    /// Rewind to the start of the tape first.
    pub from_start: bool,
    /// Send transport commands (PLAY, STOP, rewind). Off: the operator plays
    /// the tape on the camera; we only listen.
    pub control: bool,
    /// Stop after this much continuous blank tape (seconds).
    pub max_blank_s: f64,
    /// Stop after this much captured video (seconds).
    pub max_seconds: Option<f64>,
    pub rules: SceneRules,
    /// Also write each scene as DV-AVI type 2.
    pub avi: bool,
    pub riff_limit: u64,
    /// Listen on this channel without plug control.
    pub channel: Option<u8>,
    /// Give up waiting for the first frame after this long (seconds).
    pub start_timeout_s: f64,
    /// The stream counts as ended after this long without packets (seconds).
    pub end_timeout_s: f64,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        CaptureOptions {
            out: PathBuf::new(),
            from_start: true,
            control: true,
            max_blank_s: 10.0,
            max_seconds: None,
            rules: SceneRules::default(),
            avi: false,
            riff_limit: avi::RIFF_LIMIT,
            channel: None,
            start_timeout_s: 20.0,
            end_timeout_s: 5.0,
        }
    }
}

/// Something worth telling the operator while a capture or recovery runs.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    Status {
        message: String,
    },
    Progress {
        frames: u64,
        seconds: f64,
        timecode: Option<TimeCode>,
        rec: Option<RecDateTime>,
        scene: u32,
        damaged_frames: u64,
        lost_blocks: u64,
    },
    Scene {
        n: u32,
        file: String,
        cut: Cut,
        rec: Option<RecDateTime>,
    },
    Warning {
        message: String,
    },
}

/// What a capture did.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CaptureReport {
    pub project: String,
    pub kind: StreamKind,
    pub system: Option<System>,
    pub frames: u64,
    pub seconds: f64,
    pub blank_frames: u64,
    pub damaged_frames: u64,
    pub lost_data_blocks: u64,
    pub scenes: Vec<Scene>,
    pub stopped_because: String,
    pub avi_files: Vec<String>,
    pub notes: Vec<String>,
}

pub(crate) fn device_record<B: Bus + ?Sized>(cam: &Camcorder<'_, B>) -> DeviceRecord {
    let r = rom::parse(&cam.node().rom);
    DeviceRecord {
        node: cam.node().path.clone(),
        guid: r.guid,
        vendor: r.vendor_name,
        model: r.model_name,
    }
}

/// Rewind to the start of the tape and wait until the transport stops.
pub(crate) fn rewind_to_start<B: Bus + ?Sized>(
    cam: &mut Camcorder<'_, B>,
    log: &mut WorkLog,
    stop: &dyn Fn() -> bool,
    ev: &mut dyn FnMut(Event),
) -> Result<(), String> {
    cam.stop().map_err(|e| e.to_string())?;
    cam.rewind().map_err(|e| e.to_string())?;
    log.line(
        cam.now().as_millis() as u64,
        "WIND REWIND to the start of the tape",
    );
    let t0 = cam.now();
    let mut last_note = Duration::ZERO;
    loop {
        if stop() {
            let _ = cam.stop();
            return Err("stopped by the operator while rewinding".into());
        }
        cam.sleep(Duration::from_millis(500));
        let st = cam.transport_state().map_err(|e| e.to_string())?;
        if st.is_some_and(|s| !s.is_winding()) {
            break;
        }
        if cam.now() - last_note >= Duration::from_secs(5) {
            last_note = cam.now();
            let tc = cam.time_code().ok().flatten();
            ev(Event::Status {
                message: format!(
                    "rewinding{}",
                    tc.map(|t| format!(" (at {t})")).unwrap_or_default()
                ),
            });
        }
        if cam.now() - t0 > Duration::from_secs(900) {
            let _ = cam.stop();
            return Err("the tape did not reach its start within 15 minutes".into());
        }
    }
    log.line(cam.now().as_millis() as u64, "at the start of the tape");
    Ok(())
}

/// Connect the output (or listen on a fixed channel).
pub(crate) fn connect<B: Bus + ?Sized>(
    cam: &mut Camcorder<'_, B>,
    channel: Option<u8>,
    log: &mut WorkLog,
) -> Result<Connection, String> {
    let c = match channel {
        Some(ch) => Connection {
            plug: 0,
            channel: ch,
            mode: ConnectionMode::Listen,
            bandwidth: 0,
        },
        None => cam
            .connect()
            .map_err(|e| format!("cannot connect to the camcorder's output: {e}"))?,
    };
    log.line(
        cam.now().as_millis() as u64,
        &format!("receiving channel {} ({:?})", c.channel, c.mode),
    );
    cam.iso_start(&c, 4096).map_err(|e| e.to_string())?;
    Ok(c)
}

struct OpenScene {
    meta: Scene,
    file: File,
}

fn scene_stem(n: u32, info: &FrameInfo) -> String {
    match (info.rec, info.timecode) {
        (Some(r), _) => r.file_stem(),
        (None, Some(t)) => format!(
            "scene-{n:03}_tc-{:02}-{:02}-{:02}-{:02}",
            t.h, t.m, t.s, t.f
        ),
        (None, None) => format!("scene-{n:03}"),
    }
}

/// The capture writer: scenes and index.
struct Writer {
    dir: PathBuf,
    project: Project,
    index: Vec<FrameRec>,
    open: Option<OpenScene>,
    splitter: Splitter,
    damaged: u64,
    last_key: Option<(TimeCode, Option<RecDateTime>)>,
    /// Repeated still frames skipped.
    repeated: u64,
}

impl Writer {
    fn close_scene(&mut self) {
        if let Some(s) = self.open.take() {
            let _ = s.file.sync_all();
            self.project.scenes.push(s.meta);
        }
    }

    fn add(
        &mut self,
        data: &[u8],
        info: &FrameInfo,
        missing: u32,
        ev: &mut dyn FnMut(Event),
    ) -> Result<(), String> {
        if info.blank {
            self.splitter.blank();
            self.project.blank_frames += 1;
            return Ok(());
        }
        // A camcorder repeats the frame under the head while it pauses or
        // starts playing; on tape, two neighbouring frames never share a
        // time code and recording time. Keep the first copy only.
        if let Some(tc) = info.timecode {
            if self.last_key == Some((tc, info.rec)) {
                self.repeated += 1;
                return Ok(());
            }
            self.last_key = Some((tc, info.rec));
        }
        let cut = self.splitter.next(info);
        if let Some(cut) = cut.or(if self.open.is_none() {
            Some(Cut::First)
        } else {
            None
        }) {
            self.close_scene();
            let n = self.project.scenes.len() as u32;
            let path = project::free_name(&self.dir.join("scenes"), &scene_stem(n + 1, info), "dv");
            let file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            let rel = path
                .strip_prefix(&self.dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            ev(Event::Scene {
                n,
                file: rel.clone(),
                cut,
                rec: info.rec,
            });
            self.open = Some(OpenScene {
                meta: Scene {
                    n,
                    file: rel,
                    cut,
                    first_frame: self.index.len() as u64,
                    frames: 0,
                    system: info.system,
                    aspect: info.aspect,
                    audio: info.audio,
                    rec_start: info.rec,
                    rec_end: info.rec,
                    tc_start: info.timecode,
                    tc_end: info.timecode,
                    damaged_frames: 0,
                },
                file,
            });
        }
        let s = self.open.as_mut().ok_or("no scene open")?;
        s.file
            .write_all(data)
            .map_err(|e| format!("writing {}: {e}", s.meta.file))?;
        let m = &mut s.meta;
        m.rec_start = m.rec_start.or(info.rec);
        m.rec_end = info.rec.or(m.rec_end);
        m.tc_start = m.tc_start.or(info.timecode);
        m.tc_end = info.timecode.or(m.tc_end);
        m.aspect = m.aspect.or(info.aspect);
        m.audio = m.audio.or(info.audio);
        if info.damaged() || missing > 0 {
            m.damaged_frames += 1;
            self.damaged += 1;
        }
        self.index.push(FrameRec {
            i: self.index.len() as u64,
            scene: m.n,
            off: m.frames as u32,
            tc: info.timecode,
            rec: info.rec,
            bad_v: info.video_errors,
            bad_a: info.audio_errors,
            miss: missing,
            pass: 1,
        });
        m.frames += 1;
        if self.project.system.is_none() {
            self.project.system = Some(info.system);
        }
        Ok(())
    }
}

/// Capture a tape into a new project folder.
pub fn capture<B: Bus + ?Sized>(
    cam: &mut Camcorder<'_, B>,
    o: &CaptureOptions,
    stop: &dyn Fn() -> bool,
    ev: &mut dyn FnMut(Event),
) -> Result<CaptureReport, String> {
    if o.out.exists() {
        return Err(format!(
            "{} already exists; choose a new project folder (use dv recover to add passes to a project)",
            o.out.display()
        ));
    }
    fs::create_dir_all(o.out.join("scenes"))
        .map_err(|e| format!("cannot create {}: {e}", o.out.display()))?;
    fs::create_dir_all(o.out.join("passes")).map_err(|e| e.to_string())?;
    let mut log = WorkLog::open(&o.out);
    let ms = |cam: &Camcorder<'_, B>| cam.now().as_millis() as u64;
    let dev = device_record(cam);
    log.line(
        ms(cam),
        &format!(
            "dv capture from {} ({} {}, GUID {}), policy {:?}",
            dev.node,
            dev.vendor.as_deref().unwrap_or("?"),
            dev.model.as_deref().unwrap_or("?"),
            dev.guid,
            cam.policy()
        ),
    );
    let mut notes = Vec::new();
    if o.control {
        if let Ok(Some(m)) = cam.medium_info() {
            if m.tape_present() == Some(false) {
                return Err("the camcorder reports no cassette".into());
            }
        }
        let st = cam.transport_state().map_err(|e| e.to_string())?;
        log.line(
            ms(cam),
            &format!(
                "transport: {}",
                st.map(|s| s.describe()).unwrap_or("not reported".into())
            ),
        );
        if o.from_start {
            ev(Event::Status {
                message: "rewinding to the start of the tape".into(),
            });
            rewind_to_start(cam, &mut log, stop, ev)?;
        }
    } else {
        notes.push("manual playback: no transport commands were sent".into());
    }
    let conn = connect(cam, o.channel, &mut log)?;
    let result = run(cam, o, &conn, &mut log, stop, ev);
    // Always stop the tape and release the connection.
    if o.control {
        if let Err(e) = cam.stop() {
            notes.push(format!("STOP failed: {e}"));
        }
    }
    let _ = cam.iso_stop();
    if let Err(e) = cam.disconnect(&conn) {
        notes.push(format!("disconnect failed: {e}"));
    }
    for e in cam.take_log() {
        log.line(
            e.t_ms,
            &format!("{} [{:?}]: {}", e.command, e.effect, e.result),
        );
    }
    let RunResult {
        mut w,
        lost,
        why,
        started_ms,
    } = result?;
    w.close_scene();
    w.project.passes.push(Pass {
        n: 1,
        kind: "capture".into(),
        started_ms,
        ended_ms: ms(cam),
        frames_received: w.index.len() as u64 + w.project.blank_frames,
        frames_improved: 0,
        blocks_improved: 0,
        lost_data_blocks: lost,
        notes: notes.clone(),
    });
    // Pass record of what arrived.
    let mut pl = Vec::new();
    for r in &w.index {
        let _ = serde_json::to_writer(&mut pl, r);
        pl.push(b'\n');
    }
    let _ = project::write_atomic(&o.out.join("passes/pass-001.jsonl"), &pl);
    project::save(&o.out, &w.project, &w.index).map_err(|e| format!("saving the project: {e}"))?;
    log.line(ms(cam), &format!("capture ended: {why}"));
    let mut avi_files = Vec::new();
    if o.avi {
        for s in &w.project.scenes {
            let src = o.out.join(&s.file);
            let dst = src.with_extension("avi");
            match dv_to_avi(&src, &dst, o.riff_limit, stop) {
                Ok(_) => avi_files.push(
                    dst.strip_prefix(&o.out)
                        .unwrap_or(&dst)
                        .to_string_lossy()
                        .into_owned(),
                ),
                Err(e) => notes.push(format!("AVI for {}: {e}", s.file)),
            }
        }
    }
    let fps = w.project.system.map_or(25.0, System::fps);
    Ok(CaptureReport {
        project: o.out.display().to_string(),
        kind: w.project.kind,
        system: w.project.system,
        frames: w.index.len() as u64,
        seconds: w.index.len() as f64 / fps,
        blank_frames: w.project.blank_frames,
        damaged_frames: w.damaged,
        lost_data_blocks: lost,
        scenes: w.project.scenes.clone(),
        stopped_because: why,
        avi_files,
        notes,
    })
}

struct RunResult {
    w: Writer,
    lost: u64,
    why: String,
    started_ms: u64,
}

fn run<B: Bus + ?Sized>(
    cam: &mut Camcorder<'_, B>,
    o: &CaptureOptions,
    conn: &Connection,
    log: &mut WorkLog,
    stop: &dyn Fn() -> bool,
    ev: &mut dyn FnMut(Event),
) -> Result<RunResult, String> {
    let started_ms = cam.now().as_millis() as u64;
    if o.control {
        cam.play().map_err(|e| e.to_string())?;
        log.line(started_ms, "PLAY");
    }
    let mut w = Writer {
        dir: o.out.clone(),
        project: Project::new(StreamKind::Dv, device_record(cam), o.rules),
        index: Vec::new(),
        open: None,
        splitter: Splitter::new(o.rules),
        damaged: 0,
        last_key: None,
        repeated: 0,
    };
    let mut dv = DvAssembler::new();
    let mut hdv = HdvAssembler::new();
    let mut kind: Option<StreamKind> = None;
    let mut ts_file: Option<File> = None;
    let t_start = cam.now();
    let mut last_data = cam.now();
    let mut last_poll = cam.now();
    let mut blank_run = 0u64;
    let mut frames_seen = 0u64;
    let mut last_progress = 0u64;
    let why: String;
    'outer: loop {
        if stop() {
            why = "stopped by the operator".into();
            break;
        }
        let e = cam
            .iso_read(Duration::from_millis(200))
            .map_err(|e| e.to_string())?;
        match e {
            IsoEvent::BusReset { generation } => {
                ev(Event::Warning {
                    message: format!(
                        "bus reset (generation {generation}); restoring the connection"
                    ),
                });
                log.line(cam.now().as_millis() as u64, "bus reset");
                if let Err(e) = cam.restore(conn) {
                    log.line(
                        cam.now().as_millis() as u64,
                        &format!("restore failed: {e}"),
                    );
                }
                dv.resync();
                hdv.resync();
            }
            IsoEvent::Idle => {}
            IsoEvent::Packets(pk) => {
                for p in pk {
                    if kind.is_none() {
                        kind = assemble::stream_kind(&p.payload).filter(|_| p.payload.len() > 8);
                        if kind == Some(StreamKind::Hdv) {
                            w.project.kind = StreamKind::Hdv;
                            let path = o.out.join("capture.m2t");
                            ts_file = Some(
                                fs::OpenOptions::new()
                                    .write(true)
                                    .create_new(true)
                                    .open(&path)
                                    .map_err(|e| format!("{}: {e}", path.display()))?,
                            );
                            w.project.hdv_file = Some("capture.m2t".into());
                            log.line(cam.now().as_millis() as u64, "HDV (MPEG-2 TS) stream");
                        }
                    }
                    match kind {
                        Some(StreamKind::Dv) => {
                            for f in dv.push(&p.payload) {
                                last_data = cam.now();
                                frames_seen += 1;
                                let Some(info) = frame::analyze(&f.data) else {
                                    continue;
                                };
                                blank_run = if info.blank { blank_run + 1 } else { 0 };
                                w.add(&f.data, &info, f.missing_blocks, ev)?;
                                let fps = info.system.fps();
                                if blank_run as f64 > o.max_blank_s * fps {
                                    why = format!(
                                        "{:.0} s of blank tape (end of the recordings)",
                                        o.max_blank_s
                                    );
                                    break 'outer;
                                }
                                if o.max_seconds
                                    .is_some_and(|m| w.index.len() as f64 >= m * fps)
                                {
                                    why = "time limit reached".into();
                                    break 'outer;
                                }
                                if frames_seen - last_progress >= 25 {
                                    last_progress = frames_seen;
                                    ev(Event::Progress {
                                        frames: w.index.len() as u64,
                                        seconds: w.index.len() as f64 / fps,
                                        timecode: info.timecode,
                                        rec: info.rec,
                                        scene: w.project.scenes.len() as u32 + 1,
                                        damaged_frames: w.damaged,
                                        lost_blocks: dv.stats.lost_data_blocks,
                                    });
                                }
                            }
                        }
                        Some(StreamKind::Hdv) => {
                            let ts = hdv.push(&p.payload);
                            if !ts.is_empty() {
                                last_data = cam.now();
                                if let Some(f) = ts_file.as_mut() {
                                    f.write_all(&ts)
                                        .map_err(|e| format!("writing capture.m2t: {e}"))?;
                                }
                            }
                            let secs = (cam.now() - t_start).as_secs_f64();
                            if o.max_seconds.is_some_and(|m| secs >= m) {
                                why = "time limit reached".into();
                                break 'outer;
                            }
                        }
                        None => {}
                    }
                }
            }
        }
        let now = cam.now();
        let received = frames_seen > 0 || hdv.stats.ts_packets > 0;
        if !received && (now - t_start).as_secs_f64() > o.start_timeout_s {
            return Err("no DV stream arrived: is the camcorder in VCR/PLAY mode with a tape, and the FireWire cable plugged in?".into());
        }
        if received && (now - last_data).as_secs_f64() > o.end_timeout_s {
            why = "the stream ended (end of tape or the camera stopped)".into();
            break;
        }
        if o.control && received && now - last_poll >= Duration::from_secs(2) {
            last_poll = now;
            if let Ok(Some(st)) = cam.transport_state() {
                if !st.is_playing() {
                    // Drain what is still in flight.
                    for _ in 0..3 {
                        if let Ok(IsoEvent::Packets(pk)) = cam.iso_read(Duration::from_millis(50)) {
                            for p in pk {
                                for f in dv.push(&p.payload) {
                                    if let Some(info) = frame::analyze(&f.data) {
                                        w.add(&f.data, &info, f.missing_blocks, ev)?;
                                    }
                                }
                            }
                        }
                    }
                    why = format!("the camera stopped ({}): end of tape", st.describe());
                    break;
                }
            }
        }
    }
    if let Some(f) = dv.flush() {
        if let Some(info) = frame::analyze(&f.data) {
            w.add(&f.data, &info, f.missing_blocks, ev)?;
        }
    }
    if let Some(f) = ts_file.take() {
        let _ = f.sync_all();
    }
    w.project.hdv_lost_ts_packets = hdv.stats.lost_ts_packets;
    log.line(
        cam.now().as_millis() as u64,
        &format!(
            "assembler: {} packets, {} empty, {} frames ({} incomplete), {} data blocks lost, {} bad CIP, {} bad block IDs",
            dv.stats.packets,
            dv.stats.empty_packets,
            dv.stats.frames,
            dv.stats.incomplete_frames,
            dv.stats.lost_data_blocks,
            dv.stats.bad_cip,
            dv.stats.bad_block_ids
        ),
    );
    if w.repeated > 0 {
        log.line(
            cam.now().as_millis() as u64,
            &format!(
                "{} repeated still frames skipped (pause or start of playback)",
                w.repeated
            ),
        );
    }
    let lost = dv.stats.lost_data_blocks + hdv.stats.lost_ts_packets;
    Ok(RunResult {
        w,
        lost,
        why,
        started_ms,
    })
}

/// Write a raw DV file as DV-AVI type 2 (audio: the first stereo pair).
pub fn dv_to_avi(
    src: &Path,
    dst: &Path,
    riff_limit: u64,
    stop: &dyn Fn() -> bool,
) -> Result<avi::AviStats, String> {
    let mut f = File::open(src).map_err(|e| format!("{}: {e}", src.display()))?;
    let mut first = vec![0u8; 144_000];
    let n = read_full(&mut f, &mut first[..120_000])?;
    if n < 120_000 {
        return Err(format!("{}: no DV frame", src.display()));
    }
    let sys =
        crate::dif::header_system(&first).ok_or(format!("{}: not a DV file", src.display()))?;
    let size = sys.frame_bytes();
    if size > 120_000 {
        read_full(&mut f, &mut first[120_000..])?;
    }
    first.truncate(size);
    let audio = frame::analyze(&first).and_then(|i| i.audio);
    let rate = audio.map(|a| a.rate);
    let mut w = avi::AviWriter::create(dst, sys, rate, riff_limit)
        .map_err(|e| format!("{}: {e}", dst.display()))?;
    let mut k = 0u64;
    let mut buf = first;
    loop {
        if stop() {
            drop(w);
            let _ = fs::remove_file(dst);
            return Err("stopped".into());
        }
        let pcm = match (rate, frame::analyze(&buf).and_then(|i| i.audio)) {
            (Some(r), Some(a)) if a.rate == r => crate::audio::extract(&buf, sys, &a).pair1,
            (Some(r), _) => vec![0i16; 2 * crate::synth::samples_in_frame(sys, r, k) as usize],
            (None, _) => Vec::new(),
        };
        w.write_frame(&buf, &pcm)
            .map_err(|e| format!("{}: {e}", dst.display()))?;
        k += 1;
        if read_full(&mut f, &mut buf)? < size {
            break;
        }
    }
    w.finish().map_err(|e| format!("{}: {e}", dst.display()))
}

fn read_full(f: &mut File, buf: &mut [u8]) -> Result<usize, String> {
    use std::io::Read;
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(n)
}
