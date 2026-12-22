// SPDX-License-Identifier: GPL-3.0-or-later
//! Deciding how a burn runs, and refusing the ones that cannot or should
//! not: no medium, a read-only medium, a full or finalized disc without
//! `--erase`, a random-writable disc that holds data without `--erase`, an
//! append that does not name the next writable address, a program that
//! does not fit, a simulation the medium does not support.
//!
//! Original code.
//!
//! Provenance: original code. The decisions use the medium state and profile as
//! READ DISC INFORMATION, READ TRACK INFORMATION and GET CONFIGURATION report
//! them (MMC-3, MMC-6; through [`crate::probe`] and [`crate::media`]) and the
//! layout rules of [`crate::cue`].

use std::time::Duration;

use serde::Serialize;

use crate::cue::{self, MIN_TRACK};
use crate::media::{Medium, Method};
use crate::probe::Probe;
use crate::program::{Program, TrackKind};
use crate::Error;

/// The write mode asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteMode {
    /// Session at once for audio, CD-TEXT and codes; track at once (or
    /// incremental) otherwise.
    #[default]
    Auto,
    /// Track at once (CD), incremental (DVD-R).
    Tao,
    /// Session at once (CD), disc at once (DVD-R).
    Sao,
}

/// What happens to the disc after the write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CloseMode {
    /// Close the session and finalize: no more sessions.
    #[default]
    Finalize,
    /// Close the session and leave the disc appendable.
    Multisession,
    /// Close the track only; the session stays open (CD TAO, DVD-R
    /// incremental, DVD+R, BD-R). Not playable in most readers until closed.
    NoClose,
}

/// Options of a burn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub mode: WriteMode,
    pub close: CloseMode,
    /// Test write: the laser stays at read power, nothing is recorded.
    pub simulate: bool,
    /// Blank (RW), or overwrite a formatted disc that holds data.
    pub erase: bool,
    /// Full rather than minimal blanking.
    pub blank_full: bool,
    /// Write speed in kB/s (`None`: the drive's maximum).
    pub speed_kbps: Option<u32>,
    /// Append at this address (must be the next writable address).
    pub append_at: Option<u32>,
    /// Buffer under-run protection when the drive offers it.
    pub bufe: bool,
    /// Optimum power calibration before writing.
    pub opc: bool,
    /// Blocks per WRITE command.
    pub chunk_blocks: u32,
    /// The drive's audio write offset in samples (see [`Plan::write_offset`]);
    /// 0 writes the samples as they are.
    pub write_offset: i32,
    /// Interval between readiness polls of a long operation.
    pub poll: Duration,
    /// Polls before giving up on a long operation.
    pub max_polls: u64,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            mode: WriteMode::Auto,
            close: CloseMode::Finalize,
            simulate: false,
            erase: false,
            blank_full: false,
            speed_kbps: None,
            append_at: None,
            bufe: true,
            opc: true,
            chunk_blocks: 32,
            write_offset: 0,
            poll: Duration::from_millis(500),
            // 2 hours at 0.5 s: a full blank or format of a slow medium.
            max_polls: 14_400,
        }
    }
}

/// How the disc is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Strategy {
    CdTao,
    CdSao,
    DvdIncremental,
    DvdDao,
    /// DVD+R, DVD+R DL, BD-R: sequential tracks.
    Sequential,
    /// DVD+RW, DVD-RAM, BD-RE, DVD-RW restricted overwrite.
    Random,
}

/// What has to happen to the medium before writing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum Prepare {
    None,
    Blank { full: bool },
    Format { format_type: u8 },
}

/// A checked burn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Plan {
    pub medium: Medium,
    pub strategy: Strategy,
    pub prepare: Prepare,
    pub close: CloseMode,
    pub simulate: bool,
    /// Where the first track's data goes (0, or the next writable address).
    pub start_lba: i64,
    /// Blocks written, gaps and alignment padding included.
    pub write_blocks: u64,
    /// Blocks free on the medium (after `prepare`; 0 if unknown until then).
    pub free_blocks: u64,
    /// Write CD-TEXT in the lead-in.
    pub cdtext: bool,
    /// Write speed asked of the drive, kB/s.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed_kbps: Option<u32>,
    /// The audio write offset corrected, in samples: a drive with write
    /// offset `W` records sample `n` of what it is sent `W` samples away from
    /// where a drive without one would, so audio is sent shifted, sample
    /// `n + W` of the source in place of sample `n` (zeros past the ends).
    /// Session at once shifts the audio of the session as one stream; track
    /// at once each track. 0 when the program has no audio.
    pub write_offset: i32,
    /// Things the user should know.
    pub notes: Vec<String>,
}

/// Largest write offset accepted, in samples (5 sectors and a bit; drive
/// offsets in public lists stay well inside).
pub const MAX_WRITE_OFFSET: i32 = 3000;

/// The whole disc is to be overwritten or erased (needs `--erase`). The
/// first format of a never-formatted disc (a new DVD+RW, BD-RE or DVD-RAM)
/// destroys nothing.
pub fn destroys_data(p: &Plan) -> bool {
    matches!(p.prepare, Prepare::Blank { .. })
        || p.notes.iter().any(|n| n.starts_with("overwrites"))
}

fn align(n: u64, a: u64) -> u64 {
    n.div_ceil(a) * a
}

/// Checks a burn of `program` on the probed medium.
pub fn plan(p: &Probe, program: &Program, o: &Options) -> Result<Plan, Error> {
    let m = p.medium;
    match m.method() {
        Method::None if m == Medium::None => {
            return Err(Error::refused(
                "no disc in the drive: insert a blank disc and try again",
            ))
        }
        Method::None => {
            return Err(Error::refused(format!(
                "the disc in the drive ({}) is not a recordable medium; insert a blank CD-R/RW, \
                 DVD±R/RW, DVD-RAM or BD-R/RE",
                m.name()
            )))
        }
        _ => {}
    }
    if program.tracks.is_empty() {
        return Err(Error::refused("nothing to write: the source has no tracks"));
    }
    if !m.is_cd() {
        if program.has_audio() {
            return Err(Error::refused(format!(
                "audio tracks go on a CD; the disc is a {}",
                m.name()
            )));
        }
        if program.tracks.len() > 1 {
            return Err(Error::refused(format!(
                "a {} takes one data track here; the source has {}",
                m.name(),
                program.tracks.len()
            )));
        }
    }
    if o.simulate && !m.can_simulate() {
        return Err(Error::refused(format!(
            "{} has no test write (simulation works on CD-R/RW and DVD-R/RW)",
            m.name()
        )));
    }
    let mut notes = Vec::new();
    let mut prepare = Prepare::None;
    let mut start_lba = 0i64;
    let mut appending = false;
    if m.method() == Method::Random {
        if o.append_at.is_some() {
            return Err(Error::refused(
                "--append-at is for sequential media; a random-writable disc is overwritten from \
                 the start",
            ));
        }
        if !p.formatted {
            prepare = Prepare::Format {
                format_type: m.format_type().unwrap_or(0),
            };
            notes.push(format!("the {} is formatted first", m.name()));
        } else if p.holds_data {
            if !o.erase {
                return Err(Error::refused(format!(
                    "the {} holds data; --erase overwrites it (type the confirmation for this \
                     disc)",
                    m.name()
                )));
            }
            notes.push(format!("overwrites the data on the {}", m.name()));
        }
    } else {
        let blank = p.disc_status == 0;
        if !blank {
            let appendable = p.is_appendable();
            match o.append_at {
                Some(at) if appendable => {
                    if Some(at) != p.next_writable {
                        return Err(Error::refused(format!(
                            "--append-at {at} is not the next writable address {}; master the \
                             image for that address",
                            p.next_writable.map_or("(none)".into(), |n| n.to_string())
                        )));
                    }
                    start_lba = i64::from(at);
                    appending = true;
                }
                _ if o.erase && m.blankable() => {
                    if o.simulate {
                        return Err(Error::refused(
                            "--simulate cannot blank the disc first; blank it with `burn DEVICE \
                             --blank quick` and simulate on the blank disc",
                        ));
                    }
                    prepare = Prepare::Blank { full: o.blank_full };
                    notes.push(format!("the {} is blanked first", m.name()));
                }
                Some(_) => {
                    return Err(Error::refused(format!(
                        "the disc is {}; nothing can be appended{}",
                        if p.last_session_state == 2 {
                            "damaged"
                        } else {
                            "finalized"
                        },
                        if m.blankable() {
                            " (--erase blanks it)"
                        } else {
                            ""
                        }
                    )))
                }
                None if appendable => {
                    return Err(Error::refused(format!(
                        "the disc already holds {} session(s) and is appendable at {}: add \
                         --append-at {} with an image mastered for that address{}",
                        p.sessions.saturating_sub(1).max(1),
                        p.next_writable.unwrap_or(0),
                        p.next_writable.unwrap_or(0),
                        if m.blankable() {
                            ", or --erase to blank it"
                        } else {
                            ""
                        }
                    )))
                }
                None => {
                    return Err(Error::refused(format!(
                        "the disc is not blank ({}){}",
                        p.describe(),
                        if m.blankable() {
                            "; --erase blanks it"
                        } else {
                            "; use a blank disc"
                        }
                    )))
                }
            }
        } else if o.append_at.is_some_and(|a| Some(a) != p.next_writable) {
            return Err(Error::refused("the disc is blank; leave out --append-at"));
        }
    }
    if appending && program.tracks.len() > 1 {
        return Err(Error::refused(
            "appending writes one data track; the source has more than one",
        ));
    }
    if appending && program.tracks[0].kind != TrackKind::Data {
        return Err(Error::refused(
            "appending writes a data track; the source is audio",
        ));
    }
    let codes = program.has_codes();
    let text = program.has_cdtext();
    let strategy = match m.method() {
        Method::Cd => {
            let want_sao = match o.mode {
                WriteMode::Sao => true,
                WriteMode::Tao => false,
                WriteMode::Auto => program.has_audio() || text || codes,
            };
            if want_sao && appending {
                if o.mode == WriteMode::Sao {
                    return Err(Error::refused(
                        "session at once writes the first session of a blank CD; appending uses \
                         --mode tao",
                    ));
                }
                Strategy::CdTao
            } else if want_sao {
                Strategy::CdSao
            } else {
                Strategy::CdTao
            }
        }
        Method::DvdMinusSequential => {
            if o.mode == WriteMode::Sao {
                if appending || o.close != CloseMode::Finalize {
                    return Err(Error::refused(
                        "disc at once writes a whole blank DVD-R and finalizes it; leave out \
                         --multisession/--no-close/--append-at or use --mode tao",
                    ));
                }
                Strategy::DvdDao
            } else {
                Strategy::DvdIncremental
            }
        }
        Method::Sequential => Strategy::Sequential,
        Method::Random => Strategy::Random,
        Method::None => unreachable!("refused above"),
    };
    if strategy == Strategy::CdTao {
        if program.has_audio() {
            notes.push("track at once puts a 2-second gap before every track".into());
        }
        if text {
            notes.push("CD-TEXT needs session at once; it is not written".into());
        }
        if program.tracks.iter().any(|t| t.blocks < MIN_TRACK) {
            notes.push("tracks shorter than 4 seconds are padded to 4 seconds".into());
        }
    }
    let mut cdtext = strategy == Strategy::CdSao && text;
    if cdtext && p.leadin_start.is_none() {
        notes.push("the drive did not report the lead-in start; CD-TEXT is not written".into());
        cdtext = false;
    }
    if strategy == Strategy::Random && o.close != CloseMode::Finalize {
        notes.push("a random-writable disc has no sessions to leave open".into());
    }
    let write_blocks = match strategy {
        Strategy::CdSao => {
            let l = cue::layout(program, cdtext)?;
            (l.leadout + 150) as u64
        }
        Strategy::CdTao => program
            .tracks
            .iter()
            .enumerate()
            .map(|(i, t)| t.blocks.max(MIN_TRACK) + if i > 0 { 152 } else { 0 })
            .sum(),
        _ => align(program.data_blocks(), m.alignment()),
    };
    let free_blocks = match prepare {
        Prepare::None => p.free_blocks,
        Prepare::Format { .. } => p.capacity.unwrap_or(0),
        Prepare::Blank { .. } => 0,
    };
    if free_blocks > 0 && write_blocks > free_blocks {
        return Err(Error::refused(format!(
            "the source needs {write_blocks} blocks; the {} has {free_blocks} free",
            m.name()
        )));
    }
    if free_blocks == 0 && !matches!(prepare, Prepare::Blank { .. }) {
        return Err(Error::refused(format!(
            "the {} has no free space",
            m.name()
        )));
    }
    if o.write_offset.abs() > MAX_WRITE_OFFSET {
        return Err(Error::refused(format!(
            "--write-offset {} is outside +-{MAX_WRITE_OFFSET} samples",
            o.write_offset
        )));
    }
    let write_offset = if program.has_audio() && m.is_cd() {
        o.write_offset
    } else {
        0
    };
    if write_offset != 0 {
        notes.push(format!(
            "audio is sent shifted by {write_offset} samples to correct the drive's write offset{}",
            if strategy == Strategy::CdTao {
                " (each track on its own in track at once)"
            } else {
                ""
            }
        ));
    } else if o.write_offset != 0 {
        notes.push("the write offset applies to audio tracks only; nothing is shifted".into());
    }
    let speed_kbps = o.speed_kbps.map(|want| {
        p.write_speeds
            .iter()
            .copied()
            .filter(|&s| s <= want)
            .max()
            .or_else(|| p.write_speeds.iter().copied().min())
            .unwrap_or(want)
    });
    if let (Some(want), Some(got)) = (o.speed_kbps, speed_kbps) {
        if got != want {
            notes.push(format!(
                "write speed {got} kB/s (the nearest the drive offers to {want})"
            ));
        }
    }
    Ok(Plan {
        medium: m,
        strategy,
        prepare,
        close: if strategy == Strategy::DvdDao || strategy == Strategy::Random {
            CloseMode::Finalize
        } else {
            o.close
        },
        simulate: o.simulate,
        start_lba,
        write_blocks,
        free_blocks,
        cdtext,
        speed_kbps,
        write_offset,
        notes,
    })
}
