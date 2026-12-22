// SPDX-License-Identifier: GPL-3.0-or-later
//! CD-TEXT packs: decoding what READ TOC/PMA/ATIP format 0101b returns, and
//! encoding packs (for virtual drives and tests).
//!
//! # Provenance
//!
//! - MMC-3 (T10/1363-D revision 10g, public draft) Annex J "CD-TEXT Format in the
//!   Lead-in Area": the 18-byte pack (ID1 pack type 80h-8Fh, ID2 track number with
//!   the extension flag in bit 7, ID3 sequence number, ID4 with the double-byte
//!   flag in bit 7, the block number in bits 6-4 and the character position in
//!   bits 3-0, 12 text bytes, a 16-bit CRC); NUL-terminated strings for the disc
//!   (track 0) then each track, running across packs; a TAB string meaning "same
//!   as the previous track"; the size information pack type 8Fh (character code,
//!   first and last track, copyright, pack counts per type, last sequence number
//!   and language code per block).
//! - MMC-6 (T10/1836-D revision 2g) 6.25 READ TOC/PMA/ATIP format 0101b: a
//!   4-byte header followed by the packs.
//! - The pack CRC is the CRC of the Q sub-channel (x^16 + x^12 + x^5 + 1, bits
//!   inverted, ECMA-130 22.3.3.6), computed over the first 16 bytes
//!   ([`crate::subq::crc16`]).
//!
//! Character codes: 00h ISO 8859-1 and 01h ASCII are decoded; 80h (MS-JIS) and
//! other double-byte blocks are reported with their raw bytes escaped. Original
//! code.

use serde::Serialize;

use crate::subq::crc16;

/// Bytes per pack including its CRC.
pub const PACK_LEN: usize = 18;
/// Text bytes per pack.
pub const TEXT_LEN: usize = 12;
/// Most packs accepted from a drive (8 blocks of 256 sequence numbers).
pub const MAX_PACKS: usize = 2048;

/// Pack types with text.
pub const TITLE: u8 = 0x80;
pub const PERFORMER: u8 = 0x81;
pub const SONGWRITER: u8 = 0x82;
pub const COMPOSER: u8 = 0x83;
pub const ARRANGER: u8 = 0x84;
pub const MESSAGE: u8 = 0x85;
pub const DISC_ID: u8 = 0x86;
pub const GENRE: u8 = 0x87;
pub const UPC_ISRC: u8 = 0x8E;
pub const SIZE_INFO: u8 = 0x8F;

/// The text fields this module decodes, with their names.
pub const TEXT_TYPES: [(u8, &str); 9] = [
    (TITLE, "title"),
    (PERFORMER, "performer"),
    (SONGWRITER, "songwriter"),
    (COMPOSER, "composer"),
    (ARRANGER, "arranger"),
    (MESSAGE, "message"),
    (DISC_ID, "disc_id"),
    (GENRE, "genre"),
    (UPC_ISRC, "upc_isrc"),
];

/// The strings of one pack type: index 0 the disc, then track numbers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
pub struct TextField {
    /// Pack type (80h-8Eh).
    pub pack_type: u8,
    /// Field name (`title`, `performer`, ...).
    pub name: String,
    /// `(track, text)`; track 0 is the disc.
    pub values: Vec<(u8, String)>,
}

/// One language block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
pub struct Block {
    /// Block number 0-7.
    pub number: u8,
    /// Character code from the size information (00h ISO 8859-1, 01h ASCII,
    /// 80h MS-JIS), if present.
    pub charset: Option<u8>,
    /// Language code from the size information.
    pub language: Option<u8>,
    /// Decoded fields.
    pub fields: Vec<TextField>,
}

impl Block {
    /// The text of `pack_type` for `track` (0 = disc).
    pub fn get(&self, pack_type: u8, track: u8) -> Option<&str> {
        self.fields
            .iter()
            .find(|f| f.pack_type == pack_type)?
            .values
            .iter()
            .find(|(t, _)| *t == track)
            .map(|(_, s)| s.as_str())
    }
}

/// Decoded CD-TEXT.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
pub struct CdTextData {
    /// Blocks in number order.
    pub blocks: Vec<Block>,
    /// Packs read.
    pub packs: usize,
    /// Packs whose CRC did not match (and was not zero); they were skipped.
    pub bad_crc: usize,
    /// Packs with a zero CRC field (some drives clear it); they were used.
    pub zero_crc: usize,
}

impl CdTextData {
    /// The first block (normally block 0, the main language).
    pub fn main(&self) -> Option<&Block> {
        self.blocks.first()
    }
}

/// Splits a READ TOC format 0101b response into packs (header dropped, at most
/// [`MAX_PACKS`]). A trailing partial pack is ignored.
pub fn packs_from_toc(resp: &[u8]) -> Vec<[u8; PACK_LEN]> {
    if resp.len() < 4 {
        return Vec::new();
    }
    let len = usize::from(u16::from_be_bytes([resp[0], resp[1]]));
    let end = (2 + len).min(resp.len());
    if end <= 4 {
        return Vec::new();
    }
    resp[4..end]
        .as_chunks::<PACK_LEN>()
        .0
        .iter()
        .take(MAX_PACKS)
        .map(|c| {
            let mut p = [0u8; PACK_LEN];
            p.copy_from_slice(c);
            p
        })
        .collect()
}

fn pack_crc_ok(p: &[u8; PACK_LEN]) -> bool {
    crc16(&p[..16]) == u16::from_be_bytes([p[16], p[17]])
}

fn latin1(b: &[u8]) -> String {
    b.iter().map(|&c| char::from(c)).collect()
}

fn escaped(b: &[u8]) -> String {
    b.iter().map(|c| format!("\\x{c:02x}")).collect()
}

/// Decodes packs. Never panics; packs with a wrong (nonzero) CRC are skipped.
pub fn decode(packs: &[[u8; PACK_LEN]]) -> CdTextData {
    let mut out = CdTextData {
        packs: packs.len(),
        ..CdTextData::default()
    };
    let mut good: Vec<&[u8; PACK_LEN]> = Vec::new();
    for p in packs.iter().take(MAX_PACKS) {
        if p[16] == 0 && p[17] == 0 && !pack_crc_ok(p) {
            out.zero_crc += 1;
            good.push(p);
        } else if pack_crc_ok(p) {
            good.push(p);
        } else {
            out.bad_crc += 1;
        }
    }
    for block in 0u8..8 {
        let in_block: Vec<&[u8; PACK_LEN]> = good
            .iter()
            .copied()
            .filter(|p| (p[3] >> 4) & 0x07 == block && (0x80..=0x8F).contains(&p[0]))
            .collect();
        if in_block.is_empty() {
            continue;
        }
        let mut b = Block {
            number: block,
            ..Block::default()
        };
        // Size information: three packs of type 8Fh, ID2 0, 1, 2.
        let mut size = [0u8; 36];
        let mut have_size = false;
        for p in in_block.iter().filter(|p| p[0] == SIZE_INFO) {
            let i = usize::from(p[1] & 0x7F);
            if i < 3 {
                size[i * 12..i * 12 + 12].copy_from_slice(&p[4..16]);
                have_size |= i == 0;
            }
        }
        if have_size {
            b.charset = Some(size[0]);
            b.language = Some(size[28 + usize::from(block)]);
        }
        let dbcs_block = in_block.iter().any(|p| p[3] & 0x80 != 0);
        for &(ty, name) in TEXT_TYPES.iter() {
            let mut of_type: Vec<&[u8; PACK_LEN]> = in_block
                .iter()
                .copied()
                .filter(|p| p[0] == ty && p[1] & 0x80 == 0)
                .collect();
            if of_type.is_empty() {
                continue;
            }
            of_type.sort_by_key(|p| p[2]);
            of_type.dedup_by_key(|p| p[2]);
            let first_track = of_type[0][1] & 0x7F;
            let mut text = Vec::with_capacity(of_type.len() * TEXT_LEN);
            for p in &of_type {
                text.extend_from_slice(&p[4..16]);
            }
            let dbcs = dbcs_block || b.charset == Some(0x80);
            let values = split_strings(&text, first_track, dbcs, ty == GENRE, b.charset);
            if !values.is_empty() {
                b.fields.push(TextField {
                    pack_type: ty,
                    name: name.to_string(),
                    values,
                });
            }
        }
        out.blocks.push(b);
    }
    out
}

fn split_strings(
    text: &[u8],
    first_track: u8,
    dbcs: bool,
    genre: bool,
    charset: Option<u8>,
) -> Vec<(u8, String)> {
    let mut values: Vec<(u8, String)> = Vec::new();
    let unit = if dbcs { 2 } else { 1 };
    let mut track = first_track;
    let mut i = 0;
    let mut cur: Vec<u8> = Vec::new();
    let mut prev: Option<String> = None;
    while i + unit <= text.len() {
        let is_nul = text[i..i + unit].iter().all(|&c| c == 0);
        if is_nul {
            let mut bytes = std::mem::take(&mut cur);
            if genre && track == 0 && bytes.len() >= 2 {
                // Genre: a 2-byte genre code, then the text.
                bytes.drain(..2);
            }
            let tab = bytes.len() == unit && bytes.iter().all(|&c| c == 0x09);
            let s = if tab {
                prev.clone().unwrap_or_default()
            } else if dbcs || !matches!(charset, None | Some(0x00) | Some(0x01)) {
                if bytes.iter().all(|c| c.is_ascii() && *c >= 0x20) {
                    latin1(&bytes)
                } else {
                    escaped(&bytes)
                }
            } else {
                latin1(&bytes)
            };
            if !s.is_empty() || tab {
                values.push((track, s.clone()));
            }
            prev = Some(s);
            if track == 99 {
                break;
            }
            track += 1;
        } else {
            cur.extend_from_slice(&text[i..i + unit]);
            if cur.len() > 4096 {
                break;
            }
        }
        i += unit;
    }
    values
}

/// What to encode: for each pack type, `(track, text)` pairs; track 0 is the
/// disc. Single-byte ISO 8859-1 (characters above U+00FF become `?`), block 0,
/// language English (09h).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EncodeInput {
    pub first_track: u8,
    pub last_track: u8,
    pub fields: Vec<(u8, Vec<(u8, String)>)>,
}

fn latin1_bytes(s: &str) -> Vec<u8> {
    s.chars()
        .map(|c| u8::try_from(u32::from(c)).unwrap_or(b'?'))
        .filter(|&b| b != 0)
        .collect()
}

/// Encodes CD-TEXT packs (with CRCs) for block 0. Every track from 0 to
/// `last_track` gets a string for each field type present (empty if missing).
pub fn encode(input: &EncodeInput) -> Vec<[u8; PACK_LEN]> {
    let mut packs: Vec<[u8; PACK_LEN]> = Vec::new();
    let mut counts = [0u8; 16];
    let mut seq: u8 = 0;
    let mut types: Vec<&(u8, Vec<(u8, String)>)> = input
        .fields
        .iter()
        .filter(|(t, _)| (0x80..0x8F).contains(t))
        .collect();
    types.sort_by_key(|(t, _)| *t);
    for (ty, values) in types {
        // The string bytes, with the track each string belongs to.
        let mut stream: Vec<(u8, u8, usize)> = Vec::new(); // (byte, track, pos in string)
        let tracks = std::iter::once(0u8).chain(input.first_track..=input.last_track);
        for t in tracks {
            let s = values
                .iter()
                .find(|(n, _)| *n == t)
                .map(|(_, s)| latin1_bytes(s))
                .unwrap_or_default();
            for (k, &c) in s.iter().enumerate() {
                stream.push((c, t, k));
            }
            stream.push((0, t, s.len()));
        }
        for chunk in stream.chunks(TEXT_LEN) {
            let mut p = [0u8; PACK_LEN];
            p[0] = *ty;
            p[1] = chunk[0].1;
            p[2] = seq;
            p[3] = chunk[0].2.min(15) as u8;
            for (k, &(c, _, _)) in chunk.iter().enumerate() {
                p[4 + k] = c;
            }
            let crc = crc16(&p[..16]);
            p[16..].copy_from_slice(&crc.to_be_bytes());
            packs.push(p);
            counts[usize::from(ty - 0x80)] = counts[usize::from(ty - 0x80)].saturating_add(1);
            seq = seq.wrapping_add(1);
        }
    }
    counts[15] = 3;
    let mut size = [0u8; 36];
    size[0] = 0x00;
    size[1] = input.first_track;
    size[2] = input.last_track;
    size[4..20].copy_from_slice(&counts);
    size[20] = seq.wrapping_add(2); // last sequence number of block 0
    size[28] = 0x09;
    for i in 0..3u8 {
        let mut p = [0u8; PACK_LEN];
        p[0] = SIZE_INFO;
        p[1] = i;
        p[2] = seq;
        let at = usize::from(i) * 12;
        p[4..16].copy_from_slice(&size[at..at + 12]);
        let crc = crc16(&p[..16]);
        p[16..].copy_from_slice(&crc.to_be_bytes());
        packs.push(p);
        seq = seq.wrapping_add(1);
    }
    packs
}

/// A READ TOC format 0101b response for `packs` (header with the data length).
pub fn toc_response(packs: &[[u8; PACK_LEN]]) -> Vec<u8> {
    let mut d = vec![0u8; 4];
    for p in packs {
        d.extend_from_slice(p);
    }
    let n = u16::try_from(d.len() - 2).unwrap_or(u16::MAX);
    d[0..2].copy_from_slice(&n.to_be_bytes());
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> EncodeInput {
        EncodeInput {
            first_track: 1,
            last_track: 3,
            fields: vec![
                (
                    TITLE,
                    vec![
                        (0, "Test Album".into()),
                        (1, "First".into()),
                        (2, "A rather long second title, over twelve".into()),
                        (3, "Trois è".into()),
                    ],
                ),
                (
                    PERFORMER,
                    vec![(0, "Band".into()), (1, "Band".into()), (3, "Guest".into())],
                ),
            ],
        }
    }

    #[test]
    fn round_trip() {
        let packs = encode(&sample());
        assert!(packs.iter().all(pack_crc_ok));
        let d = decode(&packs);
        assert_eq!(d.bad_crc, 0);
        let b = d.main().unwrap();
        assert_eq!(b.charset, Some(0));
        assert_eq!(b.language, Some(9));
        assert_eq!(b.get(TITLE, 0), Some("Test Album"));
        assert_eq!(
            b.get(TITLE, 2),
            Some("A rather long second title, over twelve")
        );
        assert_eq!(b.get(TITLE, 3), Some("Trois è"));
        assert_eq!(b.get(PERFORMER, 1), Some("Band"));
        assert_eq!(b.get(PERFORMER, 2), None);
        assert_eq!(b.get(PERFORMER, 3), Some("Guest"));
        // Through a TOC response.
        let again = decode(&packs_from_toc(&toc_response(&packs)));
        assert_eq!(again, d);
    }

    #[test]
    fn tab_repeats_and_bad_crc() {
        let mut input = sample();
        input.fields[1].1 = vec![(1, "Same".into()), (2, "\t".into())];
        let mut packs = encode(&input);
        let d = decode(&packs);
        assert_eq!(d.main().unwrap().get(PERFORMER, 2), Some("Same"));
        packs[0][5] ^= 0xFF;
        let d = decode(&packs);
        assert_eq!(d.bad_crc, 1);
        // Zeroed CRCs are accepted.
        let mut z = encode(&sample());
        for p in &mut z {
            p[16] = 0;
            p[17] = 0;
        }
        let d = decode(&z);
        assert_eq!(d.zero_crc, z.len());
        assert_eq!(d.main().unwrap().get(TITLE, 1), Some("First"));
    }

    #[test]
    fn hostile_input_never_panics() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let good = toc_response(&encode(&sample()));
        for _ in 0..3000 {
            let mut r = good.clone();
            match next() % 3 {
                0 => r.truncate((next() % (r.len() as u64 + 1)) as usize),
                1 => {
                    for _ in 0..4 {
                        let i = (next() % r.len() as u64) as usize;
                        r[i] ^= 1 << (next() % 8);
                    }
                }
                _ => {
                    r = (0..(next() % 400)).map(|_| next() as u8).collect();
                }
            }
            let packs = packs_from_toc(&r);
            let _ = decode(&packs);
            // Ignore CRCs entirely: decode garbage as zero-CRC packs.
            let z: Vec<[u8; PACK_LEN]> = packs
                .iter()
                .map(|p| {
                    let mut q = *p;
                    q[16] = 0;
                    q[17] = 0;
                    q
                })
                .collect();
            let _ = decode(&z);
        }
    }
}
