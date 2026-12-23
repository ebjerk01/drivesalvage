// SPDX-License-Identifier: GPL-3.0-or-later
//! SuperCard Pro `.scp` flux images.
//!
//! Header: `SCP`, version, disk type, revolutions, start and end track,
//! flags (bit 0 index-aligned, 1 96 tpi, 2 360 rpm, 3 normalised, 4
//! read/write image, 5 footer, 6 extended header, 7 not an SCP device),
//! bit-cell width (0 = 16 bits), heads (0 both, 1 side 0, 2 side 1),
//! resolution (25 ns * (n + 1)) and a 32-bit checksum: the wrapping sum of
//! every byte from 0x10 to the end of the file, 0 when absent. Then 168
//! little-endian offsets of track data headers (at 0x80 in extended mode),
//! 0 for a missing track; entry i is cylinder i / 2, head i % 2.
//! A track data header is `TRK`, the track number, and per revolution the
//! index time (25 ns units), the number of flux entries and the offset of
//! the flux data from the header. Flux entries are big-endian; a zero
//! entry adds 65536 to the next one.
//!
//! Provenance: the SuperCard Pro Image File Specification 2.5 (Jim Drew,
//! cbmstuff.com, `scp_image_specs.txt`). Original code.

use crate::error::bad;
use crate::track::{FluxTrack, RawTrack, TrackSource, MAX_FLUX_PER_TRACK};
use crate::Error;

/// Largest `.scp` file read (a five-revolution 168-track ED capture is
/// well under this).
pub const MAX_FILE: u64 = 1 << 30;
const ENTRIES: usize = 168;

/// Checksum state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Checksum {
    Ok,
    Absent,
    Mismatch { stored: u32, computed: u32 },
}

/// A parsed SCP image.
#[derive(Debug, Clone)]
pub struct Scp {
    data: Vec<u8>,
    pub version: u8,
    pub disk_type: u8,
    pub revolutions: u8,
    pub flags: u8,
    pub cell_width: u8,
    pub heads: u8,
    pub resolution: u8,
    pub checksum: Checksum,
    /// (table index, offset) of present tracks.
    offsets: Vec<(usize, usize)>,
}

fn u32le(d: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        d.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

impl Scp {
    pub fn parse(data: Vec<u8>) -> Result<Scp, Error> {
        if data.len() < 0x10 || &data[..3] != b"SCP" {
            return Err(bad("not a SuperCard Pro image (no SCP signature)"));
        }
        let flags = data[8];
        let table = if flags & 0x40 != 0 { 0x80 } else { 0x10 };
        let stored = u32le(&data, 0x0C).unwrap_or(0);
        let computed = data[0x10..]
            .iter()
            .fold(0u32, |a, &b| a.wrapping_add(u32::from(b)));
        let checksum = if stored == 0 {
            Checksum::Absent
        } else if stored == computed {
            Checksum::Ok
        } else {
            Checksum::Mismatch { stored, computed }
        };
        let mut offsets = Vec::new();
        for i in 0..ENTRIES {
            let Some(off) = u32le(&data, table + 4 * i) else {
                break;
            };
            let off = off as usize;
            if off != 0 && off < data.len() {
                offsets.push((i, off));
            }
        }
        let revolutions = data[5];
        if revolutions == 0 {
            return Err(bad("SCP header: zero revolutions"));
        }
        Ok(Scp {
            version: data[3],
            disk_type: data[4],
            revolutions,
            flags,
            cell_width: data[9],
            heads: data[10],
            resolution: data[11],
            checksum,
            offsets,
            data,
        })
    }

    fn tick_ns(&self) -> f64 {
        25.0 * (f64::from(self.resolution) + 1.0)
    }

    fn read(&self, idx: usize, off: usize) -> Result<FluxTrack, Error> {
        let d = &self.data;
        if d.get(off..off + 3) != Some(b"TRK".as_slice()) {
            return Err(bad(format!("track entry {idx}: no TRK header at {off:#x}")));
        }
        let tick = self.tick_ns();
        let wide = self.cell_width == 0 || self.cell_width == 16;
        if !wide && self.cell_width != 8 {
            return Err(bad(format!(
                "unsupported bit-cell width {}",
                self.cell_width
            )));
        }
        let mut t = FluxTrack {
            cyl: (idx / 2) as u8,
            head: (idx % 2) as u8,
            ..Default::default()
        };
        for r in 0..usize::from(self.revolutions) {
            let h = off + 4 + 12 * r;
            let (Some(index_time), Some(count), Some(doff)) =
                (u32le(d, h), u32le(d, h + 4), u32le(d, h + 8))
            else {
                return Err(bad(format!("track entry {idx}: truncated header")));
            };
            let count = count as usize;
            let start = off
                .checked_add(doff as usize)
                .ok_or_else(|| bad("flux offset overflow"))?;
            let width = if wide { 2 } else { 1 };
            let end = count
                .checked_mul(width)
                .and_then(|n| start.checked_add(n))
                .filter(|&e| e <= d.len())
                .ok_or_else(|| {
                    bad(format!(
                        "track entry {idx} revolution {r}: {count} flux entries run past the end of the file"
                    ))
                })?;
            if t.flux_ns.len() + count > MAX_FLUX_PER_TRACK {
                return Err(bad(format!("track entry {idx}: too many flux entries")));
            }
            t.index.push(t.flux_ns.len());
            t.rev_ns.push(f64::from(index_time) * 25.0);
            let mut carry = 0u64;
            let step = if wide { 65536 } else { 256 };
            for k in 0..count {
                let v = if wide {
                    u64::from(u16::from_be_bytes([d[start + 2 * k], d[start + 2 * k + 1]]))
                } else {
                    u64::from(d[start + k])
                };
                if v == 0 {
                    carry += step;
                    continue;
                }
                let ns = ((carry + v) as f64 * tick).round();
                t.flux_ns.push(ns.min(f64::from(u32::MAX)) as u32);
                carry = 0;
            }
            let _ = end;
        }
        Ok(t)
    }
}

impl TrackSource for Scp {
    fn format_name(&self) -> &'static str {
        "SuperCard Pro (.scp)"
    }

    fn tracks(&self) -> Vec<(u8, u8)> {
        self.offsets
            .iter()
            .map(|&(i, _)| ((i / 2) as u8, (i % 2) as u8))
            .collect()
    }

    fn read_track(&self, cyl: u8, head: u8) -> Result<RawTrack, Error> {
        let idx = usize::from(cyl) * 2 + usize::from(head);
        let &(_, off) = self
            .offsets
            .iter()
            .find(|&&(i, _)| i == idx)
            .ok_or_else(|| bad(format!("track {cyl}.{head} is not in the image")))?;
        self.read(idx, off).map(RawTrack::Flux)
    }

    fn details(&self) -> Vec<(String, String)> {
        let mut v = vec![
            (
                "version".into(),
                format!("{}.{}", self.version >> 4, self.version & 15),
            ),
            ("disk_type".into(), format!("{:#04x}", self.disk_type)),
            ("revolutions".into(), self.revolutions.to_string()),
            ("resolution_ns".into(), format!("{}", self.tick_ns())),
            (
                "heads".into(),
                match self.heads {
                    0 => "both".into(),
                    1 => "side 0 only".into(),
                    2 => "side 1 only".into(),
                    n => n.to_string(),
                },
            ),
            ("flags".into(), format!("{:#04x}", self.flags)),
        ];
        v.push((
            "checksum".into(),
            match self.checksum {
                Checksum::Ok => "ok".into(),
                Checksum::Absent => "absent".into(),
                Checksum::Mismatch { .. } => "mismatch".into(),
            },
        ));
        v
    }

    fn warnings(&self) -> Vec<String> {
        match self.checksum {
            Checksum::Mismatch { stored, computed } => vec![format!(
                "SCP checksum mismatch (stored {stored:#010x}, computed {computed:#010x}): the file is damaged; decoding anyway"
            )],
            _ => Vec::new(),
        }
    }
}
