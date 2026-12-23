// SPDX-License-Identifier: GPL-3.0-or-later
//! HxC Floppy Emulator `.hfe` bitcell images (v1 `HXCPICFE`, v3 `HXCHFEV3`).
//!
//! A 512-byte header: signature, format revision, tracks, sides, track
//! encoding (0 IBM MFM, 1 Amiga MFM, 2 IBM FM, 3 EMU FM, 0xFF unknown), bit
//! rate in kbit/s (the cell rate is twice that), RPM, interface mode and
//! the track list offset in 512-byte blocks. The track list has, per
//! cylinder, the offset (blocks) and length (bytes, both sides) of its
//! data. Track data alternates 256 bytes of side 0 and 256 bytes of side 1
//! in each 512-byte block; within a byte the first cell is bit 0. Each
//! track holds one revolution, starting at the index.
//!
//! Version 3 adds opcodes in the stream: NOP (F0), SETINDEX (F1),
//! SETBITRATE (F2 + one byte), SKIPBITS (F3 + count), RAND (F4: a random,
//! weak byte). The opcode values are in the bit order of the cells (a
//! stored byte with its bits reversed), as observed in files written by
//! Greaseweazle's `gw convert` (black box), which the document leaves
//! open; the SETBITRATE argument is taken as a divisor of 36 MHz (36 for a
//! 1 us cell), also observed, not documented.
//!
//! Provenance: "HFE file format" (HxC Floppy Emulator project document,
//! hxc2001.com, `SDCard_HxC_Floppy_Emulator_HFE_file_format.pdf`), plus
//! the black-box observations above. Original code.

use crate::error::bad;
use crate::track::{BitTrack, Encoding, RawTrack, TrackSource, MAX_CELLS_PER_TRACK};
use crate::Error;

pub const MAX_FILE: u64 = 256 << 20;

/// A parsed HFE file.
#[derive(Debug, Clone)]
pub struct Hfe {
    data: Vec<u8>,
    pub v3: bool,
    pub tracks_n: u8,
    pub sides: u8,
    pub encoding: u8,
    pub bitrate_kbps: u16,
    pub rpm: u16,
    pub interface: u8,
    list: Vec<(usize, usize)>,
}

impl Hfe {
    pub fn parse(data: Vec<u8>) -> Result<Hfe, Error> {
        if data.len() < 0x20 {
            return Err(bad("not an HFE file (too short)"));
        }
        let v3 = match &data[..8] {
            b"HXCPICFE" => false,
            b"HXCHFEV3" => true,
            _ => return Err(bad("not an HFE file (no HXCPICFE/HXCHFEV3 signature)")),
        };
        if !v3 && data[8] != 0 {
            return Err(bad(format!(
                "HFE format revision {} (HFE v2) is not supported",
                data[8]
            )));
        }
        let tracks_n = data[9];
        let sides = data[10];
        let le16 = |at: usize| usize::from(u16::from_le_bytes([data[at], data[at + 1]]));
        let list_off = le16(0x12) * 512;
        let mut list = Vec::new();
        for t in 0..usize::from(tracks_n) {
            let at = list_off + 4 * t;
            let Some(e) = data.get(at..at + 4) else {
                return Err(bad("HFE track list runs past the end of the file"));
            };
            list.push((
                usize::from(u16::from_le_bytes([e[0], e[1]])) * 512,
                usize::from(u16::from_le_bytes([e[2], e[3]])),
            ));
        }
        Ok(Hfe {
            v3,
            tracks_n,
            sides,
            encoding: data[0x0B],
            bitrate_kbps: u16::from_le_bytes([data[0x0C], data[0x0D]]),
            rpm: u16::from_le_bytes([data[0x0E], data[0x0F]]),
            interface: data[0x10],
            list,
            data,
        })
    }

    fn hint(&self) -> Option<Encoding> {
        match self.encoding {
            0 => Some(Encoding::IbmMfm),
            1 => Some(Encoding::AmigaMfm),
            2 | 3 => Some(Encoding::IbmFm),
            _ => None,
        }
    }

    /// The stored bytes of one side of one track.
    fn side_bytes(&self, cyl: u8, head: u8) -> Result<Vec<u8>, Error> {
        let &(off, len) = self
            .list
            .get(usize::from(cyl))
            .ok_or_else(|| bad(format!("track {cyl} is not in the image")))?;
        let per_side = len / 2;
        let mut out = Vec::with_capacity(per_side);
        let mut block = 0usize;
        while out.len() < per_side {
            let at = off + block * 512 + usize::from(head) * 256;
            let want = (per_side - out.len()).min(256);
            let s = self
                .data
                .get(at..at + want)
                .ok_or_else(|| bad(format!("track {cyl}: data runs past the end of the file")))?;
            out.extend_from_slice(s);
            block += 1;
        }
        Ok(out)
    }
}

impl TrackSource for Hfe {
    fn format_name(&self) -> &'static str {
        if self.v3 {
            "HxC HFE v3"
        } else {
            "HxC HFE"
        }
    }

    fn tracks(&self) -> Vec<(u8, u8)> {
        let sides = self.sides.clamp(1, 2);
        let mut v = Vec::new();
        for c in 0..self.tracks_n {
            for h in 0..sides {
                v.push((c, h));
            }
        }
        v
    }

    fn read_track(&self, cyl: u8, head: u8) -> Result<RawTrack, Error> {
        if head > 1 {
            return Err(bad("HFE has at most two sides"));
        }
        let bytes = self.side_bytes(cyl, head)?;
        let mut cell_ns = if self.bitrate_kbps > 0 {
            1e6 / (2.0 * f64::from(self.bitrate_kbps))
        } else {
            1000.0
        };
        let mut cells = Vec::with_capacity((bytes.len() * 8).min(MAX_CELLS_PER_TRACK));
        let mut index = Vec::new();
        let mut i = 0;
        let mut skip = 0u32;
        while i < bytes.len() && cells.len() + 8 <= MAX_CELLS_PER_TRACK {
            let b = bytes[i];
            i += 1;
            if self.v3 {
                let op = b.reverse_bits();
                if op & 0xF0 == 0xF0 {
                    match op {
                        0xF1 => index.push(cells.len()),
                        0xF2 => {
                            if let Some(&a) = bytes.get(i) {
                                let a = a.reverse_bits();
                                if a > 0 {
                                    cell_ns = f64::from(a) * 1e3 / 36.0;
                                }
                            }
                            i += 1;
                        }
                        0xF3 => {
                            skip = bytes
                                .get(i)
                                .map(|a| u32::from(a.reverse_bits() & 7))
                                .unwrap_or(0);
                            i += 1;
                        }
                        0xF4 => {
                            // A weak byte: random on every read. Record it as
                            // no transitions (the decoders see a bad field).
                            cells.extend_from_slice(&[0; 8]);
                        }
                        _ => {}
                    }
                    continue;
                }
            }
            for bit in skip..8 {
                cells.push((b >> bit) & 1);
            }
            skip = 0;
        }
        if index.is_empty() {
            index.push(0);
        }
        let rev_ns = if self.rpm > 0 {
            vec![60e9 / f64::from(self.rpm)]
        } else {
            Vec::new()
        };
        Ok(RawTrack::Bits(BitTrack {
            cyl,
            head,
            cells,
            cell_ns,
            index,
            rev_ns,
            circular: true,
            hint: self.hint(),
        }))
    }

    fn details(&self) -> Vec<(String, String)> {
        vec![
            ("tracks".into(), self.tracks_n.to_string()),
            ("sides".into(), self.sides.to_string()),
            (
                "track_encoding".into(),
                match self.encoding {
                    0 => "ISOIBM_MFM".into(),
                    1 => "AMIGA_MFM".into(),
                    2 => "ISOIBM_FM".into(),
                    3 => "EMU_FM".into(),
                    n => format!("{n:#04x}"),
                },
            ),
            ("bitrate_kbps".into(), self.bitrate_kbps.to_string()),
            ("rpm".into(), self.rpm.to_string()),
            ("interface_mode".into(), format!("{:#04x}", self.interface)),
        ]
    }

    fn warnings(&self) -> Vec<String> {
        Vec::new()
    }
}
