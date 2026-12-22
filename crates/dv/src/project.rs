// SPDX-License-Identifier: GPL-3.0-or-later
//! The capture project folder.
//!
//! ```text
//! NAME/
//!   project.json         what was captured: device, settings, scenes, passes
//!   index.jsonl          one line per captured frame, in tape order
//!   scenes/STEM.dv       the scenes as raw DV (best copy of every frame)
//!   passes/pass-NNN.jsonl  what each pass received (and where it went)
//!   passes/pass-NNN.dv     frames re-read by recovery pass NNN, as received
//!   worklog.txt          a human-readable log of every step and command
//! ```
//!
//! Scene files have fixed-size frames, so recovery replaces a frame in
//! place; a recovery pass never makes a frame worse (block-wise best copy).
//!
//! Provenance: original code; the folder layout and its JSON/JSONL files are
//! our own design.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use drivesalvage_firewire::avc::TimeCode;

use crate::assemble::StreamKind;
use crate::dif::System;
use crate::packs::{Aspect, AudioInfo, RecDateTime};
use crate::scene::{Cut, SceneRules};

pub const PROJECT_FILE: &str = "project.json";
pub const INDEX_FILE: &str = "index.jsonl";
pub const WORKLOG: &str = "worklog.txt";

/// One captured frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameRec {
    /// Position in capture order (0-based).
    pub i: u64,
    /// Scene number (index into `Project::scenes`).
    pub scene: u32,
    /// Frame number inside the scene file.
    pub off: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tc: Option<TimeCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rec: Option<RecDateTime>,
    /// Damaged video blocks (STA ≠ 0, missing included).
    pub bad_v: u16,
    /// Damaged audio blocks.
    pub bad_a: u16,
    /// Blocks that did not arrive in the pass that last changed the frame.
    #[serde(default)]
    pub miss: u32,
    /// The pass that last improved the frame (1: the capture).
    pub pass: u32,
}

impl FrameRec {
    /// Damaged video or audio, or blocks that never arrived (a lost header,
    /// subcode or VAUX block is filled from the previous frame and is not
    /// visible in the frame itself).
    pub fn damaged(&self) -> bool {
        self.bad_v > 0 || self.bad_a > 0 || self.miss > 0
    }
}

/// One scene file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Scene {
    pub n: u32,
    /// Path relative to the project folder.
    pub file: String,
    pub cut: Cut,
    pub first_frame: u64,
    pub frames: u64,
    pub system: System,
    pub aspect: Option<Aspect>,
    pub audio: Option<AudioInfo>,
    pub rec_start: Option<RecDateTime>,
    pub rec_end: Option<RecDateTime>,
    pub tc_start: Option<TimeCode>,
    pub tc_end: Option<TimeCode>,
    pub damaged_frames: u64,
}

/// One pass over the tape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pass {
    pub n: u32,
    /// "capture" or "recover".
    pub kind: String,
    pub started_ms: u64,
    pub ended_ms: u64,
    pub frames_received: u64,
    pub frames_improved: u64,
    pub blocks_improved: u64,
    pub lost_data_blocks: u64,
    pub notes: Vec<String>,
}

/// The device we captured from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRecord {
    pub node: String,
    pub guid: String,
    pub vendor: Option<String>,
    pub model: Option<String>,
}

/// `project.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub tool: String,
    pub version: String,
    pub format: u32,
    pub kind: StreamKind,
    pub system: Option<System>,
    pub device: DeviceRecord,
    pub rules: SceneRules,
    pub scenes: Vec<Scene>,
    pub passes: Vec<Pass>,
    /// Frames of blank tape seen (not stored).
    pub blank_frames: u64,
    /// HDV: the transport stream file and its counters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hdv_file: Option<String>,
    #[serde(default)]
    pub hdv_lost_ts_packets: u64,
}

impl Project {
    pub fn new(kind: StreamKind, device: DeviceRecord, rules: SceneRules) -> Project {
        Project {
            tool: "drivesalvage".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            format: 1,
            kind,
            system: None,
            device,
            rules,
            scenes: Vec::new(),
            passes: Vec::new(),
            blank_frames: 0,
            hdv_file: None,
            hdv_lost_ts_packets: 0,
        }
    }
}

/// Write `data` to `path` through a temporary file and a rename (files of
/// the project itself only).
pub fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    {
        let mut f = File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)
}

pub fn save(dir: &Path, p: &Project, index: &[FrameRec]) -> io::Result<()> {
    let mut s = Vec::with_capacity(index.len() * 120);
    for r in index {
        serde_json::to_writer(&mut s, r).map_err(io::Error::other)?;
        s.push(b'\n');
    }
    write_atomic(&dir.join(INDEX_FILE), &s)?;
    let j = serde_json::to_vec_pretty(p).map_err(io::Error::other)?;
    write_atomic(&dir.join(PROJECT_FILE), &j)
}

pub fn load(dir: &Path) -> Result<(Project, Vec<FrameRec>), String> {
    let pj = dir.join(PROJECT_FILE);
    let text =
        fs::read(&pj).map_err(|e| format!("{}: {e} (not a capture project?)", pj.display()))?;
    let p: Project = serde_json::from_slice(&text).map_err(|e| format!("{}: {e}", pj.display()))?;
    let mut index = Vec::new();
    if let Ok(f) = File::open(dir.join(INDEX_FILE)) {
        for (n, line) in BufReader::new(f).lines().enumerate() {
            let line = line.map_err(|e| e.to_string())?;
            if line.trim().is_empty() {
                continue;
            }
            index.push(
                serde_json::from_str(&line)
                    .map_err(|e| format!("{INDEX_FILE} line {}: {e}", n + 1))?,
            );
        }
    }
    Ok((p, index))
}

/// Read frame `off` of a scene file.
pub fn read_frame(path: &Path, off: u32, size: usize) -> io::Result<Vec<u8>> {
    let mut f = File::open(path)?;
    f.seek(SeekFrom::Start(u64::from(off) * size as u64))?;
    let mut b = vec![0u8; size];
    f.read_exact(&mut b)?;
    Ok(b)
}

/// Replace frame `off` of a scene file in place.
pub fn write_frame(path: &Path, off: u32, data: &[u8]) -> io::Result<()> {
    let mut f = OpenOptions::new().write(true).open(path)?;
    f.seek(SeekFrom::Start(u64::from(off) * data.len() as u64))?;
    f.write_all(data)?;
    f.sync_data()
}

/// An append-only human-readable work log.
pub struct WorkLog {
    f: Option<File>,
}

impl WorkLog {
    pub fn open(dir: &Path) -> WorkLog {
        WorkLog {
            f: OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join(WORKLOG))
                .ok(),
        }
    }

    pub fn line(&mut self, t_ms: u64, msg: &str) {
        if let Some(f) = self.f.as_mut() {
            let _ = writeln!(f, "[{:>9.3}s] {msg}", t_ms as f64 / 1000.0);
        }
    }
}

/// A free file name in `dir` for `stem` + `ext` (`stem_2.ext`, ...).
pub fn free_name(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let mut p = dir.join(format!("{stem}.{ext}"));
    let mut n = 2;
    while p.exists() {
        p = dir.join(format!("{stem}_{n}.{ext}"));
        n += 1;
    }
    p
}
