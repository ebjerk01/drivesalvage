// SPDX-License-Identifier: GPL-3.0-or-later
//! DIF blocks and sequences (IEC 61834-2, SMPTE 314M, ITU-R BT.1618, RFC 6469).
//!
//! A frame is 10 (525/60) or 12 (625/50) DIF sequences of 150 blocks of 80
//! bytes. Each sequence: header (1), subcode (2), VAUX (3), then nine times an
//! audio block followed by 15 video blocks. A block ID is three bytes: SCT (3
//! bits) | reserved (1) | arbitrary (4); Dseq (4) | FSC (1) | reserved (3);
//! DBN (8). SCT: 0 header, 1 subcode, 2 VAUX, 3 audio, 4 video.
//!
//! Provenance: IEC 61834-2 / SMPTE 314M DIF block and sequence structure as
//! described publicly in ITU-R BT.1618 and RFC 6469 (see the crate root).
//! Original code.

use serde::{Deserialize, Serialize};

/// Bytes per DIF block.
pub const BLOCK: usize = 80;
/// Blocks per DIF sequence.
pub const PER_SEQ: usize = 150;
/// Bytes per DIF sequence.
pub const SEQ_BYTES: usize = BLOCK * PER_SEQ;

/// The television system.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum System {
    /// 625 lines, 50 fields (PAL): 12 sequences, 25 frames/s.
    Pal,
    /// 525 lines, 60 fields (NTSC): 10 sequences, 29.97 frames/s.
    Ntsc,
}

impl System {
    pub fn sequences(self) -> usize {
        match self {
            System::Pal => 12,
            System::Ntsc => 10,
        }
    }
    pub fn frame_bytes(self) -> usize {
        self.sequences() * SEQ_BYTES
    }
    pub fn blocks(self) -> usize {
        self.sequences() * PER_SEQ
    }
    /// Frame rate as a fraction.
    pub fn rate(self) -> (u32, u32) {
        match self {
            System::Pal => (25, 1),
            System::Ntsc => (30000, 1001),
        }
    }
    pub fn fps(self) -> f64 {
        let (n, d) = self.rate();
        f64::from(n) / f64::from(d)
    }
    /// Nominal integer frames per second for time codes.
    pub fn tc_fps(self) -> u32 {
        match self {
            System::Pal => 25,
            System::Ntsc => 30,
        }
    }
    pub fn height(self) -> u32 {
        match self {
            System::Pal => 576,
            System::Ntsc => 480,
        }
    }
    /// From a frame's size.
    pub fn from_frame_len(n: usize) -> Option<System> {
        match n {
            144_000 => Some(System::Pal),
            120_000 => Some(System::Ntsc),
            _ => None,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            System::Pal => "PAL 625/50",
            System::Ntsc => "NTSC 525/60",
        }
    }
}

/// Section types.
pub mod sct {
    pub const HEADER: u8 = 0;
    pub const SUBCODE: u8 = 1;
    pub const VAUX: u8 = 2;
    pub const AUDIO: u8 = 3;
    pub const VIDEO: u8 = 4;
}

/// A decoded block ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockId {
    pub sct: u8,
    pub seq: u8,
    pub fsc: bool,
    pub dbn: u8,
}

pub fn parse_id(b: &[u8]) -> BlockId {
    BlockId {
        sct: b[0] >> 5,
        seq: b[1] >> 4,
        fsc: b[1] & 0x08 != 0,
        dbn: b[2],
    }
}

/// Block ID bytes as written by our encoder (arbitrary bits as seen in
/// ffmpeg's output: 0Fh for header/subcode, 06h otherwise).
pub fn encode_id(sct: u8, seq: u8, dbn: u8) -> [u8; 3] {
    let arb = if sct <= 1 { 0x0F } else { 0x06 };
    [sct << 5 | 0x10 | arb, seq << 4 | 0x07, dbn]
}

/// Position of a block within its sequence, if the (SCT, DBN) pair exists.
pub fn slot(sct: u8, dbn: u8) -> Option<usize> {
    let d = dbn as usize;
    match sct {
        sct::HEADER if d == 0 => Some(0),
        sct::SUBCODE if d < 2 => Some(1 + d),
        sct::VAUX if d < 3 => Some(3 + d),
        sct::AUDIO if d < 9 => Some(6 + d * 16),
        sct::VIDEO if d < 135 => Some(7 + (d / 15) * 16 + d % 15),
        _ => None,
    }
}

/// (SCT, DBN) of a position within a sequence.
pub fn kind(slot: usize) -> (u8, u8) {
    match slot {
        0 => (sct::HEADER, 0),
        1 | 2 => (sct::SUBCODE, (slot - 1) as u8),
        3..=5 => (sct::VAUX, (slot - 3) as u8),
        _ => {
            let s = slot - 6;
            let (group, r) = (s / 16, s % 16);
            if r == 0 {
                (sct::AUDIO, group as u8)
            } else {
                (sct::VIDEO, (group * 15 + r - 1) as u8)
            }
        }
    }
}

/// Index of a block in a frame from its ID (None if impossible for `sys`).
pub fn frame_index(id: BlockId, sys: System) -> Option<usize> {
    if id.seq as usize >= sys.sequences() || id.fsc {
        return None;
    }
    Some(id.seq as usize * PER_SEQ + slot(id.sct, id.dbn)?)
}

/// The 80 bytes of block `i` of a frame.
pub fn block(frame: &[u8], i: usize) -> &[u8] {
    &frame[i * BLOCK..(i + 1) * BLOCK]
}

/// The system a frame's header says (DSF bit), if the header is intact.
pub fn header_system(frame: &[u8]) -> Option<System> {
    if frame.len() < BLOCK {
        return None;
    }
    let id = parse_id(frame);
    if id.sct != sct::HEADER || id.seq != 0 || id.dbn != 0 {
        return None;
    }
    Some(if frame[3] & 0x80 != 0 {
        System::Pal
    } else {
        System::Ntsc
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_are_a_bijection() {
        let mut seen = [false; PER_SEQ];
        for (s, seen) in seen.iter_mut().enumerate() {
            let (t, d) = kind(s);
            assert_eq!(slot(t, d), Some(s), "slot {s}");
            *seen = true;
        }
        assert!(seen.iter().all(|&x| x));
        assert_eq!(kind(6), (sct::AUDIO, 0));
        assert_eq!(kind(7), (sct::VIDEO, 0));
        assert_eq!(kind(22), (sct::AUDIO, 1));
        assert_eq!(kind(149), (sct::VIDEO, 134));
        assert_eq!(slot(sct::VIDEO, 135), None);
    }
}
