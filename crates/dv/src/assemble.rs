// SPDX-License-Identifier: GPL-3.0-or-later
//! Isochronous packets to frames.
//!
//! DV (IEC 61883-2): each data packet carries one 480-byte data block, six
//! DIF blocks. Blocks are placed by their own IDs (sequence, section type,
//! block number), so a lost packet leaves a known hole. A header block of
//! sequence 0, or a block ID that goes backwards, starts a new frame. Holes
//! are filled so every frame stays a valid DV frame and is marked damaged:
//! video blocks get the previous frame's block with STA = Fh (or a flat grey
//! block), audio blocks the error code, other blocks the previous frame's
//! copy. DBC jumps (IEC 61883-1) count lost data blocks.
//!
//! HDV (IEC 61883-4): each source packet is a 4-byte source packet header
//! and a 188-byte transport stream packet, 8 data blocks of 24 bytes; the
//! transport stream packets are passed on in order, and DBC jumps count lost
//! ones.
//!
//! Provenance: IEC 61883-1 (CIP header, DBC), IEC 61883-2 (SD-DVCR data blocks)
//! and IEC 61883-4 (MPEG2-TS source packets); DIF block IDs and the header
//! block (DSF, APT) of IEC 61834-2 / SMPTE 314M as described publicly in ITU-R
//! BT.1618 and RFC 6469 (see the crate root). The flat DC-only video block
//! (9-bit DC, mode, class, EOB) is the SMPTE 314M video block syntax; frames
//! made with it are decoded by ffmpeg/ffprobe as black-box oracles in
//! tests/e2e.rs. Original code.

use serde::{Deserialize, Serialize};

use drivesalvage_firewire::cip::{self, FMT_DVCR, FMT_MPEG2_TS};

use crate::audio;
use crate::dif::{self, sct, System, BLOCK, PER_SEQ};
use crate::frame::STA_MISSING;
use crate::packs;

/// Counters for the work log.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct AsmStats {
    pub packets: u64,
    pub empty_packets: u64,
    pub bad_cip: u64,
    pub bad_block_ids: u64,
    /// Data blocks lost on the bus (DBC jumps).
    pub lost_data_blocks: u64,
    pub frames: u64,
    /// Frames emitted with holes.
    pub incomplete_frames: u64,
    /// Packets of another stream type (DV while expecting HDV or vice versa).
    pub foreign_packets: u64,
}

/// A frame put together from packets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assembled {
    pub data: Vec<u8>,
    pub system: System,
    /// DIF blocks that never arrived (filled).
    pub missing_blocks: u32,
}

/// The stream type a packet belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamKind {
    Dv,
    Hdv,
}

/// The stream kind of a packet, if it is a CIP packet we know.
pub fn stream_kind(payload: &[u8]) -> Option<StreamKind> {
    match cip::parse(payload) {
        Ok((c, _)) if c.fmt == FMT_DVCR => Some(StreamKind::Dv),
        Ok((c, _)) if c.fmt == FMT_MPEG2_TS => Some(StreamKind::Hdv),
        _ => None,
    }
}

/// A flat DC-only video block body (76 bytes after the ID and STA/QNO):
/// four luminance and two chrominance DCT blocks with only a DC coefficient
/// and an end-of-block code, unused bits as 1s.
pub fn flat_video_body(dc_y: i16, dc_cr: i16, dc_cb: i16) -> [u8; 76] {
    let mut b = [0xFFu8; 76];
    let put = |b: &mut [u8; 76], at: usize, dc: i16| {
        // DC (9 bits, two's complement), mode 0, class 0, EOB 0110b.
        let v = ((dc as u16) & 0x1FF) << 7 | 0b0110;
        b[at] = (v >> 8) as u8;
        b[at + 1] = v as u8;
    };
    for k in 0..4 {
        put(&mut b, k * 14, dc_y);
    }
    put(&mut b, 56, dc_cr);
    put(&mut b, 66, dc_cb);
    b
}

/// The header block of our encoder.
pub fn header_block(sys: System, seq: u8) -> [u8; BLOCK] {
    let mut b = [0xFFu8; BLOCK];
    b[..3].copy_from_slice(&dif::encode_id(sct::HEADER, seq, 0));
    match sys {
        System::Pal => b[3..8].copy_from_slice(&[0xBF, 0xF8, 0x78, 0x78, 0x78]),
        System::Ntsc => b[3..8].copy_from_slice(&[0x3F, 0xF9, 0x79, 0x79, 0x79]),
    }
    b
}

/// DV frame assembler.
#[derive(Debug, Default)]
pub struct DvAssembler {
    system: Option<System>,
    buf: Vec<u8>,
    filled: Vec<bool>,
    count: usize,
    last: Option<usize>,
    prev: Option<Vec<u8>>,
    dbc: Option<u8>,
    pub stats: AsmStats,
}

impl DvAssembler {
    pub fn new() -> DvAssembler {
        DvAssembler::default()
    }

    /// Forget the DBC (after a bus reset or a restart of the stream).
    pub fn resync(&mut self) {
        self.dbc = None;
    }

    /// Drop the frame in progress and the DBC (the tape moved: whatever
    /// arrived before belongs to another place on the tape).
    pub fn discard(&mut self) {
        if let Some(sys) = self.system {
            self.start(sys);
        }
        self.dbc = None;
    }

    /// The system of the stream so far.
    pub fn system(&self) -> Option<System> {
        self.system
    }

    fn start(&mut self, sys: System) {
        self.system = Some(sys);
        self.buf = vec![0u8; sys.frame_bytes()];
        self.filled = vec![false; sys.blocks()];
        self.count = 0;
        self.last = None;
    }

    /// Feed one packet payload (CIP header and data); returns finished frames.
    pub fn push(&mut self, payload: &[u8]) -> Vec<Assembled> {
        let mut out = Vec::new();
        self.stats.packets += 1;
        let (c, data) = match cip::parse(payload) {
            Ok(x) => x,
            Err(_) => {
                self.stats.bad_cip += 1;
                return out;
            }
        };
        if c.fmt != FMT_DVCR {
            self.stats.foreign_packets += 1;
            return out;
        }
        if data.is_empty() {
            self.stats.empty_packets += 1;
            return out;
        }
        let nblocks = data.len() / c.block_bytes();
        if let Some(exp) = self.dbc {
            let gap = c.dbc.wrapping_sub(exp);
            if gap != 0 && gap < 128 {
                self.stats.lost_data_blocks += u64::from(gap);
            }
        }
        self.dbc = Some(c.dbc.wrapping_add(nblocks as u8));
        let sys = if c.dv_50() { System::Pal } else { System::Ntsc };
        if self.system != Some(sys) {
            out.extend(self.flush());
            self.start(sys);
        }
        for b in data.as_chunks::<BLOCK>().0 {
            let id = dif::parse_id(b);
            let Some(idx) = dif::frame_index(id, sys) else {
                self.stats.bad_block_ids += 1;
                continue;
            };
            let new_frame =
                (id.sct == sct::HEADER && id.seq == 0) || self.last.is_some_and(|l| idx <= l);
            if new_frame && self.count > 0 {
                out.extend(self.flush());
                self.start(sys);
            }
            self.buf[idx * BLOCK..(idx + 1) * BLOCK].copy_from_slice(b);
            if !self.filled[idx] {
                self.filled[idx] = true;
                self.count += 1;
            }
            self.last = Some(idx);
            if self.count == sys.blocks() {
                out.extend(self.flush());
                self.start(sys);
            }
        }
        out
    }

    /// Emit the frame in progress (holes filled), if any block arrived.
    pub fn flush(&mut self) -> Option<Assembled> {
        let sys = self.system?;
        if self.count == 0 {
            return None;
        }
        let mut data = std::mem::take(&mut self.buf);
        let missing = sys.blocks() - self.count;
        if missing > 0 {
            self.fill(&mut data, sys);
            self.stats.incomplete_frames += 1;
        }
        self.stats.frames += 1;
        self.prev = Some(data.clone());
        self.count = 0;
        self.filled.iter_mut().for_each(|f| *f = false);
        self.buf = vec![0u8; sys.frame_bytes()];
        self.last = None;
        Some(Assembled {
            data,
            system: sys,
            missing_blocks: missing as u32,
        })
    }

    fn fill(&self, data: &mut [u8], sys: System) {
        let prev = self.prev.as_deref().filter(|p| p.len() == data.len());
        // Audio quantisation from this frame's AAUX source, else 16-bit.
        let bits = crate::frame::analyze(data)
            .and_then(|i| i.audio)
            .or_else(|| prev.and_then(crate::frame::analyze).and_then(|i| i.audio))
            .map_or(16, |a| a.bits);
        for (i, &got) in self.filled.iter().enumerate() {
            if got {
                continue;
            }
            let seq = (i / PER_SEQ) as u8;
            let (kind, dbn) = dif::kind(i % PER_SEQ);
            let r = i * BLOCK..(i + 1) * BLOCK;
            match prev {
                Some(p) => data[r.clone()].copy_from_slice(&p[r.clone()]),
                None => data[r.clone()].fill(0xFF),
            }
            let blk = &mut data[r];
            blk[..3].copy_from_slice(&dif::encode_id(kind, seq, dbn));
            match kind {
                sct::HEADER if prev.is_none() => blk.copy_from_slice(&header_block(sys, seq)),
                sct::VIDEO => {
                    if prev.is_none() {
                        blk[4..].copy_from_slice(&flat_video_body(0, 0, 0));
                    }
                    blk[3] = STA_MISSING << 4 | (blk[3] & 0x0F);
                }
                sct::AUDIO => {
                    if prev.is_none() {
                        blk[3..8].fill(packs::NONE);
                    }
                    audio::mark_block_error(blk, bits);
                }
                _ => {}
            }
        }
    }
}

/// HDV transport stream assembler.
#[derive(Debug, Default)]
pub struct HdvAssembler {
    dbc: Option<u8>,
    pub stats: HdvStats,
}

/// HDV counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct HdvStats {
    pub packets: u64,
    pub ts_packets: u64,
    /// Transport stream packets lost on the bus (DBC jumps / 8).
    pub lost_ts_packets: u64,
    /// Source packets whose TS packet did not start with 47h.
    pub bad_sync: u64,
    pub bad_cip: u64,
    pub foreign_packets: u64,
}

impl HdvAssembler {
    pub fn new() -> HdvAssembler {
        HdvAssembler::default()
    }

    pub fn resync(&mut self) {
        self.dbc = None;
    }

    /// Feed one packet payload; returns transport stream bytes.
    pub fn push(&mut self, payload: &[u8]) -> Vec<u8> {
        self.stats.packets += 1;
        let (c, data) = match cip::parse(payload) {
            Ok(x) => x,
            Err(_) => {
                self.stats.bad_cip += 1;
                return Vec::new();
            }
        };
        if c.fmt != FMT_MPEG2_TS {
            self.stats.foreign_packets += 1;
            return Vec::new();
        }
        if data.is_empty() {
            return Vec::new();
        }
        let blocks = data.len() / c.block_bytes();
        if let Some(exp) = self.dbc {
            let gap = c.dbc.wrapping_sub(exp);
            if gap != 0 && gap < 128 {
                self.stats.lost_ts_packets += u64::from(gap) / 8;
            }
        }
        self.dbc = Some(c.dbc.wrapping_add(blocks as u8));
        let mut out = Vec::with_capacity(data.len());
        for sp in data.as_chunks::<192>().0 {
            let ts = &sp[4..];
            if ts[0] != 0x47 {
                self.stats.bad_sync += 1;
                continue;
            }
            out.extend_from_slice(ts);
            self.stats.ts_packets += 1;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivesalvage_firewire::cip::{Cip, DBS_SD_DVCR};

    fn packets(frame: &[u8], dbc0: u8, drop: &[usize]) -> Vec<Vec<u8>> {
        frame
            .chunks(480)
            .enumerate()
            .filter(|(i, _)| !drop.contains(i))
            .map(|(i, b)| {
                let c = Cip {
                    sid: 1,
                    dbs: DBS_SD_DVCR,
                    fn_: 0,
                    qpc: 0,
                    sph: false,
                    dbc: dbc0.wrapping_add(i as u8),
                    fmt: 0,
                    fdf: 0x80,
                    syt: 0xFFFF,
                };
                let mut p = c.encode().to_vec();
                p.extend_from_slice(b);
                p
            })
            .collect()
    }

    fn frame(n: u8) -> Vec<u8> {
        let sys = System::Pal;
        let mut f = vec![n; sys.frame_bytes()];
        for i in 0..sys.blocks() {
            let (k, d) = dif::kind(i % PER_SEQ);
            f[i * BLOCK..i * BLOCK + 3].copy_from_slice(&dif::encode_id(k, (i / PER_SEQ) as u8, d));
            if k == sct::VIDEO {
                f[i * BLOCK + 3] = 0x0F;
            }
        }
        f
    }

    #[test]
    fn whole_and_damaged_frames() {
        let mut a = DvAssembler::new();
        let f1 = frame(1);
        let f2 = frame(2);
        let mut out = Vec::new();
        for p in packets(&f1, 0, &[]) {
            out.extend(a.push(&p));
        }
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].data, f1);
        assert_eq!(out[0].missing_blocks, 0);
        // Lose the first packet (the header) and one in the middle.
        for p in packets(&f2, 44, &[0, 151]) {
            out.extend(a.push(&p));
        }
        out.extend(a.flush());
        assert_eq!(out.len(), 2);
        assert_eq!(out[1].missing_blocks, 12);
        assert_eq!(a.stats.lost_data_blocks, 2);
        let info = crate::frame::analyze(&out[1].data).unwrap();
        assert_eq!(info.video_missing, 5);
        // Filled from the previous frame, with STA Fh.
        let i = 150 * 6 + 7;
        assert_eq!(out[1].data[i * BLOCK + 4], 1);
    }

    #[test]
    fn hostile_packets_do_not_panic() {
        let mut a = DvAssembler::new();
        let mut h = HdvAssembler::new();
        let mut x = 99u32;
        let base = packets(&frame(3), 0, &[]);
        for (k, p) in base.iter().cycle().take(5000).enumerate() {
            let mut p = p.clone();
            for _ in 0..(k % 5) {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                let i = x as usize % p.len();
                p[i] = (x >> 8) as u8;
            }
            p.truncate(p.len() - (x as usize % 3) * (x as usize % 97));
            let _ = a.push(&p);
            let _ = h.push(&p);
        }
        let _ = a.flush();
    }
}
