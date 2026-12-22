// SPDX-License-Identifier: GPL-3.0-or-later
//! What a DV frame says about itself: system, time code, recording date and
//! time, aspect, audio, and the error status of every block.
//!
//! Video error status: the STA field (high nibble of byte 3 of a video DIF
//! block, SMPTE 314M; table published in the DVRescue documentation):
//! 0 no error; 2, 4, 6 concealed (data replaced from the previous frame, the
//! next frame, or otherwise); 7 error information within the macroblock;
//! other values errors. We write Fh for blocks that never arrived.
//! Audio errors are the error code samples (8000h, 800h).
//!
//! Packs occur many times per frame (subcode, VAUX, AAUX); each value is the
//! most frequent valid copy, so a few damaged blocks do not change it.
//!
//! Provenance: SMPTE 314M (the STA field), with the meaning of each STA value
//! from the DVRescue project's public documentation (documentation only, no
//! code); pack values from [`crate::packs`]. The majority vote over pack copies
//! is our own design. Original code.

use std::collections::HashMap;

use serde::Serialize;

use drivesalvage_firewire::avc::TimeCode;

use crate::audio;
use crate::dif::{self, sct, System, BLOCK, PER_SEQ};
use crate::packs::{self, Aspect, AudioInfo, RecDateTime};

/// STA we write for a video block that was never received.
pub const STA_MISSING: u8 = 0xF;

/// A frame's metadata and error counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FrameInfo {
    pub system: System,
    pub timecode: Option<TimeCode>,
    pub rec: Option<RecDateTime>,
    pub aspect: Option<Aspect>,
    pub interlaced: Option<bool>,
    /// VAUX/AAUX REC ST says this frame starts a recording.
    pub rec_start: bool,
    pub audio: Option<AudioInfo>,
    /// Video blocks with STA ≠ 0.
    pub video_errors: u16,
    /// Of those, concealed (STA 2, 4, 6).
    pub video_concealed: u16,
    /// Video blocks that never arrived (STA Fh).
    pub video_missing: u16,
    /// Audio blocks with error samples.
    pub audio_errors: u16,
    /// No time code and no recording date: unrecorded tape (or unreadable).
    pub blank: bool,
}

impl FrameInfo {
    pub fn damaged(&self) -> bool {
        self.video_errors > 0 || self.audio_errors > 0
    }

    /// What a change of these means a new recording (the Panasonic and
    /// Canon manuals warn about transitions between these).
    pub fn format_key(&self) -> (System, Option<Aspect>, Option<(u32, u8)>) {
        (
            self.system,
            self.aspect,
            self.audio.map(|a| (a.rate, a.bits)),
        )
    }
}

fn vote<T: Eq + std::hash::Hash + Copy>(v: &[T]) -> Option<T> {
    let mut m: HashMap<T, usize> = HashMap::new();
    for &x in v {
        *m.entry(x).or_default() += 1;
    }
    m.into_iter().max_by_key(|&(_, n)| n).map(|(x, _)| x)
}

/// Analyse a frame of 120 000 or 144 000 bytes. `None` for another size.
pub fn analyze(frame: &[u8]) -> Option<FrameInfo> {
    let system = System::from_frame_len(frame.len())?;
    let pal = system == System::Pal;
    let mut tcs = Vec::new();
    let mut dates = Vec::new();
    let mut times = Vec::new();
    let mut ctl = Vec::new();
    let mut auds = Vec::new();
    let mut rec_start_votes = 0usize;
    let (mut verr, mut vconc, mut vmiss) = (0u16, 0u16, 0u16);
    let mut audio_blocks: Vec<usize> = Vec::new();
    for seq in 0..system.sequences() {
        let base = seq * PER_SEQ;
        for i in 0..PER_SEQ {
            let b = dif::block(frame, base + i);
            let (kind, _) = dif::kind(i);
            match kind {
                sct::SUBCODE => {
                    for s in 0..6 {
                        let p = &b[3 + s * 8 + 3..3 + s * 8 + 8];
                        match p[0] {
                            packs::TIMECODE => tcs.extend(packs::timecode(p)),
                            packs::VAUX_DATE => dates.extend(packs::date(p)),
                            packs::VAUX_TIME => times.extend(packs::time(p)),
                            _ => {}
                        }
                    }
                }
                sct::VAUX => {
                    for k in 0..15 {
                        let p = &b[3 + k * 5..8 + k * 5];
                        match p[0] {
                            packs::VAUX_DATE => dates.extend(packs::date(p)),
                            packs::VAUX_TIME => times.extend(packs::time(p)),
                            packs::VAUX_CONTROL => {
                                if let Some(c) = packs::vaux_control(p) {
                                    ctl.push((c.0, c.1));
                                    rec_start_votes += usize::from(c.2);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                sct::AUDIO => {
                    let p = &b[3..8];
                    match p[0] {
                        packs::AAUX_SOURCE => auds.extend(packs::aaux_source(p, pal)),
                        packs::AAUX_DATE => dates.extend(packs::date(p)),
                        packs::AAUX_TIME => times.extend(packs::time(p)),
                        _ => {}
                    }
                    audio_blocks.push(base + i);
                }
                sct::VIDEO => {
                    let sta = b[3] >> 4;
                    if sta != 0 {
                        verr += 1;
                        if matches!(sta, 2 | 4 | 6) {
                            vconc += 1;
                        }
                        if sta == STA_MISSING {
                            vmiss += 1;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let audio = vote(&auds);
    let bits = audio.map_or(16, |a| a.bits);
    let aerr = audio_blocks
        .iter()
        .filter(|&&i| audio::block_has_errors(dif::block(frame, i), bits))
        .count() as u16;
    let timecode = vote(&tcs);
    let rec = match (vote(&dates), vote(&times)) {
        (Some((y, mo, d)), Some((h, mi, s))) => Some(RecDateTime {
            year: y,
            month: mo,
            day: d,
            hour: h,
            minute: mi,
            second: s,
        }),
        _ => None,
    };
    let c = vote(&ctl);
    Some(FrameInfo {
        system,
        timecode,
        rec,
        aspect: c.map(|c| c.0),
        interlaced: c.map(|c| c.1),
        rec_start: rec_start_votes > 0 && rec_start_votes * 2 >= ctl.len(),
        audio,
        video_errors: verr,
        video_concealed: vconc,
        video_missing: vmiss,
        audio_errors: aerr,
        blank: timecode.is_none() && rec.is_none(),
    })
}

/// Quality of block `i`: 3 intact, 2 concealed, 1 partial error, 0 bad or
/// missing. Non-video, non-audio blocks are 3.
pub fn block_quality(frame: &[u8], i: usize, audio_bits: u8) -> u8 {
    let b = dif::block(frame, i);
    match dif::kind(i % PER_SEQ).0 {
        sct::VIDEO => match b[3] >> 4 {
            0 => 3,
            2 | 4 | 6 => 2,
            7 => 1,
            _ => 0,
        },
        sct::AUDIO if audio::block_has_errors(b, audio_bits) => 0,
        _ => 3,
    }
}

/// Result of merging one copy of a frame into the best copy so far.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct MergeStats {
    /// Blocks taken from the new copy because they were better.
    pub improved: u32,
    /// Blocks intact in both copies but different (a sign of misalignment).
    pub conflicts: u32,
}

/// Merge `cand` into `best` block by block, keeping the better block.
/// Conflicting intact blocks are left as they were.
pub fn merge(best: &mut [u8], cand: &[u8], audio_bits: u8) -> MergeStats {
    let mut st = MergeStats::default();
    if best.len() != cand.len() {
        return st;
    }
    for i in 0..best.len() / BLOCK {
        let qb = block_quality(best, i, audio_bits);
        let qc = block_quality(cand, i, audio_bits);
        let r = i * BLOCK..(i + 1) * BLOCK;
        if qc > qb {
            best[r.clone()].copy_from_slice(&cand[r]);
            st.improved += 1;
        } else if qc == 3 && qb == 3 && best[r.clone()] != cand[r] {
            let k = dif::kind(i % PER_SEQ).0;
            if k == sct::VIDEO || k == sct::AUDIO {
                st.conflicts += 1;
            }
        }
    }
    st
}

/// Count damaged blocks: (video, audio).
pub fn damage(frame: &[u8], audio_bits: u8) -> (u32, u32) {
    let mut v = 0;
    let mut a = 0;
    for i in 0..frame.len() / BLOCK {
        if block_quality(frame, i, audio_bits) < 3 {
            match dif::kind(i % PER_SEQ).0 {
                sct::VIDEO => v += 1,
                _ => a += 1,
            }
        }
    }
    (v, a)
}
