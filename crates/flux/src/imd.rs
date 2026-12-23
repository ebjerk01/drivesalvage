// SPDX-License-Identifier: GPL-3.0-or-later
//! ImageDisk `.imd` sector images.
//!
//! An ASCII header line (`IMD v.vv: date time`) and comment, ended by
//! 0x1A. Then per track: mode (0-2: FM at 500/300/250 kbit/s, 3-5: MFM at
//! 500/300/250), cylinder, head (bit 7: a sector cylinder map follows,
//! bit 6: a sector head map follows), sector count, sector size code
//! (128 << n; 0xFF: a table of 16-bit sizes follows the maps), the sector
//! numbering map, the optional maps, then one record per sector: 0 data
//! unavailable; 1 normal data; 2 compressed (one fill byte); 3/4 the same
//! with a deleted data mark; 5/6 with a data error; 7/8 deleted with a
//! data error.
//!
//! Provenance: Dave Dunfield's ImageDisk documentation, the "IMD file
//! format" section of IMD.TXT (ImageDisk 1.18). Original code.

use crate::error::bad;
use crate::secimg::{SecRecord, SecTrack, SectorImage};
use crate::track::Encoding;
use crate::vote::SectorStatus;
use crate::Error;

pub const MAX_FILE: u64 = 64 << 20;

/// Parse an IMD file.
pub fn parse(d: &[u8]) -> Result<SectorImage, Error> {
    if !d.starts_with(b"IMD ") {
        return Err(bad("not an ImageDisk file (no 'IMD ' header)"));
    }
    let end = d
        .iter()
        .position(|&b| b == 0x1A)
        .ok_or_else(|| bad("IMD: no end of comment (0x1A)"))?;
    let text = String::from_utf8_lossy(&d[..end]).replace('\r', "");
    let (first, comment) = text.split_once('\n').unwrap_or((&text, ""));
    let mut img = SectorImage {
        format_name: "ImageDisk (.imd)",
        ..Default::default()
    };
    img.details
        .push(("header".into(), first.trim().chars().take(80).collect()));
    if !comment.trim().is_empty() {
        img.details
            .push(("comment".into(), comment.trim().chars().take(400).collect()));
    }
    let mut p = end + 1;
    let take = |p: &mut usize, n: usize| -> Result<&[u8], Error> {
        let s = d
            .get(*p..p.checked_add(n).ok_or_else(|| bad("IMD: overflow"))?)
            .ok_or_else(|| bad(format!("IMD: truncated at byte {}", *p)))?;
        *p += n;
        Ok(s)
    };
    while p < d.len() {
        if img.tracks.len() >= 1024 {
            return Err(bad("IMD: more than 1024 tracks"));
        }
        let h = take(&mut p, 5)?;
        let (mode, cyl, head, nsec, size) = (h[0], h[1], h[2], usize::from(h[3]), h[4]);
        let (encoding, rate) = match mode {
            0 => (Encoding::IbmFm, 500.0),
            1 => (Encoding::IbmFm, 300.0),
            2 => (Encoding::IbmFm, 250.0),
            3 => (Encoding::IbmMfm, 500.0),
            4 => (Encoding::IbmMfm, 300.0),
            5 => (Encoding::IbmMfm, 250.0),
            m => {
                return Err(bad(format!(
                    "IMD: unknown track mode {m} at cylinder {cyl}"
                )))
            }
        };
        let smap = take(&mut p, nsec)?.to_vec();
        let cmap = if head & 0x80 != 0 {
            Some(take(&mut p, nsec)?.to_vec())
        } else {
            None
        };
        let hmap = if head & 0x40 != 0 {
            Some(take(&mut p, nsec)?.to_vec())
        } else {
            None
        };
        let sizes: Vec<usize> = if size == 0xFF {
            let t = take(&mut p, nsec * 2)?;
            t.chunks(2)
                .map(|c| usize::from(u16::from_le_bytes([c[0], c[1]])))
                .collect()
        } else if size <= 6 {
            vec![128usize << size; nsec]
        } else {
            return Err(bad(format!(
                "IMD: sector size code {size} at cylinder {cyl}"
            )));
        };
        let phead = head & 1;
        let mut t = SecTrack {
            cyl,
            head: phead,
            encoding,
            rate_kbps: Some(rate),
            sectors: Vec::with_capacity(nsec),
        };
        for k in 0..nsec {
            let len = sizes[k];
            if !(128..=16384).contains(&len) || !len.is_power_of_two() {
                return Err(bad(format!("IMD: sector size {len} at cylinder {cyl}")));
            }
            let typ = take(&mut p, 1)?[0];
            let (data, status, deleted) = match typ {
                0 => (Vec::new(), SectorStatus::NoData, false),
                1 | 3 | 5 | 7 => (take(&mut p, len)?.to_vec(), SectorStatus::Good, false),
                2 | 4 | 6 | 8 => (vec![take(&mut p, 1)?[0]; len], SectorStatus::Good, false),
                n => return Err(bad(format!("IMD: unknown sector record type {n}"))),
            };
            let deleted = deleted || matches!(typ, 3 | 4 | 7 | 8);
            let status = if matches!(typ, 5..=8) {
                SectorStatus::Bad
            } else {
                status
            };
            t.sectors.push(SecRecord {
                cyl: cmap.as_ref().map_or(cyl, |m| m[k]),
                head: hmap.as_ref().map_or(phead, |m| m[k]),
                sector: smap[k],
                size_code: (len / 128).trailing_zeros() as u8,
                status,
                deleted,
                data,
            });
        }
        img.tracks.push(t);
    }
    Ok(img)
}
