// SPDX-License-Identifier: GPL-3.0-or-later
//! Scene splitting.
//!
//! A new scene starts where a recording starts: the recording date/time
//! jumps (forward by more than the allowed gap, or backwards), the time code
//! breaks, the format changes (system, aspect, audio mode: the camera
//! manuals warn that these transitions are where copies go wrong, so they are
//! treated as recording boundaries, not damage), the frame carries the
//! recording-start flag, or recorded frames follow blank tape. Frames with an
//! unreadable date or time code never cause a cut and do not move the
//! reference.
//!
//! Provenance: original code; the rules are our own, over the pack values of
//! [`crate::packs`] (IEC 61834-4) and the recording-boundary advice in the
//! camera owners' manuals (Panasonic NV-GS180, Canon MV890;
//! docs/DV-CAPTURE.md).

use serde::{Deserialize, Serialize};

use drivesalvage_firewire::avc::TimeCode;

use crate::frame::FrameInfo;
use crate::packs::{Aspect, RecDateTime};

/// Which boundaries split scenes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SceneRules {
    pub by_date: bool,
    pub by_timecode: bool,
    pub by_format: bool,
    pub by_rec_start: bool,
    /// Largest forward step of the recording time between two frames that
    /// is still the same recording (seconds).
    pub date_gap_s: i64,
}

impl Default for SceneRules {
    fn default() -> Self {
        SceneRules {
            by_date: true,
            by_timecode: true,
            by_format: true,
            by_rec_start: true,
            date_gap_s: 2,
        }
    }
}

impl SceneRules {
    /// No splitting at all (one file per capture).
    pub fn none() -> SceneRules {
        SceneRules {
            by_date: false,
            by_timecode: false,
            by_format: false,
            by_rec_start: false,
            date_gap_s: i64::MAX,
        }
    }
}

/// Why a scene started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cut {
    First,
    DateJump,
    DateBackwards,
    TimecodeBreak,
    FormatChange,
    RecordingStart,
    AfterBlank,
}

impl Cut {
    pub fn describe(self) -> &'static str {
        match self {
            Cut::First => "start of capture",
            Cut::DateJump => "recording date/time jumps forward",
            Cut::DateBackwards => "recording date/time goes backwards",
            Cut::TimecodeBreak => "time code break",
            Cut::FormatChange => "format change (system, aspect or audio)",
            Cut::RecordingStart => "recording start flag",
            Cut::AfterBlank => "after blank tape",
        }
    }
}

type FormatKey = (crate::dif::System, Option<Aspect>, Option<(u32, u8)>);

/// Streaming scene splitter.
#[derive(Debug, Clone)]
pub struct Splitter {
    rules: SceneRules,
    started: bool,
    last_rec: Option<RecDateTime>,
    last_tc: Option<TimeCode>,
    last_fmt: Option<FormatKey>,
    after_blank: bool,
    /// Frames since the last readable time code / recording time.
    since_tc: u32,
    since_rec: u32,
}

impl Splitter {
    pub fn new(rules: SceneRules) -> Splitter {
        Splitter {
            rules,
            started: false,
            last_rec: None,
            last_tc: None,
            last_fmt: None,
            after_blank: false,
            since_tc: 0,
            since_rec: 0,
        }
    }

    /// A blank frame was skipped.
    pub fn blank(&mut self) {
        self.after_blank = self.started;
    }

    /// Whether `f` (not blank) starts a new scene, and why.
    pub fn next(&mut self, f: &FrameInfo) -> Option<Cut> {
        let r = self.rules;
        let fps = f.system.tc_fps();
        let mut cut = None;
        if !self.started {
            cut = Some(Cut::First);
        } else if self.after_blank {
            cut = Some(Cut::AfterBlank);
        } else {
            let fmt = f.format_key();
            if r.by_format {
                if let Some(l) = self.last_fmt {
                    let aspect_changed = l.1.is_some() && fmt.1.is_some() && l.1 != fmt.1;
                    let audio_changed = l.2.is_some() && fmt.2.is_some() && l.2 != fmt.2;
                    if l.0 != fmt.0 || aspect_changed || audio_changed {
                        cut = Some(Cut::FormatChange);
                    }
                }
            }
            if cut.is_none() && r.by_date {
                if let (Some(a), Some(b)) = (self.last_rec, f.rec) {
                    let d = b.epoch() - a.epoch();
                    if d < 0 {
                        cut = Some(Cut::DateBackwards);
                    } else if d > r.date_gap_s + i64::from(self.since_rec / fps) {
                        cut = Some(Cut::DateJump);
                    }
                }
            }
            if cut.is_none() && r.by_timecode {
                if let (Some(a), Some(b)) = (self.last_tc, f.timecode) {
                    let (x, y) = (a.to_frames(fps), b.to_frames(fps));
                    // Same frame (pause/still) or up to three ahead (drop
                    // frame) is fine, plus the frames whose time code
                    // could not be read.
                    if !(y >= x && y <= x + 3 + self.since_tc) {
                        cut = Some(Cut::TimecodeBreak);
                    }
                }
            }
            if cut.is_none() && r.by_rec_start && f.rec_start {
                cut = Some(Cut::RecordingStart);
            }
        }
        // A cut the rules do not ask for is not a cut (except the first).
        let cut = match cut {
            Some(Cut::AfterBlank) if !(r.by_date || r.by_timecode) => None,
            c => c,
        };
        self.started = true;
        self.after_blank = false;
        if f.rec.is_some() {
            self.last_rec = f.rec;
            self.since_rec = 0;
        } else {
            self.since_rec += 1;
        }
        if f.timecode.is_some() {
            self.last_tc = f.timecode;
            self.since_tc = 0;
        } else {
            self.since_tc += 1;
        }
        let fmt = f.format_key();
        self.last_fmt = Some(match self.last_fmt {
            Some(l) if cut.is_none() => (fmt.0, fmt.1.or(l.1), fmt.2.or(l.2)),
            _ => fmt,
        });
        cut
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dif::System;
    use crate::synth::{SynthTape, TapeSpec};

    #[test]
    fn demo_tape_splits_at_each_recording() {
        let tape = SynthTape::new(TapeSpec::demo(System::Pal, 2, false));
        let mut s = Splitter::new(SceneRules::default());
        let mut cuts = Vec::new();
        for pos in 0..tape.spec().len_frames() {
            let i = crate::frame::analyze(&tape.clean_frame(pos)).unwrap();
            if i.blank {
                s.blank();
                continue;
            }
            if let Some(c) = s.next(&i) {
                cuts.push((pos, c));
            }
        }
        let at: Vec<u64> = cuts.iter().map(|c| c.0).collect();
        assert_eq!(at, [0, 50, 100, 200], "{cuts:?}");
        assert_eq!(cuts[1].1, Cut::DateJump);
        assert_eq!(cuts[2].1, Cut::FormatChange);
        assert_eq!(cuts[3].1, Cut::AfterBlank);
    }
}
