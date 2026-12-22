// SPDX-License-Identifier: GPL-3.0-or-later
//! CD-TEXT: packs from the program's titles and names, and their encoding
//! as raw R-W sub-channel for the lead-in.
//!
//! A pack is 18 bytes: pack type (80h title, 81h performer, 82h songwriter,
//! 8Fh size information), track number, sequence number, block number and
//! character position, 12 bytes of text, and a CRC (x^16+x^12+x^5+1, all
//! bits inverted). Strings are NUL-terminated and run on from pack to pack;
//! packs are in pack type order; sequence numbers count from 0 within the
//! block (MMC-3 Annex J, Tables J.1-J.3). In the lead-in every 96-byte
//! block of raw P-W carries four packs, six bits per byte in R-W (bits
//! 5-0), 24 bytes per pack, most significant bits first (MMC-3 Annex J: "6
//! bits of each byte are R-W raw data ... converted from 6 bits to 8 bits
//! ... 4 chunks of 18 bytes").
//!
//! The 8Fh size information pack contents (character code, first and last
//! track, pack counts per type, last sequence number and language code per
//! block) follow public descriptions of the CD-TEXT format; they are a
//! hardware-validation item (docs/BURN.md). One block, English (09h),
//! ISO 8859-1, single-byte characters. Original code.
//!
//! Provenance: MMC-3 (T10/1363-D revision 10g) Annex J, Tables J.1-J.3, for the
//! pack format, the pack CRC and the R-W lead-in encoding. MMC-3 Annex J names
//! the fields of the 8Fh size-information pack (as
//! `drivesalvage_formats::cdtext` cites); their byte positions follow public
//! descriptions of the CD-TEXT format (see above) that are not named here.
//! Discs burned to the virtual recorder were read back with libcdio's
//! `cd-info` used as a black-box oracle (docs/BURN.md). Original code.

use drivesalvage_formats::subq::crc16;

use crate::program::Program;
use crate::Error;

/// Longest string written (the recommendation of MMC-3 Annex J).
pub const MAX_STRING: usize = 159;
/// Packs in a block.
pub const MAX_PACKS: usize = 255;

fn latin1(s: &str) -> Vec<u8> {
    s.chars()
        .map(|c| {
            u8::try_from(u32::from(c))
                .ok()
                .filter(|&b| b >= 0x20)
                .unwrap_or(b'?')
        })
        .take(MAX_STRING)
        .collect()
}

fn with_crc(mut p: [u8; 18]) -> [u8; 18] {
    let c = crc16(&p[..16]).to_be_bytes();
    p[16] = c[0];
    p[17] = c[1];
    p
}

/// Whether a pack's CRC matches.
pub fn crc_ok(p: &[u8; 18]) -> bool {
    crc16(&p[..16]).to_be_bytes() == [p[16], p[17]]
}

/// The packs of `program` (its stored packs if the image had them).
pub fn packs(program: &Program) -> Result<Vec<[u8; 18]>, Error> {
    if !program.cdtext_packs.is_empty() {
        return Ok(program.cdtext_packs.clone());
    }
    if !program.has_cdtext() {
        return Ok(Vec::new());
    }
    let first = program.tracks.first().map_or(1, |t| t.number);
    let last = program.tracks.last().map_or(1, |t| t.number);
    type Getter<'a> = Box<dyn Fn(usize) -> Option<String> + 'a>;
    let kinds: [(u8, Getter); 3] = [
        (
            0x80,
            Box::new(|i| {
                if i == 0 {
                    program.title.clone()
                } else {
                    program.tracks[i - 1].title.clone()
                }
            }),
        ),
        (
            0x81,
            Box::new(|i| {
                if i == 0 {
                    program.performer.clone()
                } else {
                    program.tracks[i - 1].performer.clone()
                }
            }),
        ),
        (
            0x82,
            Box::new(|i| {
                if i == 0 {
                    program.songwriter.clone()
                } else {
                    program.tracks[i - 1].songwriter.clone()
                }
            }),
        ),
    ];
    let mut out: Vec<[u8; 18]> = Vec::new();
    let mut counts = [0u8; 16];
    for (ty, get) in &kinds {
        let n = program.tracks.len() + 1;
        if (0..n).all(|i| get(i).is_none()) {
            continue;
        }
        // (track number, character position, byte) for every byte with its
        // terminator.
        let mut stream: Vec<(u8, usize, u8)> = Vec::new();
        for i in 0..n {
            let tno = if i == 0 {
                0
            } else {
                program.tracks[i - 1].number
            };
            let s = latin1(&get(i).unwrap_or_default());
            for (pos, b) in s.iter().copied().chain([0]).enumerate() {
                stream.push((tno, pos, b));
            }
        }
        for chunk in stream.chunks(12) {
            let mut p = [0u8; 18];
            p[0] = *ty;
            p[1] = chunk[0].0;
            p[3] = chunk[0].1.min(15) as u8;
            for (k, c) in chunk.iter().enumerate() {
                p[4 + k] = c.2;
            }
            out.push(p);
            counts[usize::from(ty - 0x80)] = counts[usize::from(ty - 0x80)].saturating_add(1);
        }
    }
    counts[15] = 3;
    if out.len() + 3 > MAX_PACKS {
        return Err(Error::refused(format!(
            "the CD-TEXT is {} packs, more than the {MAX_PACKS} a block holds; shorten the titles",
            out.len() + 3
        )));
    }
    let total = out.len() + 3;
    let mut size = [0u8; 36];
    size[0] = 0x00; // ISO 8859-1
    size[1] = first;
    size[2] = last;
    size[3] = 0x00; // no copy protection flags
    size[4..20].copy_from_slice(&counts);
    size[20] = (total - 1) as u8;
    size[28] = 0x09; // English
    for k in 0..3 {
        let mut p = [0u8; 18];
        p[0] = 0x8f;
        p[1] = k as u8;
        p[4..16].copy_from_slice(&size[k * 12..k * 12 + 12]);
        out.push(p);
    }
    for (seq, p) in out.iter_mut().enumerate() {
        p[2] = seq as u8;
        *p = with_crc(*p);
    }
    Ok(out)
}

/// One 96-byte raw R-W block from four packs.
pub fn encode_block(packs: &[[u8; 18]; 4]) -> [u8; 96] {
    let mut out = [0u8; 96];
    for (k, p) in packs.iter().enumerate() {
        for g in 0..6 {
            let v = (u32::from(p[g * 3]) << 16)
                | (u32::from(p[g * 3 + 1]) << 8)
                | u32::from(p[g * 3 + 2]);
            for s in 0..4 {
                out[k * 24 + g * 4 + s] = ((v >> (18 - 6 * s)) & 0x3f) as u8;
            }
        }
    }
    out
}

/// The lead-in R-W of `n` blocks: the packs repeated from the start.
pub fn leadin(packs: &[[u8; 18]], n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(n * 96);
    if packs.is_empty() {
        out.resize(n * 96, 0);
        return out;
    }
    let mut it = packs.iter().cycle();
    for _ in 0..n {
        let four = [
            *it.next().expect("cycle"),
            *it.next().expect("cycle"),
            *it.next().expect("cycle"),
            *it.next().expect("cycle"),
        ];
        out.extend_from_slice(&encode_block(&four));
    }
    out
}

/// Decodes a 96-byte raw R-W block into its four packs (the inverse of
/// [`encode_block`]).
pub fn decode_block(b: &[u8]) -> Vec<[u8; 18]> {
    b.as_chunks::<24>()
        .0
        .iter()
        .map(|sym| {
            let mut p = [0u8; 18];
            for g in 0..6 {
                let v = sym[g * 4..g * 4 + 4]
                    .iter()
                    .fold(0u32, |a, &s| (a << 6) | u32::from(s & 0x3f));
                p[g * 3] = (v >> 16) as u8;
                p[g * 3 + 1] = (v >> 8) as u8;
                p[g * 3 + 2] = v as u8;
            }
            p
        })
        .collect()
}
