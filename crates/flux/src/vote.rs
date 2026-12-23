// SPDX-License-Identifier: GPL-3.0-or-later
//! Merging the copies of each sector read from several revolutions.
//!
//! Per sector: the first copy (in time order) whose CRC is good is used.
//! Without one, the copies are voted bit by bit (majority; a tie keeps the
//! earliest copy's bit) and the vote's CRC is checked again. Bits that
//! differ between copies make the sector *weak* (an unstable read: a
//! fading or deliberately weak area); a sector whose copies agree but fail
//! the CRC is *bad*.
//!
//! Provenance: original code (our own design, the usual majority vote of
//! multi-read recovery, as in `drivesalvage-merge`).

use std::collections::BTreeMap;

use serde::Serialize;

use crate::track::Encoding;
use crate::{amiga, fm, mac, mfm};

/// A data field as read once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawData {
    /// The payload followed by its check bytes (2 CRC bytes for IBM, the
    /// 4-byte data checksum for Amiga).
    pub bytes: Vec<u8>,
    /// The data address mark (IBM).
    pub mark: u8,
    pub deleted: bool,
    pub crc_ok: bool,
    pub rev: usize,
}

/// A sector ID (and its data field, if found) as read once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawSector {
    pub encoding: Encoding,
    pub cyl: u8,
    pub head: u8,
    pub sector: u8,
    pub size_code: u8,
    /// The ID field's CRC (Amiga: header checksum) is good.
    pub id_ok: bool,
    pub data: Option<RawData>,
    /// Cell position of the ID's sync.
    pub cell_pos: usize,
    pub rev: usize,
}

/// What became of a sector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SectorStatus {
    /// A copy with a good CRC.
    Good,
    /// No good copy, but the bitwise vote of the copies has a good CRC.
    Voted,
    /// The copies differ and no vote checks: weak bits.
    Weak,
    /// The copies agree (or there is one) and the CRC fails.
    Bad,
    /// The ID was found but no data field.
    NoData,
    /// Not found at all (only for expected sectors of a geometry).
    Missing,
    /// The track was not in the input.
    Untried,
}

impl SectorStatus {
    /// The data can be trusted.
    pub fn is_good(self) -> bool {
        matches!(self, SectorStatus::Good | SectorStatus::Voted)
    }

    pub fn name(self) -> &'static str {
        match self {
            SectorStatus::Good => "good",
            SectorStatus::Voted => "voted",
            SectorStatus::Weak => "weak",
            SectorStatus::Bad => "bad",
            SectorStatus::NoData => "no-data",
            SectorStatus::Missing => "missing",
            SectorStatus::Untried => "untried",
        }
    }
}

/// One sector after merging.
#[derive(Debug, Clone, Serialize)]
pub struct Sector {
    pub encoding: Encoding,
    /// The physical track it was read from.
    pub phys_cyl: u8,
    pub phys_head: u8,
    /// Cylinder, head, record and size code from the ID field.
    pub cyl: u8,
    pub head: u8,
    pub sector: u8,
    pub size_code: u8,
    pub status: SectorStatus,
    /// The payload (best effort when not good).
    #[serde(skip)]
    pub data: Vec<u8>,
    /// Tag bytes stored with the sector (Macintosh GCR: 12), else empty.
    #[serde(skip)]
    pub tags: Vec<u8>,
    pub deleted: bool,
    /// Times the ID was seen.
    pub ids: u32,
    /// Data fields read.
    pub copies: u32,
    /// Data fields with a good CRC.
    pub good_copies: u32,
    /// Revolution of the copy used, when good.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rev: Option<usize>,
    /// Bits that differ between copies.
    pub weak_bits: u32,
    /// Good copies with different contents (duplicate IDs, protection).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub conflicting: bool,
}

impl Sector {
    pub fn size(&self) -> usize {
        128usize << self.size_code.min(7)
    }
}

/// Number of check bytes after the payload.
pub fn check_len(e: Encoding) -> usize {
    match e {
        Encoding::AmigaMfm => 4,
        Encoding::Apple2Gcr | Encoding::Apple2Gcr13 => 0,
        Encoding::C64Gcr => 1,
        // 12 tag bytes and the 3-byte checksum.
        Encoding::MacGcr => 15,
        Encoding::IbmMfm | Encoding::IbmFm => 2,
    }
}

/// Does a data field check?
pub fn verify(e: Encoding, mark: u8, bytes: &[u8]) -> bool {
    match e {
        Encoding::IbmMfm => mfm::verify(mark, bytes),
        Encoding::IbmFm => fm::verify(mark, bytes),
        Encoding::AmigaMfm => amiga::verify(bytes),
        Encoding::MacGcr => mac::verify(bytes),
        // The 5/6-bit checksums and the 8-bit XOR are too weak to accept
        // a vote on.
        Encoding::Apple2Gcr | Encoding::Apple2Gcr13 | Encoding::C64Gcr => false,
    }
}

/// Tag bytes after the payload of a data field.
pub fn tag_len(e: Encoding) -> usize {
    if e == Encoding::MacGcr {
        mac::TAGS
    } else {
        0
    }
}

fn tags_of(e: Encoding, size: usize, bytes: &[u8]) -> Vec<u8> {
    let n = tag_len(e);
    let mut t = bytes.get(size..size + n).unwrap_or(&[]).to_vec();
    t.resize(n, 0);
    t
}

type Key = (Encoding, u8, u8, u8, u8);

/// Merge the copies of each sector. Copies with a damaged ID are used only
/// when their fields match a sector also seen with a good ID.
pub fn merge(raw: &[RawSector]) -> Vec<Sector> {
    let mut groups: BTreeMap<Key, Vec<&RawSector>> = BTreeMap::new();
    for r in raw.iter().filter(|r| r.id_ok) {
        groups
            .entry((r.encoding, r.cyl, r.head, r.sector, r.size_code))
            .or_default()
            .push(r);
    }
    for r in raw.iter().filter(|r| !r.id_ok) {
        if let Some(g) = groups.get_mut(&(r.encoding, r.cyl, r.head, r.sector, r.size_code)) {
            g.push(r);
        }
    }
    groups
        .into_iter()
        .map(|((encoding, cyl, head, sector, size_code), mut g)| {
            g.sort_by_key(|r| (r.rev, r.cell_pos));
            let size = 128usize << size_code.min(7);
            let copies: Vec<&RawData> = g.iter().filter_map(|r| r.data.as_ref()).collect();
            let good: Vec<&RawData> = copies.iter().copied().filter(|d| d.crc_ok).collect();
            let mut s = Sector {
                encoding,
                phys_cyl: cyl,
                phys_head: head,
                cyl,
                head,
                sector,
                size_code,
                status: SectorStatus::NoData,
                data: vec![0; size],
                tags: vec![0; tag_len(encoding)],
                deleted: false,
                ids: g.len() as u32,
                copies: copies.len() as u32,
                good_copies: good.len() as u32,
                rev: None,
                weak_bits: 0,
                conflicting: false,
            };
            if let Some(first) = good.first() {
                s.status = SectorStatus::Good;
                s.data = first.bytes[..size.min(first.bytes.len())].to_vec();
                s.tags = tags_of(encoding, size, &first.bytes);
                s.deleted = first.deleted;
                s.rev = Some(first.rev);
                s.conflicting = good.iter().any(|d| d.bytes != first.bytes);
            } else if let Some(first) = copies.first() {
                let same: Vec<&RawData> = copies
                    .iter()
                    .copied()
                    .filter(|d| d.bytes.len() == first.bytes.len())
                    .collect();
                let (voted, weak) = vote_bits(&same);
                s.weak_bits = weak;
                s.deleted = first.deleted;
                if same.len() > 1 && verify(encoding, first.mark, &voted) {
                    s.status = SectorStatus::Voted;
                } else if weak > 0 {
                    s.status = SectorStatus::Weak;
                } else {
                    s.status = SectorStatus::Bad;
                }
                s.data = voted[..size.min(voted.len())].to_vec();
                s.tags = tags_of(encoding, size, &voted);
            }
            s.data.resize(size, 0);
            s
        })
        .collect()
}

/// Bitwise majority of equal-length copies; ties keep the first copy's
/// bit. Returns the vote and the number of bit positions that differ.
pub fn vote_bits(copies: &[&RawData]) -> (Vec<u8>, u32) {
    let Some(first) = copies.first() else {
        return (Vec::new(), 0);
    };
    let n = copies.len();
    let mut out = first.bytes.clone();
    let mut weak = 0u32;
    for (i, o) in out.iter_mut().enumerate() {
        let mut v = 0u8;
        for bit in 0..8 {
            let m = 1u8 << bit;
            let ones = copies.iter().filter(|c| c.bytes[i] & m != 0).count();
            if ones != 0 && ones != n {
                weak += 1;
            }
            let set = if ones * 2 == n {
                first.bytes[i] & m != 0
            } else {
                ones * 2 > n
            };
            if set {
                v |= m;
            }
        }
        *o = v;
    }
    (out, weak)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crc;

    fn field(payload: &[u8]) -> Vec<u8> {
        let mut b = payload.to_vec();
        b.extend_from_slice(&crc::mfm_field(0xFB, payload).to_be_bytes());
        b
    }

    fn raw(bytes: Vec<u8>, rev: usize) -> RawSector {
        let crc_ok = mfm::verify(0xFB, &bytes);
        RawSector {
            encoding: Encoding::IbmMfm,
            cyl: 0,
            head: 0,
            sector: 1,
            size_code: 0,
            id_ok: true,
            data: Some(RawData {
                bytes,
                mark: 0xFB,
                deleted: false,
                crc_ok,
                rev,
            }),
            cell_pos: rev * 1000,
            rev,
        }
    }

    #[test]
    fn first_good_and_vote() {
        let p: Vec<u8> = (0..128u8).collect();
        let good = field(&p);
        let mut bad1 = good.clone();
        bad1[5] ^= 0x10;
        let mut bad2 = good.clone();
        bad2[70] ^= 0x01;
        // A good copy in revolution 2 wins.
        let s = merge(&[raw(bad1.clone(), 0), raw(good.clone(), 2)]);
        assert_eq!(s[0].status, SectorStatus::Good);
        assert_eq!(s[0].rev, Some(2));
        assert_eq!(s[0].data, p);
        // Three bad copies with different errors vote to the right data.
        let s = merge(&[
            raw(bad1.clone(), 0),
            raw(bad2.clone(), 1),
            raw(good.clone(), 2),
        ]);
        assert_eq!(s[0].status, SectorStatus::Good);
        let mut bad3 = good.clone();
        bad3[100] ^= 0x80;
        let s = merge(&[raw(bad1.clone(), 0), raw(bad2.clone(), 1), raw(bad3, 2)]);
        assert_eq!(s[0].status, SectorStatus::Voted);
        assert_eq!(s[0].data, p);
        assert_eq!(s[0].weak_bits, 3);
        // Two copies that differ cannot be voted: weak.
        let s = merge(&[raw(bad1.clone(), 0), raw(bad2, 1)]);
        assert_eq!(s[0].status, SectorStatus::Weak);
        // Identical bad copies: bad.
        let s = merge(&[raw(bad1.clone(), 0), raw(bad1, 1)]);
        assert_eq!(s[0].status, SectorStatus::Bad);
        assert_eq!(s[0].weak_bits, 0);
    }
}
