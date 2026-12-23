// SPDX-License-Identifier: GPL-3.0-or-later
//! G64 bit-level images of Commodore 1541 disks (`GCR-1541`).
//!
//! Header: the signature `GCR-1541`, a version byte (0), the number of
//! half tracks (usually 84: tracks 1, 1.5, 2 ... 42.5), the largest track
//! size (u16, little endian); then a table of one u32 file offset per half
//! track (0: no data) and a table of one u32 speed entry per half track (0
//! to 3: the speed zone of the whole track; 4 or more: the offset of a
//! per-byte speed map). Each track is a u16 length and the raw GCR bytes
//! of one revolution, first bit in bit 7.
//!
//! Half track `h` (0-based) is reported as physical cylinder `h`, head 0,
//! as if read with an 80-track drive; the decoder places sectors by the
//! track number in their headers. Speed maps are not applied: a track
//! with one uses the default zone of its track number.
//!
//! Provenance: Peter Schepers, `G64.TXT` (ist.uwaterloo.ca/~schepers/
//! formats), and the VICE manual chapter "The emulator file formats"
//! (G64). Original code.

use crate::c64;
use crate::error::bad;
use crate::track::{BitTrack, Encoding, RawTrack, TrackSource, MAX_CELLS_PER_TRACK};
use crate::Error;

pub const MAX_FILE: u64 = 64 << 20;
const HEADER: usize = 12;

/// A parsed G64 file.
#[derive(Debug, Clone)]
pub struct G64 {
    data: Vec<u8>,
    pub version: u8,
    pub half_tracks: u8,
    pub max_track: u16,
    /// (file offset, speed entry) per half track.
    list: Vec<(usize, u32)>,
    warnings: Vec<String>,
}

fn u32_at(d: &[u8], p: usize) -> Option<u32> {
    let b = d.get(p..p + 4)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

impl G64 {
    pub fn parse(data: Vec<u8>) -> Result<G64, Error> {
        if data.len() < HEADER {
            return Err(bad("not a G64 file (too short)"));
        }
        if &data[..8] != b"GCR-1541" {
            return Err(bad(if &data[..8] == b"GCR-1571" {
                "double-sided G64 (GCR-1571) images are not supported"
            } else {
                "not a G64 file (no GCR-1541 signature)"
            }));
        }
        let version = data[8];
        let half_tracks = data[9];
        let max_track = u16::from_le_bytes([data[10], data[11]]);
        let n = usize::from(half_tracks);
        let mut warnings = Vec::new();
        if version != 0 {
            warnings.push(format!("G64 version {version} (only 0 is defined)"));
        }
        let mut list = Vec::with_capacity(n);
        for h in 0..n {
            let off = u32_at(&data, HEADER + 4 * h)
                .ok_or_else(|| bad("G64 track offset table is cut short"))?;
            let speed = u32_at(&data, HEADER + 4 * n + 4 * h).unwrap_or(0);
            list.push((off as usize, speed));
        }
        if u32_at(&data, HEADER + 8 * n - 4).is_none() && n > 0 {
            warnings.push("G64 speed zone table is cut short".into());
        }
        Ok(G64 {
            data,
            version,
            half_tracks,
            max_track,
            list,
            warnings,
        })
    }

    fn track_bytes(&self, h: usize) -> Result<&[u8], Error> {
        let &(off, _) = self
            .list
            .get(h)
            .ok_or_else(|| bad(format!("no half track {h} in this G64")))?;
        if off == 0 {
            return Ok(&[]);
        }
        let len = self
            .data
            .get(off..off + 2)
            .map(|b| usize::from(u16::from_le_bytes([b[0], b[1]])))
            .ok_or_else(|| bad(format!("G64 half track {h}: offset {off} is past the end")))?;
        self.data
            .get(off + 2..off + 2 + len)
            .ok_or_else(|| bad(format!("G64 half track {h}: {len} bytes run past the end")))
    }
}

impl TrackSource for G64 {
    fn format_name(&self) -> &'static str {
        "G64 (1541 GCR)"
    }

    fn tracks(&self) -> Vec<(u8, u8)> {
        self.list
            .iter()
            .enumerate()
            .filter(|(_, &(off, _))| off != 0)
            .map(|(h, _)| (h as u8, 0))
            .collect()
    }

    fn read_track(&self, cyl: u8, head: u8) -> Result<RawTrack, Error> {
        if head != 0 {
            return Err(bad("G64 has one side"));
        }
        let h = usize::from(cyl);
        let bytes = self.track_bytes(h)?;
        let track = (h / 2 + 1) as u8;
        let speed = self.list[h].1;
        let zone = if speed < 4 {
            speed as u8
        } else {
            c64::zone(track)
        };
        let cell_ns = c64::zone_cell_ns(zone);
        let mut cells = Vec::with_capacity((bytes.len() * 8).min(MAX_CELLS_PER_TRACK));
        for &b in bytes.iter().take(MAX_CELLS_PER_TRACK / 8) {
            for k in (0..8).rev() {
                cells.push((b >> k) & 1);
            }
        }
        let rev = cells.len() as f64 * cell_ns;
        Ok(RawTrack::Bits(BitTrack {
            cyl,
            head: 0,
            cells,
            cell_ns,
            index: vec![0],
            rev_ns: vec![rev],
            circular: true,
            hint: Some(Encoding::C64Gcr),
        }))
    }

    fn details(&self) -> Vec<(String, String)> {
        let used = self.list.iter().filter(|(o, _)| *o != 0).count();
        let maps = self.list.iter().filter(|(o, s)| *o != 0 && *s >= 4).count();
        let mut v = vec![
            ("version".to_string(), self.version.to_string()),
            ("half tracks".to_string(), self.half_tracks.to_string()),
            ("tracks with data".to_string(), used.to_string()),
            ("max track size".to_string(), self.max_track.to_string()),
        ];
        if maps > 0 {
            v.push(("speed maps (not applied)".to_string(), maps.to_string()));
        }
        v
    }

    fn warnings(&self) -> Vec<String> {
        self.warnings.clone()
    }
}
