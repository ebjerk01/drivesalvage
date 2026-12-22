// SPDX-License-Identifier: GPL-3.0-or-later
//! `dv recover`: multi-pass dropout recovery.
//!
//! Like the optical engine: map what is damaged, go back, read it again, keep
//! the best copy. Damaged frames (video blocks with STA ≠ 0, audio blocks
//! with error samples, blocks lost on the bus) are grouped into ranges. For
//! each range the tape is positioned a few seconds before it (pre-roll, so
//! the heads and the servo settle), played through it and a little beyond,
//! and every frame received is aligned to the captured frame it is (by time
//! code and recording date/time, nearest to where we expect to be; frames
//! with unreadable subcode follow their neighbours). The scene file keeps,
//! block by block, the better copy: an intact block replaces a concealed or
//! damaged one, never the other way round. Several passes, each over what is
//! still damaged. Every frame received is kept in `passes/pass-NNN.dv` with
//! its alignment in `pass-NNN.jsonl`, and the report says what improved.
//!
//! Positioning uses only PLAY, PAUSE, WIND (rewind/fast forward/stop) and the
//! time code in the stream: winding time is estimated from the observed wind
//! speed, then corrected from where playback actually resumes.
//!
//! Provenance: original code. The multi-pass, best-copy approach follows the
//! DVRescue project's public documentation of multi-pass comparison
//! (documentation only, no code) and this project's optical merge engine; the
//! tape is moved only with AV/C PLAY, PAUSE and WIND through
//! [`drivesalvage_firewire`].

use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use serde::Serialize;

use drivesalvage_firewire::{Bus, Camcorder, IsoEvent};

use crate::assemble::{Assembled, DvAssembler, StreamKind};
use crate::capture::{connect, Event};
use crate::dif::{self, sct, System, BLOCK, PER_SEQ};
use crate::frame::{self, FrameInfo};
use crate::project::{self, FrameRec, Pass, WorkLog};

/// How to recover.
#[derive(Debug, Clone, PartialEq)]
pub struct RecoverOptions {
    /// Passes over the damaged ranges.
    pub passes: u32,
    /// Seconds of tape played before a damaged range.
    pub preroll_s: f64,
    /// Seconds played after it.
    pub postroll_s: f64,
    /// Damaged frames closer than this (seconds) form one range.
    pub merge_gap_s: f64,
    /// Wind speed (multiples of play speed) assumed until measured.
    pub wind_speed: f64,
    /// Listen on this channel without plug control.
    pub channel: Option<u8>,
}

impl Default for RecoverOptions {
    fn default() -> Self {
        RecoverOptions {
            passes: 3,
            preroll_s: 3.0,
            postroll_s: 1.0,
            merge_gap_s: 2.0,
            wind_speed: 20.0,
            channel: None,
        }
    }
}

/// A damaged range and what recovery did to it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RangeReport {
    pub first: u64,
    pub last: u64,
    pub start_tc: Option<String>,
    pub damaged_before: u64,
    pub damaged_after: u64,
    pub blocks_before: u64,
    pub blocks_after: u64,
    pub reads: u32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// The result of `dv recover`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RecoverReport {
    pub project: String,
    pub passes_run: u32,
    pub ranges: Vec<RangeReport>,
    pub damaged_frames_before: u64,
    pub damaged_frames_after: u64,
    pub frames_fully_repaired: u64,
    pub frames_improved: u64,
    pub blocks_recovered: u64,
    pub conflicts: u64,
    pub stopped_because: String,
    pub notes: Vec<String>,
}

fn ranges(index: &[FrameRec], gap: u64) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = Vec::new();
    for r in index.iter().filter(|r| r.damaged()) {
        match out.last_mut() {
            Some(l) if r.i <= l.1 + gap => l.1 = r.i,
            _ => out.push((r.i, r.i)),
        }
    }
    out
}

type Key = (Option<u32>, Option<i64>);

fn key(
    tc: Option<drivesalvage_firewire::avc::TimeCode>,
    rec: Option<crate::packs::RecDateTime>,
    fps: u32,
) -> Key {
    (tc.map(|t| t.to_frames(fps)), rec.map(|r| r.epoch()))
}

/// Finds which captured frame a re-read frame is.
struct Aligner {
    by_key: HashMap<Key, Vec<u64>>,
    by_tc: HashMap<u32, Vec<u64>>,
    fps: u32,
    /// Last aligned index.
    last: Option<u64>,
    len: u64,
}

impl Aligner {
    fn new(index: &[FrameRec], fps: u32) -> Aligner {
        let mut by_key: HashMap<Key, Vec<u64>> = HashMap::new();
        let mut by_tc: HashMap<u32, Vec<u64>> = HashMap::new();
        for r in index {
            if r.tc.is_some() || r.rec.is_some() {
                by_key.entry(key(r.tc, r.rec, fps)).or_default().push(r.i);
            }
            if let Some(t) = r.tc {
                by_tc.entry(t.to_frames(fps)).or_default().push(r.i);
            }
        }
        Aligner {
            by_key,
            by_tc,
            fps,
            last: None,
            len: index.len() as u64,
        }
    }

    fn nearest(c: &[u64], near: Option<u64>) -> Option<u64> {
        match near {
            Some(n) => c.iter().copied().min_by_key(|&i| i.abs_diff(n)),
            None if c.len() == 1 => Some(c[0]),
            None => None,
        }
    }

    /// The index of a received frame, `near` the expected position.
    fn align(&mut self, info: &FrameInfo, near: Option<u64>) -> Option<u64> {
        let expect = self.last.map(|l| l + 1).or(near);
        let mut got = None;
        if info.timecode.is_some() || info.rec.is_some() {
            if let Some(c) = self.by_key.get(&key(info.timecode, info.rec, self.fps)) {
                got = Self::nearest(c, expect);
            }
            if got.is_none() {
                if let Some(c) = info
                    .timecode
                    .and_then(|t| self.by_tc.get(&t.to_frames(self.fps)))
                {
                    got = Self::nearest(c, expect);
                }
            }
        }
        // Unreadable subcode: continue from the previous frame.
        if got.is_none() && info.timecode.is_none() && info.rec.is_none() {
            got = self.last.map(|l| l + 1).filter(|&i| i < self.len);
        }
        self.last = got;
        got
    }
}

struct PassFiles {
    dv: File,
    jsonl: File,
    n: u64,
}

/// Run recovery passes over a capture project.
pub fn recover<B: Bus + ?Sized>(
    cam: &mut Camcorder<'_, B>,
    dir: &Path,
    o: &RecoverOptions,
    stop: &dyn Fn() -> bool,
    ev: &mut dyn FnMut(Event),
) -> Result<RecoverReport, String> {
    let (mut proj, mut index) = project::load(dir)?;
    if proj.kind != StreamKind::Dv {
        return Err(
            "recovery works on DV captures (HDV transport streams have no per-frame error status)"
                .into(),
        );
    }
    let sys = proj.system.ok_or("the project has no frames")?;
    let fps = sys.fps();
    let gap = (o.merge_gap_s * fps) as u64;
    let mut log = WorkLog::open(dir);
    let damaged_before = index.iter().filter(|r| r.damaged()).count() as u64;
    let initial = ranges(&index, gap);
    let mut reports: Vec<RangeReport> = initial
        .iter()
        .map(|&(a, b)| {
            let rs = &index[a as usize..=b as usize];
            RangeReport {
                first: a,
                last: b,
                start_tc: index[a as usize].tc.map(|t| t.to_string()),
                damaged_before: rs.iter().filter(|r| r.damaged()).count() as u64,
                damaged_after: 0,
                blocks_before: rs
                    .iter()
                    .map(|r| u64::from(r.bad_v) + u64::from(r.bad_a))
                    .sum(),
                blocks_after: 0,
                reads: 0,
                notes: Vec::new(),
            }
        })
        .collect();
    log.line(
        cam.now().as_millis() as u64,
        &format!(
            "dv recover: {damaged_before} damaged frames in {} ranges",
            initial.len()
        ),
    );
    if initial.is_empty() {
        return Ok(RecoverReport {
            project: dir.display().to_string(),
            passes_run: 0,
            ranges: Vec::new(),
            damaged_frames_before: 0,
            damaged_frames_after: 0,
            frames_fully_repaired: 0,
            frames_improved: 0,
            blocks_recovered: 0,
            conflicts: 0,
            stopped_because: "nothing to recover".into(),
            notes: Vec::new(),
        });
    }
    let conn = connect(cam, o.channel, &mut log)?;
    let mut st = State {
        aligner: Aligner::new(&index, sys.tc_fps()),
        asm: DvAssembler::new(),
        wind_speed: o.wind_speed,
        pos: None,
        improved_frames: std::collections::HashSet::new(),
        pass_frames: std::collections::HashSet::new(),
        blocks: 0,
        conflicts: 0,
    };
    let mut why = format!("{} passes done", o.passes);
    let mut passes_run = 0;
    let first_pass = proj.passes.iter().map(|p| p.n).max().unwrap_or(1) + 1;
    'passes: for k in 0..o.passes {
        let pn = first_pass + k;
        let todo: Vec<(u64, u64)> = ranges(&index, gap);
        if todo.is_empty() {
            why = "every damaged frame was repaired".into();
            break;
        }
        passes_run += 1;
        let started = cam.now().as_millis() as u64;
        let pf = format!("passes/pass-{pn:03}");
        let mut files = PassFiles {
            dv: File::options()
                .create_new(true)
                .write(true)
                .open(dir.join(format!("{pf}.dv")))
                .map_err(|e| format!("{pf}.dv: {e}"))?,
            jsonl: File::options()
                .create_new(true)
                .write(true)
                .open(dir.join(format!("{pf}.jsonl")))
                .map_err(|e| format!("{pf}.jsonl: {e}"))?,
            n: 0,
        };
        let b0 = st.blocks;
        st.pass_frames.clear();
        ev(Event::Status {
            message: format!("pass {pn}: {} damaged ranges", todo.len()),
        });
        log.line(started, &format!("pass {pn}: {} ranges", todo.len()));
        let lost0 = st.asm.stats.lost_data_blocks;
        for &(a, b) in &todo {
            if stop() {
                why = "stopped by the operator".into();
                break 'passes;
            }
            let pre = (o.preroll_s * fps) as u64;
            let post = (o.postroll_s * fps) as u64;
            let target = a.saturating_sub(pre);
            let end = (b + post).min(index.len() as u64 - 1);
            match reread(
                cam, &mut st, &mut index, &proj, dir, sys, target, a, end, pn, &mut files,
                &mut log, stop,
            ) {
                Ok(()) => {}
                Err(e) => {
                    log.line(cam.now().as_millis() as u64, &format!("range {a}-{b}: {e}"));
                    ev(Event::Warning {
                        message: format!("range at frame {a}: {e}"),
                    });
                    if let Some(r) = reports.iter_mut().find(|r| r.first <= a && a <= r.last) {
                        r.notes.push(format!("pass {pn}: {e}"));
                    }
                }
            }
            for r in reports.iter_mut().filter(|r| r.first <= b && a <= r.last) {
                r.reads += 1;
            }
            let fixed = st.improved_frames.len();
            ev(Event::Progress {
                frames: fixed as u64,
                seconds: 0.0,
                timecode: index[a as usize].tc,
                rec: index[a as usize].rec,
                scene: index[a as usize].scene + 1,
                damaged_frames: index.iter().filter(|r| r.damaged()).count() as u64,
                lost_blocks: st.asm.stats.lost_data_blocks,
            });
        }
        let _ = cam.pause();
        let lost = st.asm.stats.lost_data_blocks - lost0;
        proj.passes.push(Pass {
            n: pn,
            kind: "recover".into(),
            started_ms: started,
            ended_ms: cam.now().as_millis() as u64,
            frames_received: files.n,
            frames_improved: st.pass_frames.len() as u64,
            blocks_improved: st.blocks - b0,
            lost_data_blocks: lost,
            notes: Vec::new(),
        });
        project::save(dir, &proj, &index).map_err(|e| format!("saving the project: {e}"))?;
        let _ = files.dv.sync_all();
    }
    let _ = cam.stop();
    let _ = cam.iso_stop();
    let _ = cam.disconnect(&conn);
    for e in cam.take_log() {
        log.line(
            e.t_ms,
            &format!("{} [{:?}]: {}", e.command, e.effect, e.result),
        );
    }
    // Scene damage counts from the index.
    for s in proj.scenes.iter_mut() {
        s.damaged_frames = index
            .iter()
            .filter(|r| r.scene == s.n && r.damaged())
            .count() as u64;
    }
    project::save(dir, &proj, &index).map_err(|e| format!("saving the project: {e}"))?;
    for r in reports.iter_mut() {
        let rs = &index[r.first as usize..=r.last as usize];
        r.damaged_after = rs.iter().filter(|x| x.damaged()).count() as u64;
        r.blocks_after = rs
            .iter()
            .map(|x| u64::from(x.bad_v) + u64::from(x.bad_a))
            .sum();
    }
    let damaged_after = index.iter().filter(|r| r.damaged()).count() as u64;
    let repaired = st
        .improved_frames
        .iter()
        .filter(|&&i| !index[i as usize].damaged())
        .count() as u64;
    log.line(
        cam.now().as_millis() as u64,
        &format!("recovery ended ({why}): damaged frames {damaged_before} -> {damaged_after}, {} blocks recovered", st.blocks),
    );
    Ok(RecoverReport {
        project: dir.display().to_string(),
        passes_run,
        ranges: reports,
        damaged_frames_before: damaged_before,
        damaged_frames_after: damaged_after,
        frames_fully_repaired: repaired,
        frames_improved: st.improved_frames.len() as u64,
        blocks_recovered: st.blocks,
        conflicts: st.conflicts,
        stopped_because: why,
        notes: Vec::new(),
    })
}

struct State {
    aligner: Aligner,
    asm: DvAssembler,
    wind_speed: f64,
    /// Where the tape is (captured-frame index), if known.
    pos: Option<u64>,
    improved_frames: std::collections::HashSet<u64>,
    /// Frames improved in the current pass.
    pass_frames: std::collections::HashSet<u64>,
    blocks: u64,
    conflicts: u64,
}

/// Where playback found the tape.
enum Where {
    /// At this captured frame.
    At(u64),
    /// Blank tape, unknown frames, or no picture: off the captured
    /// recordings (typically past the end, where the capture stopped).
    Lost,
}

/// Play until a frame aligns; returns its index (and processes nothing).
fn locate<B: Bus + ?Sized>(
    cam: &mut Camcorder<'_, B>,
    st: &mut State,
    near: Option<u64>,
    stop: &dyn Fn() -> bool,
) -> Result<Where, String> {
    st.asm.discard();
    st.aligner.last = None;
    let t0 = cam.now();
    let mut unknown = 0u32;
    loop {
        if stop() {
            return Err("stopped".into());
        }
        // Three seconds of blank or foreign tape, or no picture at all.
        if (cam.now() - t0).as_secs_f64() > 6.0 || unknown > 75 {
            return Ok(Where::Lost);
        }
        if let IsoEvent::Packets(pk) = cam
            .iso_read(Duration::from_millis(200))
            .map_err(|e| e.to_string())?
        {
            for p in pk {
                for f in st.asm.push(&p.payload) {
                    if let Some(info) = frame::analyze(&f.data) {
                        if info.blank || (info.timecode.is_none() && info.rec.is_none()) {
                            unknown += 1;
                            continue;
                        }
                        st.aligner.last = None;
                        match st.aligner.align(&info, near) {
                            Some(i) => return Ok(Where::At(i)),
                            None => unknown += 1,
                        }
                    }
                }
            }
        }
    }
}

/// Position the tape a little before `target` (captured-frame index), then
/// play from `target` to `end`, merging frames `first..=end`.
#[allow(clippy::too_many_arguments)]
fn reread<B: Bus + ?Sized>(
    cam: &mut Camcorder<'_, B>,
    st: &mut State,
    index: &mut [FrameRec],
    proj: &project::Project,
    dir: &Path,
    sys: System,
    target: u64,
    first: u64,
    end: u64,
    pass: u32,
    files: &mut PassFiles,
    log: &mut WorkLog,
    stop: &dyn Fn() -> bool,
) -> Result<(), String> {
    let fps = sys.fps();
    let slack = (10.0 * fps) as u64;
    // Seek: wind by an estimate, play, see where we are, correct.
    let mut tries = 0;
    let mut lost = 0;
    loop {
        let here = match st.pos {
            Some(p) => p,
            None => {
                cam.play().map_err(|e| e.to_string())?;
                match locate(cam, st, Some(target), stop)? {
                    Where::At(p) => {
                        st.pos = Some(p);
                        p
                    }
                    Where::Lost => {
                        // Off the recordings: wind back a stretch and look
                        // again (at the start of the tape the rewind stops
                        // by itself).
                        lost += 1;
                        if lost > 30 {
                            return Err("could not find the captured recordings on the tape (is it the same cassette?)".into());
                        }
                        log.line(
                            cam.now().as_millis() as u64,
                            "no captured frame here: winding back",
                        );
                        cam.stop().map_err(|e| e.to_string())?;
                        cam.rewind().map_err(|e| e.to_string())?;
                        cam.sleep(Duration::from_secs(3));
                        cam.stop().map_err(|e| e.to_string())?;
                        continue;
                    }
                }
            }
        };
        if here <= target && target - here <= slack {
            break;
        }
        tries += 1;
        if tries > 8 {
            return Err(format!("could not position the tape before frame {target}"));
        }
        let back = here > target;
        let dist = here.abs_diff(target) as f64 + if back { 2.0 * fps } else { -2.0 * fps };
        let secs = (dist.max(fps) / fps / st.wind_speed).max(0.3);
        cam.stop().map_err(|e| e.to_string())?;
        if back {
            cam.rewind().map_err(|e| e.to_string())?;
        } else {
            cam.fast_forward().map_err(|e| e.to_string())?;
        }
        cam.sleep(Duration::from_secs_f64(secs));
        cam.stop().map_err(|e| e.to_string())?;
        cam.play().map_err(|e| e.to_string())?;
        let Where::At(now) = locate(cam, st, Some(target), stop)? else {
            st.pos = None;
            continue;
        };
        // Learn the wind speed from the distance actually covered (minus
        // the frames played while locating).
        let moved = now.abs_diff(here) as f64;
        if moved > fps && secs >= 1.0 {
            st.wind_speed = (0.5 * st.wind_speed + 0.5 * moved / fps / secs).clamp(2.0, 200.0);
        }
        log.line(
            cam.now().as_millis() as u64,
            &format!(
                "seek to frame {target}: wound {} {secs:.1} s, now at frame {now} (wind speed {:.1}x)",
                if back { "back" } else { "forward" },
                st.wind_speed
            ),
        );
        st.pos = Some(now);
    }
    // Play through the range.
    if !cam
        .transport_state()
        .ok()
        .flatten()
        .is_some_and(|s| s.is_playing())
    {
        cam.play().map_err(|e| e.to_string())?;
    }
    let size = sys.frame_bytes();
    let t0 = cam.now();
    let budget = ((end + 1).saturating_sub(st.pos.unwrap_or(target)) as f64 / fps) + 20.0;
    loop {
        if stop() {
            return Err("stopped".into());
        }
        if (cam.now() - t0).as_secs_f64() > budget {
            st.pos = None;
            return Err("the range did not play through in time".into());
        }
        let pk = match cam
            .iso_read(Duration::from_millis(200))
            .map_err(|e| e.to_string())?
        {
            IsoEvent::Packets(p) => p,
            IsoEvent::BusReset { .. } => {
                st.asm.resync();
                continue;
            }
            IsoEvent::Idle => continue,
        };
        for p in pk {
            for f in st.asm.push(&p.payload) {
                let Some(info) = frame::analyze(&f.data) else {
                    continue;
                };
                if info.blank {
                    continue;
                }
                let near = st.pos.map(|p| p + 1);
                let Some(i) = st.aligner.align(&info, near) else {
                    continue;
                };
                st.pos = Some(i);
                keep(
                    st, index, proj, dir, size, i, first, end, &f, &info, pass, files,
                )?;
                if i >= end {
                    return Ok(());
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn keep(
    st: &mut State,
    index: &mut [FrameRec],
    proj: &project::Project,
    dir: &Path,
    size: usize,
    i: u64,
    first: u64,
    end: u64,
    f: &Assembled,
    info: &FrameInfo,
    pass: u32,
    files: &mut PassFiles,
) -> Result<(), String> {
    files
        .dv
        .write_all(&f.data)
        .map_err(|e| format!("pass file: {e}"))?;
    let rec = &index[i as usize];
    let line = serde_json::json!({
        "n": files.n, "i": i, "tc": info.timecode, "bad_v": info.video_errors,
        "bad_a": info.audio_errors, "miss": f.missing_blocks,
    });
    let _ = writeln!(files.jsonl, "{line}");
    files.n += 1;
    if i < first.saturating_sub(1) || i > end || !rec.damaged() {
        return Ok(());
    }
    let scene = proj
        .scenes
        .get(rec.scene as usize)
        .ok_or("index names a scene that does not exist")?;
    let path = dir.join(&scene.file);
    let mut best =
        project::read_frame(&path, rec.off, size).map_err(|e| format!("{}: {e}", scene.file))?;
    let bits = frame::analyze(&best)
        .and_then(|x| x.audio)
        .or(info.audio)
        .map_or(16, |a| a.bits);
    // Blocks lost on the bus in an earlier pass: if this copy arrived
    // complete, its header, subcode and VAUX blocks replace the stand-ins.
    let mut took_meta = false;
    if rec.miss > 0 && f.missing_blocks == 0 && f.data.len() == best.len() {
        for b in 0..best.len() / BLOCK {
            let s = dif::kind(b % PER_SEQ).0;
            if s != sct::VIDEO && s != sct::AUDIO {
                best[b * BLOCK..(b + 1) * BLOCK]
                    .copy_from_slice(&f.data[b * BLOCK..(b + 1) * BLOCK]);
            }
        }
        took_meta = true;
    }
    let m = frame::merge(&mut best, &f.data, bits);
    st.conflicts += u64::from(m.conflicts);
    if m.improved > 0 || took_meta {
        project::write_frame(&path, rec.off, &best).map_err(|e| format!("{}: {e}", scene.file))?;
        let (v, a) = frame::damage(&best, bits);
        let r = &mut index[i as usize];
        r.bad_v = v as u16;
        r.bad_a = a as u16;
        if took_meta {
            r.miss = 0;
        }
        r.pass = pass;
        if r.tc.is_none() {
            r.tc = frame::analyze(&best).and_then(|x| x.timecode);
        }
        st.blocks += u64::from(m.improved);
        st.improved_frames.insert(i);
        st.pass_frames.insert(i);
    }
    Ok(())
}
