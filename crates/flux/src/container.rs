// SPDX-License-Identifier: GPL-3.0-or-later
//! Output containers for a decoded sector image: raw, D64 (with the
//! optional error bytes) and DiskCopy 4.2.
//!
//! **D64** is the raw 1541 image (track 1 sector 0 first, 683 sectors for
//! 35 tracks, 768 for 40), optionally followed by one error byte per
//! sector in the same order: 01 no error, 02 header block not found (DOS
//! error 20), 04 data block not found (22), 05 data checksum error (23),
//! 09 header checksum error (27) and others not produced here.
//!
//! **DiskCopy 4.2** (Macintosh `.image`/`.dc42`): an 84-byte header, all
//! numbers big endian: the image name as a Pascal string in 64 bytes, the
//! data size, the tag size, the data checksum, the tag checksum (u32
//! each), the disk encoding (0 GCR 400K, 1 GCR 800K, 2 MFM 720K, 3 MFM
//! 1440K), the format byte (the GCR address field's format: 02 Mac 400K,
//! 22 Mac 800K; MFM: 22 double sided 512-byte sectors) and the word 0100;
//! then the sector data in block order and the tags (12 bytes per block).
//! A checksum adds every big-endian 16-bit word to a 32-bit sum and
//! rotates the sum right by one bit after each; the tag checksum leaves
//! out the first 12 tag bytes.
//!
//! Each container comes with its byte map: the image's sector ranges at
//! their place in the file, headers and error bytes as good, tags with the
//! status of their sector.
//!
//! Provenance: Peter Schepers, `D64.TXT` (layout and error codes); the
//! DiskCopy 4.2 format description (Apple II File Type Note $E0/0005 as
//! summarised on the DiscFerret wiki, "Apple DiskCopy 4.2"). Original
//! code.

use serde::Serialize;

use crate::disk::{push_range, Image, MapRange, MapStatus, Zones};
use crate::track::Encoding;
use crate::vote::SectorStatus;
use crate::Error;

/// The file format to write a sector image in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Container {
    /// The sectors as they are.
    #[default]
    Raw,
    /// Commodore D64: raw, plus error bytes when `errors` says so.
    D64,
    /// Apple DiskCopy 4.2.
    Dc42,
}

/// When a D64 gets its error bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ErrorInfo {
    /// Only when a sector is not good.
    #[default]
    Auto,
    Always,
    Never,
}

impl Container {
    pub fn name(self) -> &'static str {
        match self {
            Container::Raw => "raw",
            Container::D64 => "d64",
            Container::Dc42 => "dc42",
        }
    }

    pub fn parse(s: &str) -> Option<Container> {
        match s {
            "raw" | "img" => Some(Container::Raw),
            "d64" => Some(Container::D64),
            "dc42" | "diskcopy" => Some(Container::Dc42),
            _ => None,
        }
    }

    /// The container an output file name suggests (`.d64`, `.dc42`,
    /// `.image`), else raw.
    pub fn from_extension(ext: &str) -> Container {
        match ext.to_ascii_lowercase().as_str() {
            "d64" => Container::D64,
            "dc42" | "image" => Container::Dc42,
            _ => Container::Raw,
        }
    }
}

/// A file to write and the status of its bytes.
#[derive(Debug, Clone)]
pub struct FileImage {
    pub bytes: Vec<u8>,
    pub map: Vec<MapRange>,
    /// D64: error bytes were appended.
    pub error_info: bool,
}

/// The D64 error byte of a sector status.
pub fn d64_error_code(s: SectorStatus) -> u8 {
    match s {
        SectorStatus::Good | SectorStatus::Voted => 0x01,
        // Data block found, checksum wrong (DOS error 23).
        SectorStatus::Bad | SectorStatus::Weak => 0x05,
        // Header found, no data block (22).
        SectorStatus::NoData => 0x04,
        // No header (20).
        SectorStatus::Missing | SectorStatus::Untried => 0x02,
    }
}

/// The DiskCopy checksum of a byte area.
pub fn dc42_checksum(b: &[u8]) -> u32 {
    b.chunks(2).fold(0u32, |sum, w| {
        let word = u32::from(w[0]) << 8 | u32::from(w.get(1).copied().unwrap_or(0));
        sum.wrapping_add(word).rotate_right(1)
    })
}

fn shifted(map: &[MapRange], by: u64, out: &mut Vec<MapRange>) {
    for m in map {
        push_range(out, m.pos + by, m.size, m.status);
    }
}

/// Lay an image out in a container.
pub fn write(
    img: &Image,
    encoding: Encoding,
    container: Container,
    errors: ErrorInfo,
    name: &str,
) -> Result<FileImage, Error> {
    match container {
        Container::Raw => Ok(FileImage {
            bytes: img.data.clone(),
            map: img.map.clone(),
            error_info: false,
        }),
        Container::D64 => {
            if encoding != Encoding::C64Gcr || img.geometry.zones != Zones::Commodore {
                return Err(Error::new(
                    "a D64 holds Commodore 1541 disks only (this layout is not one); write a raw image instead",
                ));
            }
            let any_bad = img.slots.iter().any(|s| !s.is_good());
            let with = match errors {
                ErrorInfo::Always => true,
                ErrorInfo::Never => false,
                ErrorInfo::Auto => any_bad,
            };
            let mut bytes = img.data.clone();
            let mut map = img.map.clone();
            if with {
                let at = bytes.len() as u64;
                bytes.extend(img.slots.iter().map(|&s| d64_error_code(s)));
                push_range(&mut map, at, img.slots.len() as u64, MapStatus::Good);
            }
            Ok(FileImage {
                bytes,
                map,
                error_info: with,
            })
        }
        Container::Dc42 => dc42(img, encoding, name),
    }
}

fn dc42(img: &Image, encoding: Encoding, name: &str) -> Result<FileImage, Error> {
    let g = img.geometry;
    let (disk_enc, format) = match (encoding, g.heads, img.data.len()) {
        (Encoding::MacGcr, 1, 409_600) => (0u8, 0x02u8),
        (Encoding::MacGcr, 2, 819_200) => (1, 0x22),
        (Encoding::IbmMfm, 2, 737_280) => (2, 0x22),
        (Encoding::IbmMfm, 2, 1_474_560) => (3, 0x22),
        _ => {
            return Err(Error::new(
                "DiskCopy 4.2 holds Macintosh 400K/800K GCR and 720K/1440K MFM disks only; write a raw image instead",
            ))
        }
    };
    let mut h = vec![0u8; 84];
    let clean: Vec<u8> = name
        .bytes()
        .map(|b| if (0x20..0x7F).contains(&b) { b } else { b'?' })
        .take(63)
        .collect();
    h[0] = clean.len() as u8;
    h[1..1 + clean.len()].copy_from_slice(&clean);
    let tags: &[u8] = if img.tag_size == 12 { &img.tags } else { &[] };
    h[0x40..0x44].copy_from_slice(&(img.data.len() as u32).to_be_bytes());
    h[0x44..0x48].copy_from_slice(&(tags.len() as u32).to_be_bytes());
    h[0x48..0x4C].copy_from_slice(&dc42_checksum(&img.data).to_be_bytes());
    let tag_sum = if tags.len() > 12 {
        dc42_checksum(&tags[12..])
    } else {
        0
    };
    h[0x4C..0x50].copy_from_slice(&tag_sum.to_be_bytes());
    h[0x50] = disk_enc;
    h[0x51] = format;
    h[0x52] = 0x01;
    h[0x53] = 0x00;
    let mut map = Vec::new();
    push_range(&mut map, 0, 84, MapStatus::Good);
    shifted(&img.map, 84, &mut map);
    let tag_at = 84 + img.data.len() as u64;
    if !tags.is_empty() {
        for (i, &s) in img.slots.iter().enumerate() {
            push_range(&mut map, tag_at + 12 * i as u64, 12, MapStatus::of(s));
        }
    }
    let mut bytes = h;
    bytes.extend_from_slice(&img.data);
    bytes.extend_from_slice(tags);
    Ok(FileImage {
        bytes,
        map,
        error_info: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_and_codes() {
        // Two words: (0 + 0x0102) ror 1 = 0x81, then (0x81 + 0x0304) ror 1.
        assert_eq!(dc42_checksum(&[1, 2]), 0x0000_0081);
        assert_eq!(
            dc42_checksum(&[1, 2, 3, 4]),
            (0x81u32 + 0x0304).rotate_right(1)
        );
        assert_eq!(dc42_checksum(&[]), 0);
        assert_eq!(d64_error_code(SectorStatus::Good), 1);
        assert_eq!(d64_error_code(SectorStatus::Bad), 5);
        assert_eq!(d64_error_code(SectorStatus::NoData), 4);
        assert_eq!(d64_error_code(SectorStatus::Missing), 2);
        assert_eq!(Container::from_extension("D64"), Container::D64);
        assert_eq!(Container::from_extension("image"), Container::Dc42);
        assert_eq!(Container::from_extension("img"), Container::Raw);
    }
}
