// SPDX-License-Identifier: GPL-3.0-or-later
//! Tracks as the readers deliver them: flux timings or bit cells.
//!
//! Provenance: original code (shared types).

use serde::Serialize;

use crate::Error;

/// Most flux transitions one track may hold (all revolutions together).
/// A five-revolution ED track has about two million.
pub const MAX_FLUX_PER_TRACK: usize = 16 << 20;
/// Most bit cells one track may expand to.
pub const MAX_CELLS_PER_TRACK: usize = 48 << 20;

/// A sector format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Encoding {
    /// IBM System/34 double density MFM (ECMA-70/125, ISO 8860): PC,
    /// Atari ST, Amstrad CPC/PCW, MSX and most CP/M machines.
    IbmMfm,
    /// IBM 3740 single density FM (ECMA-59, ISO 7065): 8" and early 5.25".
    IbmFm,
    /// AmigaDOS trackdisk MFM: 11 (DD) or 22 (HD) sectors of 512 bytes.
    AmigaMfm,
    /// Apple II 6-and-2 GCR (DOS 3.3, ProDOS): 16 sectors of 256 bytes.
    Apple2Gcr,
    /// Apple II 5-and-3 GCR (DOS 3.2 and earlier): 13 sectors of 256 bytes.
    Apple2Gcr13,
    /// Macintosh / Apple 3.5" GCR (400K, 800K): 6-and-2 with 12 tag bytes,
    /// 12 to 8 sectors of 512 bytes in five speed zones.
    MacGcr,
    /// Commodore 1541 GCR (4-to-5): 21 to 17 sectors of 256 bytes in four
    /// speed zones.
    C64Gcr,
}

impl Encoding {
    pub const ALL: [Encoding; 7] = [
        Encoding::IbmMfm,
        Encoding::AmigaMfm,
        Encoding::IbmFm,
        Encoding::Apple2Gcr,
        Encoding::MacGcr,
        Encoding::C64Gcr,
        Encoding::Apple2Gcr13,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Encoding::IbmMfm => "ibm-mfm",
            Encoding::IbmFm => "ibm-fm",
            Encoding::AmigaMfm => "amiga-mfm",
            Encoding::Apple2Gcr => "apple2-gcr",
            Encoding::Apple2Gcr13 => "apple2-gcr13",
            Encoding::MacGcr => "mac-gcr",
            Encoding::C64Gcr => "c64-gcr",
        }
    }

    /// Without clock bits (GCR): a cell is a data bit.
    pub fn is_gcr(self) -> bool {
        matches!(
            self,
            Encoding::Apple2Gcr | Encoding::Apple2Gcr13 | Encoding::MacGcr | Encoding::C64Gcr
        )
    }

    pub fn parse(s: &str) -> Option<Encoding> {
        match s {
            "ibm-mfm" | "mfm" | "ibm" | "pc" | "atari" | "atari-st" => Some(Encoding::IbmMfm),
            "ibm-fm" | "fm" => Some(Encoding::IbmFm),
            "amiga-mfm" | "amiga" => Some(Encoding::AmigaMfm),
            "apple2-gcr" | "apple2" => Some(Encoding::Apple2Gcr),
            "apple2-gcr13" | "apple2-13" | "apple2-53" | "dos32" => Some(Encoding::Apple2Gcr13),
            "mac-gcr" | "mac" => Some(Encoding::MacGcr),
            "c64-gcr" | "c64" | "commodore" | "1541" => Some(Encoding::C64Gcr),
            _ => None,
        }
    }
}

/// One track as flux transition intervals over one or more revolutions.
#[derive(Debug, Clone, Default)]
pub struct FluxTrack {
    pub cyl: u8,
    pub head: u8,
    /// Time from each transition to the next, in nanoseconds, in the order
    /// read (all revolutions back to back).
    pub flux_ns: Vec<u32>,
    /// For each index pulse, the position in `flux_ns` of the first
    /// transition after it.
    pub index: Vec<usize>,
    /// Durations of the complete revolutions (index to index), nanoseconds.
    pub rev_ns: Vec<f64>,
}

/// One track as bit cells (one byte per cell, 0 or 1).
#[derive(Debug, Clone, Default)]
pub struct BitTrack {
    pub cyl: u8,
    pub head: u8,
    pub cells: Vec<u8>,
    /// Nominal duration of one cell, nanoseconds.
    pub cell_ns: f64,
    /// Cell positions of index pulses.
    pub index: Vec<usize>,
    /// Revolution durations, if known.
    pub rev_ns: Vec<f64>,
    /// The cells are one revolution that repeats (HFE): sectors may wrap
    /// from the end to the start.
    pub circular: bool,
    /// The encoding the container says the track has, if any.
    pub hint: Option<Encoding>,
}

/// A track from a reader.
#[derive(Debug, Clone)]
pub enum RawTrack {
    Flux(FluxTrack),
    Bits(BitTrack),
}

impl RawTrack {
    pub fn cyl(&self) -> u8 {
        match self {
            RawTrack::Flux(t) => t.cyl,
            RawTrack::Bits(t) => t.cyl,
        }
    }
    pub fn head(&self) -> u8 {
        match self {
            RawTrack::Flux(t) => t.head,
            RawTrack::Bits(t) => t.head,
        }
    }
    /// Revolutions available (complete ones; at least 1 for bit tracks).
    pub fn revolutions(&self) -> usize {
        match self {
            RawTrack::Flux(t) => t.rev_ns.len(),
            RawTrack::Bits(t) => t.rev_ns.len().max(1),
        }
    }
    /// Average rotation speed from the complete revolutions.
    pub fn rpm(&self) -> Option<f64> {
        let r = match self {
            RawTrack::Flux(t) => &t.rev_ns,
            RawTrack::Bits(t) => &t.rev_ns,
        };
        let v: Vec<f64> = r.iter().copied().filter(|d| *d > 1e6).collect();
        if v.is_empty() {
            return None;
        }
        let avg = v.iter().sum::<f64>() / v.len() as f64;
        Some(60e9 / avg)
    }
}

/// A flux or bitcell image: the tracks it holds and how to read one.
pub trait TrackSource {
    /// The container format, for people ("SuperCard Pro").
    fn format_name(&self) -> &'static str;
    /// The tracks present, as (cylinder, head), sorted.
    fn tracks(&self) -> Vec<(u8, u8)>;
    /// Read one track.
    fn read_track(&self, cyl: u8, head: u8) -> Result<RawTrack, Error>;
    /// Facts about the container (version, revolutions, clock ...).
    fn details(&self) -> Vec<(String, String)>;
    /// Problems found in the container itself (checksum mismatch ...).
    fn warnings(&self) -> Vec<String>;
}
