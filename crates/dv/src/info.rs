// SPDX-License-Identifier: GPL-3.0-or-later
//! `dv info`: what a DV file, DV-AVI file, HDV transport stream or capture
//! project contains: system, scenes (split by the same rules as a capture),
//! recording dates, time codes, audio mode and damage per scene.
//!
//! Every input is untrusted: truncated, bit-flipped or foreign files give a
//! report (with notes), never a panic.
//!
//! Provenance: original code over this crate's DIF, pack and AVI parsers (see
//! their notes); transport streams are recognised by the ISO/IEC 13818-1 sync
//! byte 47h and 188-byte packets.

use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use serde::Serialize;

use drivesalvage_firewire::avc::TimeCode;

use crate::dif::{self, System};
use crate::frame::{self, FrameInfo};
use crate::packs::{Aspect, AudioInfo, RecDateTime};
use crate::project::{self, Project};
use crate::scene::{Cut, SceneRules, Splitter};

/// One scene found in a file.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SceneSummary {
    pub n: u32,
    pub cut: Cut,
    pub first_frame: u64,
    pub frames: u64,
    pub rec_start: Option<RecDateTime>,
    pub rec_end: Option<RecDateTime>,
    pub tc_start: Option<TimeCode>,
    pub tc_end: Option<TimeCode>,
    pub aspect: Option<Aspect>,
    pub audio: Option<AudioInfo>,
    pub damaged_frames: u64,
}

/// A DV stream (raw `.dv` or DV-AVI).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DvFileInfo {
    pub path: String,
    pub container: &'static str,
    pub system: Option<System>,
    pub frames: u64,
    pub seconds: f64,
    pub blank_frames: u64,
    /// Frames that are not DV frames at all.
    pub unreadable_frames: u64,
    pub damaged_frames: u64,
    pub video_error_blocks: u64,
    pub concealed_blocks: u64,
    pub audio_error_blocks: u64,
    pub scenes: Vec<SceneSummary>,
    pub notes: Vec<String>,
}

/// An MPEG-2 transport stream (HDV).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TsInfo {
    pub path: String,
    pub packets: u64,
    pub bad_sync: u64,
    /// Continuity counter jumps (lost or damaged packets).
    pub cc_errors: u64,
    /// (PID, packets).
    pub pids: Vec<(u16, u64)>,
    pub trailing_bytes: u64,
}

/// A capture project.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProjectInfo {
    pub path: String,
    pub frames: u64,
    pub seconds: f64,
    pub damaged_frames: u64,
    pub project: Project,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Info {
    Dv(DvFileInfo),
    Ts(TsInfo),
    Project(ProjectInfo),
}

/// Describe `path` (file or project folder).
pub fn info(path: &Path, stop: &dyn Fn() -> bool) -> Result<Info, String> {
    if path.is_dir() {
        if !path.join(project::PROJECT_FILE).exists() {
            return Err(format!(
                "{} is a folder but not a capture project (no project.json)",
                path.display()
            ));
        }
        let (p, index) = project::load(path)?;
        let fps = p.system.map_or(25.0, System::fps);
        return Ok(Info::Project(ProjectInfo {
            path: path.display().to_string(),
            frames: index.len() as u64,
            seconds: index.len() as f64 / fps,
            damaged_frames: index.iter().filter(|r| r.damaged()).count() as u64,
            project: p,
        }));
    }
    let mut f = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut head = [0u8; 12];
    let n = read_up_to(&mut f, &mut head).map_err(|e| e.to_string())?;
    f.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    if n >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"AVI " {
        let frames = avi_frames(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut it = frames.into_iter().map(Ok);
        return Ok(Info::Dv(dv_info(path, "avi", &mut it, stop)));
    }
    if n >= 1 && head[0] == 0x47 && !is_dv_header(&head) {
        return ts_info(path, f, stop).map(Info::Ts);
    }
    let sys = detect_system(&mut f).map_err(|e| e.to_string())?;
    let Some(sys) = sys else {
        return Err(format!(
            "{}: not a DV stream, DV-AVI or MPEG transport stream (no DV header block found)",
            path.display()
        ));
    };
    let size = sys.frame_bytes();
    let mut r = BufReader::with_capacity(1 << 20, f);
    let mut it = std::iter::from_fn(move || {
        let mut buf = vec![0u8; size];
        match read_up_to(&mut r, &mut buf) {
            Ok(0) => None,
            Ok(k) if k < size => Some(Err(k)),
            Ok(_) => Some(Ok(buf)),
            Err(_) => Some(Err(0)),
        }
    });
    Ok(Info::Dv(dv_info(path, "dv", &mut it, stop)))
}

fn is_dv_header(b: &[u8]) -> bool {
    b.len() >= 3 && b[0] >> 5 == dif::sct::HEADER && b[1] >> 4 == 0 && b[2] == 0 && b[0] & 0x10 != 0
}

fn read_up_to(r: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

fn detect_system(f: &mut File) -> io::Result<Option<System>> {
    let mut buf = vec![0u8; System::Pal.frame_bytes()];
    let n = read_up_to(f, &mut buf)?;
    f.seek(SeekFrom::Start(0))?;
    if n < dif::BLOCK || !is_dv_header(&buf) {
        return Ok(None);
    }
    if let Some(s) = dif::header_system(&buf[..n.max(dif::BLOCK)]) {
        return Ok(Some(s));
    }
    // Header DSF unreadable: guess from the file size.
    let len = f.metadata()?.len();
    Ok(if len % System::Pal.frame_bytes() as u64 == 0 {
        Some(System::Pal)
    } else if len % System::Ntsc.frame_bytes() as u64 == 0 {
        Some(System::Ntsc)
    } else {
        Some(System::Pal)
    })
}

/// Frames of a DV-AVI file (video chunks of DV frame size).
fn avi_frames(path: &Path) -> io::Result<Vec<Vec<u8>>> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    let mut out = Vec::new();
    walk(&mut f, 0, len, 0, &mut out)?;
    Ok(out)
}

fn walk(f: &mut File, mut at: u64, end: u64, depth: u32, out: &mut Vec<Vec<u8>>) -> io::Result<()> {
    if depth > 4 {
        return Ok(());
    }
    while at + 8 <= end {
        f.seek(SeekFrom::Start(at))?;
        let mut h = [0u8; 12];
        if read_up_to(f, &mut h)? < 8 {
            break;
        }
        let id = &h[0..4];
        let size = u64::from(u32::from_le_bytes([h[4], h[5], h[6], h[7]]));
        let body = at + 8;
        let next = body + size + (size & 1);
        if id == b"RIFF" || id == b"LIST" {
            walk(f, body + 4, (body + size).min(end), depth + 1, out)?;
        } else if (id[2..4] == *b"dc" || id[2..4] == *b"db")
            && System::from_frame_len(size as usize).is_some()
            && body + size <= end
        {
            let mut v = vec![0u8; size as usize];
            f.seek(SeekFrom::Start(body))?;
            if read_up_to(f, &mut v)? == v.len() {
                out.push(v);
            }
        }
        if next <= at {
            break;
        }
        at = next;
    }
    Ok(())
}

fn summary(n: u32, cut: Cut, i: u64, fi: &FrameInfo) -> SceneSummary {
    SceneSummary {
        n,
        cut,
        first_frame: i,
        frames: 0,
        rec_start: fi.rec,
        rec_end: fi.rec,
        tc_start: fi.timecode,
        tc_end: fi.timecode,
        aspect: fi.aspect,
        audio: fi.audio,
        damaged_frames: 0,
    }
}

/// Scan DV frames (`Err(bytes)` for a short or unreadable frame).
pub fn dv_info(
    path: &Path,
    container: &'static str,
    frames: &mut dyn Iterator<Item = Result<Vec<u8>, usize>>,
    stop: &dyn Fn() -> bool,
) -> DvFileInfo {
    let mut out = DvFileInfo {
        path: path.display().to_string(),
        container,
        system: None,
        frames: 0,
        seconds: 0.0,
        blank_frames: 0,
        unreadable_frames: 0,
        damaged_frames: 0,
        video_error_blocks: 0,
        concealed_blocks: 0,
        audio_error_blocks: 0,
        scenes: Vec::new(),
        notes: Vec::new(),
    };
    let mut split = Splitter::new(SceneRules::default());
    let mut i = 0u64;
    for fr in frames {
        if stop() {
            out.notes.push("stopped before the end of the file".into());
            break;
        }
        let data = match fr {
            Ok(d) => d,
            Err(k) => {
                out.notes
                    .push(format!("{k} trailing bytes are not a whole frame"));
                break;
            }
        };
        let Some(fi) = frame::analyze(&data) else {
            out.unreadable_frames += 1;
            continue;
        };
        out.frames += 1;
        out.system.get_or_insert(fi.system);
        if fi.blank {
            out.blank_frames += 1;
            split.blank();
            i += 1;
            continue;
        }
        out.video_error_blocks += u64::from(fi.video_errors);
        out.concealed_blocks += u64::from(fi.video_concealed);
        out.audio_error_blocks += u64::from(fi.audio_errors);
        if let Some(cut) = split.next(&fi) {
            let n = out.scenes.len() as u32;
            out.scenes.push(summary(n, cut, i, &fi));
        } else if out.scenes.is_empty() {
            out.scenes.push(summary(0, Cut::First, i, &fi));
        }
        let s = out.scenes.last_mut().expect("a scene exists");
        s.frames += 1;
        if fi.rec.is_some() {
            s.rec_end = fi.rec;
            s.rec_start = s.rec_start.or(fi.rec);
        }
        if fi.timecode.is_some() {
            s.tc_end = fi.timecode;
            s.tc_start = s.tc_start.or(fi.timecode);
        }
        s.aspect = s.aspect.or(fi.aspect);
        s.audio = s.audio.or(fi.audio);
        if fi.damaged() {
            s.damaged_frames += 1;
            out.damaged_frames += 1;
        }
        i += 1;
    }
    out.seconds = out.frames as f64 / out.system.map_or(25.0, System::fps);
    if out.unreadable_frames > 0 {
        out.notes.push(format!(
            "{} frames are not valid DV frames",
            out.unreadable_frames
        ));
    }
    out
}

fn ts_info(path: &Path, f: File, stop: &dyn Fn() -> bool) -> Result<TsInfo, String> {
    let mut r = BufReader::with_capacity(1 << 20, f);
    let mut out = TsInfo {
        path: path.display().to_string(),
        packets: 0,
        bad_sync: 0,
        cc_errors: 0,
        pids: Vec::new(),
        trailing_bytes: 0,
    };
    let mut cc: std::collections::HashMap<u16, (u8, u64)> = std::collections::HashMap::new();
    let mut p = [0u8; 188];
    loop {
        if stop() {
            break;
        }
        let n = read_up_to(&mut r, &mut p).map_err(|e| e.to_string())?;
        if n < 188 {
            out.trailing_bytes = n as u64;
            break;
        }
        out.packets += 1;
        if p[0] != 0x47 {
            out.bad_sync += 1;
            continue;
        }
        let pid = u16::from(p[1] & 0x1F) << 8 | u16::from(p[2]);
        let has_payload = p[3] & 0x10 != 0;
        let c = p[3] & 0x0F;
        let e = cc.entry(pid).or_insert((c.wrapping_sub(1) & 0x0F, 0));
        if pid != 0x1FFF && has_payload && c != (e.0 + 1) & 0x0F && c != e.0 {
            out.cc_errors += 1;
        }
        if has_payload {
            e.0 = c;
        }
        e.1 += 1;
    }
    let mut pids: Vec<(u16, u64)> = cc.into_iter().map(|(k, v)| (k, v.1)).collect();
    pids.sort_unstable();
    out.pids = pids;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synth::{SynthTape, TapeSpec};
    use std::io::Write;

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("dvinfo-{}-{name}", std::process::id()));
        let _ = std::fs::remove_file(&d);
        d
    }

    #[test]
    fn raw_dv_scenes_and_hostile_files() {
        let t = SynthTape::new(TapeSpec::demo(System::Pal, 2, false));
        let p = tmp("a.dv");
        let mut f = File::create(&p).unwrap();
        for pos in 0..260 {
            f.write_all(&t.clean_frame(pos)).unwrap();
        }
        f.write_all(&[1, 2, 3]).unwrap();
        drop(f);
        let Info::Dv(i) = info(&p, &|| false).unwrap() else {
            panic!()
        };
        assert_eq!(i.system, Some(System::Pal));
        assert_eq!(i.frames, 260);
        // 2 s between the second and third recording, 10 frames at the end.
        assert_eq!(i.blank_frames, 60);
        let firsts: Vec<u64> = i.scenes.iter().map(|s| s.first_frame).collect();
        assert_eq!(firsts, [0, 50, 100, 200]);
        assert_eq!(i.damaged_frames, 0);
        assert!(!i.notes.is_empty());
        // Bit flips and truncation: never a panic.
        let good = std::fs::read(&p).unwrap();
        let mut x = 0x1234_5678_9abc_def0u64;
        for round in 0..40 {
            let mut v = good[..good.len().min(144_000 * 3 + round * 997)].to_vec();
            for _ in 0..200 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let k = (x as usize) % v.len();
                v[k] = (x >> 32) as u8;
            }
            if round % 5 == 0 {
                v[0] = 0x47;
            }
            if round % 7 == 0 {
                v[..4].copy_from_slice(b"RIFF");
                v[8..12].copy_from_slice(b"AVI ");
            }
            std::fs::write(&p, &v).unwrap();
            let _ = info(&p, &|| false);
        }
        let _ = std::fs::remove_file(&p);
    }
}
