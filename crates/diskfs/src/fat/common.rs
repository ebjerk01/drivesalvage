// SPDX-License-Identifier: GPL-3.0-or-later
//! Helpers shared by the FAT and exFAT readers: little-endian fields, a bit
//! set, cluster runs as extents, the damage status of an entry whose tail
//! could not be located, and DOS timestamps.
//!
//! Provenance: original code. The DOS date and time layout is from the
//! Microsoft "FAT32 File System Specification" (fatgen103, v1.03, 2000),
//! section "Directory Entry Date/Time"; the exFAT timestamp layout from the
//! Microsoft "exFAT file system specification" (2019), section 7.4.8.

use std::io::{Read, Seek};

use drivesalvage_discfs::report::assess;
use drivesalvage_discfs::{BadRanges, ByteRange, DiscImage, Entry, Extent, Status};

/// Little-endian u16 at `o` (0 past the end).
pub(crate) fn u16le(b: &[u8], o: usize) -> u16 {
    b.get(o..o + 2)
        .map_or(0, |s| u16::from_le_bytes([s[0], s[1]]))
}

/// Little-endian u32 at `o` (0 past the end).
pub(crate) fn u32le(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4)
        .map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// Little-endian u64 at `o` (0 past the end).
pub(crate) fn u64le(b: &[u8], o: usize) -> u64 {
    b.get(o..o + 8).map_or(0, |s| {
        let mut a = [0u8; 8];
        a.copy_from_slice(s);
        u64::from_le_bytes(a)
    })
}

/// A fixed-size set of bits (one per cluster).
#[derive(Debug, Clone, Default)]
pub(crate) struct Bits {
    words: Vec<u64>,
    len: u64,
}

impl Bits {
    /// `len` bits, all clear.
    pub(crate) fn new(len: u64) -> Self {
        Bits {
            words: vec![0; len.div_ceil(64) as usize],
            len,
        }
    }

    /// Whether bit `i` is set (false out of range).
    pub(crate) fn get(&self, i: u64) -> bool {
        i < self.len && self.words[(i / 64) as usize] & (1 << (i % 64)) != 0
    }

    /// Set bit `i`; returns whether it was already set (out of range: true).
    pub(crate) fn set(&mut self, i: u64) -> bool {
        if i >= self.len {
            return true;
        }
        let w = &mut self.words[(i / 64) as usize];
        let was = *w & (1 << (i % 64)) != 0;
        *w |= 1 << (i % 64);
        was
    }
}

/// Coalesce clusters (in file order) into extents of `cluster_bytes` each,
/// clamped to `size`; `offset(c)` is the volume byte offset of cluster `c`.
/// Returns the extents and the number of file bytes they cover.
pub(crate) fn extents_of(
    clusters: &[u32],
    cluster_bytes: u64,
    size: u64,
    offset: impl Fn(u32) -> u64,
) -> (Vec<Extent>, u64) {
    let mut out: Vec<Extent> = Vec::new();
    let mut file_off = 0u64;
    let mut run: Option<(u64, u64, u64)> = None; // (file offset, disc offset, length)
    for &c in clusters {
        if file_off >= size {
            break;
        }
        let len = cluster_bytes.min(size - file_off);
        let d = offset(c);
        run = match run {
            Some((f, s, l)) if s.saturating_add(l) == d => Some((f, s, l + len)),
            Some((f, s, l)) => {
                out.push(Extent::data(f, s, l));
                Some((file_off, d, len))
            }
            None => Some((file_off, d, len)),
        };
        file_off += len;
    }
    if let Some((f, s, l)) = run {
        out.push(Extent::data(f, s, l));
    }
    (out, file_off)
}

/// Set the status of `e` from its extents and the mapfile, counting the bytes
/// from `located` to the end of the file (whose place on the volume is not
/// known) as damaged too.
pub(crate) fn finish_status<R: Read + Seek>(e: &mut Entry, img: &DiscImage<R>, located: u64) {
    assess(e, img);
    let size = e.size.unwrap_or(0);
    if located >= size || e.is_unknown() {
        return;
    }
    let mut bad = match &e.status {
        Status::Damaged {
            bad_byte_ranges, ..
        } => bad_byte_ranges.clone(),
        _ => Vec::new(),
    };
    bad.push(ByteRange::new(located, size));
    let bad = BadRanges::from_ranges(bad).ranges().to_vec();
    e.status = Status::Damaged {
        bad_bytes: bad.iter().map(ByteRange::len).sum(),
        bad_byte_ranges: bad,
    };
}

/// A DOS date and time (fatgen103) as ISO 8601 local time; `None` when unset
/// or invalid.
pub(crate) fn dos_time(date: u16, time: u16, centis: u8) -> Option<String> {
    if date == 0 {
        return None;
    }
    let year = 1980 + u32::from(date >> 9);
    let month = u32::from((date >> 5) & 0x0F);
    let day = u32::from(date & 0x1F);
    let hour = u32::from(time >> 11);
    let min = u32::from((time >> 5) & 0x3F);
    let sec = u32::from(time & 0x1F) * 2 + u32::from(centis / 100);
    if !(1..=12).contains(&month) || day == 0 || hour > 23 || min > 59 || sec > 59 {
        return None;
    }
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}"
    ))
}

/// Decode UTF-16LE code units, stopping at the first NUL; unpaired
/// surrogates become U+FFFD.
pub(crate) fn utf16_name(units: &[u16]) -> String {
    let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    char::decode_utf16(units[..end].iter().copied())
        .map(|r| r.unwrap_or('\u{FFFD}'))
        .collect()
}

/// Code page 437 (the IBM PC character set; the default OEM code page of
/// short FAT names) for bytes 0x80..=0xFF.
const CP437_HIGH: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{A0}";

/// One short-name byte as a character (code page 437 above 0x7F).
pub(crate) fn oem_char(b: u8) -> char {
    if b < 0x80 {
        char::from(b)
    } else {
        CP437_HIGH
            .chars()
            .nth(usize::from(b - 0x80))
            .unwrap_or('\u{FFFD}')
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cp437_table_is_complete() {
        assert_eq!(CP437_HIGH.chars().count(), 128);
        assert_eq!(oem_char(0x81), 'ü');
        assert_eq!(oem_char(0xE1), 'ß');
        assert_eq!(oem_char(b'A'), 'A');
    }

    #[test]
    fn runs_coalesce_and_clamp() {
        let (x, n) = extents_of(&[2, 3, 4, 9, 10], 512, 2000, |c| u64::from(c) * 512);
        assert_eq!(n, 2000);
        assert_eq!(x.len(), 2);
        assert_eq!((x[0].disc_offset, x[0].length), (Some(1024), 1536));
        assert_eq!((x[1].disc_offset, x[1].length), (Some(4608), 464));
        let (x, n) = extents_of(&[5], 512, 2000, |c| u64::from(c) * 512);
        assert_eq!((x.len(), n), (1, 512));
    }

    #[test]
    fn dos_times() {
        // 2024-02-29 13:45:58.
        let d = (44 << 9) | (2 << 5) | 29;
        let t = (13 << 11) | (45 << 5) | 29;
        assert_eq!(dos_time(d, t, 0).unwrap(), "2024-02-29T13:45:58");
        assert_eq!(dos_time(0, 0, 0), None);
        assert_eq!(dos_time((44 << 9) | (13 << 5) | 1, 0, 0), None);
    }

    #[test]
    fn bits() {
        let mut b = Bits::new(130);
        assert!(!b.set(129));
        assert!(b.set(129));
        assert!(b.get(129) && !b.get(128));
        assert!(b.set(130) && !b.get(1000));
    }
}
