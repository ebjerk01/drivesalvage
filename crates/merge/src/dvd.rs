// SPDX-License-Identifier: GPL-3.0-or-later
//! Raw (unscrambled) 2064-byte DVD data sectors: layout, check and synthesis.
//!
//! A Data Frame (ECMA-267 clause 16) is 12 bytes of header, 2048 bytes of main
//! data and a 4-byte EDC:
//!
//! | bytes | field |
//! |---|---|
//! | 0 | Sector Information (bit 0: layer number) |
//! | 1-3 | Sector Number (PSN), big-endian |
//! | 4-5 | IED: RS check bytes over ID, G(x) = (x + α^0)(x + α^1) in GF(2^8) mod x^8+x^4+x^3+x^2+1 |
//! | 6-11 | CPR_MAI (copyright management) |
//! | 12-2059 | Main Data |
//! | 2060-2063 | EDC: CRC over bytes 0-2059, g(x) = x^32 + x^31 + x^4 + 1, MSB first, no inversion |
//!
//! The data zone of a DVD-ROM starts at PSN 30000h, so on layer 0 (and on every
//! layer of a parallel-track disc) LBA = PSN - 30000h. [`DvdRawCheck`] accepts
//! a sector when the IED, the EDC and (unless disabled, or on layer 1 of an
//! opposite-track disc where the mapping differs) the address match. Single
//! sectors cannot be repaired: the PI/PO error correction spans the 16-sector
//! ECC block and is not in the 2064-byte sector.
//!
//! These are the sectors OmniDrive's READ DISC RAW returns for a DVD with
//! Descramble set (see `drivesalvage-transport::allow_ext`).
//!
//! Provenance: ECMA-267 (3rd edition, 2001) clause 16 (Data Frame, ID, IED,
//! EDC) and the PSN of the data zone (clause 27); written from the standard.

use crate::check::{CheckResult, RepairResult, SectorCheck};

/// Bytes of a raw DVD data sector.
pub const DVD_RAW_SECTOR: usize = 2064;
/// The first PSN of the data zone.
pub const DATA_ZONE_PSN: u32 = 0x03_0000;
/// Main data within a raw sector.
pub const MAIN_DATA: std::ops::Range<usize> = 12..2060;

/// GF(2^8) multiplication, primitive polynomial x^8 + x^4 + x^3 + x^2 + 1.
fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut r = 0u8;
    while b != 0 {
        if b & 1 != 0 {
            r ^= a;
        }
        let hi = a & 0x80 != 0;
        a <<= 1;
        if hi {
            a ^= 0x1d;
        }
        b >>= 1;
    }
    r
}

/// The two IED bytes for the 4 ID bytes: the remainder of I(x)·x² divided by
/// (x + 1)(x + α) = x² + (1 + α)x + α, α = 2.
pub fn ied(id: &[u8; 4]) -> [u8; 2] {
    // Long division of [id0, id1, id2, id3, 0, 0] by x^2 + g1 x + g0.
    let (g1, g0) = (3u8, 2u8);
    let mut r = [0u8; 2];
    for &b in id {
        let f = b ^ r[0];
        r[0] = r[1] ^ gf_mul(f, g1);
        r[1] = gf_mul(f, g0);
    }
    r
}

/// The EDC of the first 2060 bytes.
pub fn edc(data: &[u8]) -> u32 {
    let mut crc = 0u32;
    for &b in data {
        crc ^= u32::from(b) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x8000_0011
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// A valid layer-0 data sector for `lba` holding `user` (2048 bytes), CPR_MAI
/// zero. `lba` must be below 2^24 - 30000h.
pub fn build(lba: u32, user: &[u8; 2048]) -> [u8; DVD_RAW_SECTOR] {
    let mut s = [0u8; DVD_RAW_SECTOR];
    let psn = (lba + DATA_ZONE_PSN) & 0x00ff_ffff;
    s[1..4].copy_from_slice(&psn.to_be_bytes()[1..]);
    let id: [u8; 4] = s[0..4].try_into().expect("4 bytes");
    s[4..6].copy_from_slice(&ied(&id));
    s[MAIN_DATA].copy_from_slice(user);
    let e = edc(&s[..2060]);
    s[2060..].copy_from_slice(&e.to_be_bytes());
    s
}

/// What a raw sector says about itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DvdSectorInfo {
    pub layer: u8,
    pub psn: u32,
    pub ied_ok: bool,
    pub edc_ok: bool,
}

/// Decodes the header and checks IED and EDC. `None` unless 2064 bytes.
pub fn analyze(s: &[u8]) -> Option<DvdSectorInfo> {
    if s.len() != DVD_RAW_SECTOR {
        return None;
    }
    let id: [u8; 4] = s[0..4].try_into().ok()?;
    let stored = u32::from_be_bytes(s[2060..2064].try_into().ok()?);
    Some(DvdSectorInfo {
        layer: s[0] & 1,
        psn: u32::from_be_bytes([0, s[1], s[2], s[3]]),
        ied_ok: ied(&id) == [s[4], s[5]],
        edc_ok: edc(&s[..2060]) == stored,
    })
}

/// Checker for raw 2064-byte DVD sectors (see the module docs).
#[derive(Debug, Clone, Copy)]
pub struct DvdRawCheck {
    /// Require layer-0 sectors to carry PSN = LBA + 30000h.
    pub address_check: bool,
}

impl Default for DvdRawCheck {
    fn default() -> Self {
        DvdRawCheck {
            address_check: true,
        }
    }
}

impl SectorCheck for DvdRawCheck {
    fn check(&self, lba: i64, data: &[u8]) -> CheckResult {
        let Some(i) = analyze(data) else {
            return CheckResult::Unknown;
        };
        if !i.ied_ok || !i.edc_ok {
            return CheckResult::Invalid;
        }
        if self.address_check && i.layer == 0 && i64::from(i.psn) != lba + i64::from(DATA_ZONE_PSN)
        {
            return CheckResult::Invalid;
        }
        CheckResult::Valid
    }

    fn repair(&self, _lba: i64, _data: &mut [u8], _erasures: &[bool]) -> RepairResult {
        RepairResult::Unsupported
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge::{MergeConfig, Merger};
    use crate::sample::{ReadSample, SourceId};

    #[test]
    fn ied_is_a_codeword_of_the_generator() {
        // A codeword c(x) = I(x) x^2 + IED(x) has roots 1 and α (= 2).
        for id in [[0u8, 3, 0, 0], [1, 0x12, 0x34, 0x56], [0xff; 4]] {
            let p = ied(&id);
            let c = [id[0], id[1], id[2], id[3], p[0], p[1]];
            for root in [1u8, 2] {
                let mut acc = 0u8;
                for &b in &c {
                    acc = gf_mul(acc, root) ^ b;
                }
                assert_eq!(acc, 0, "{id:?} root {root}");
            }
        }
    }

    #[test]
    fn edc_matches_the_generator() {
        // Appending the EDC makes the whole frame divisible by g(x).
        let user = [0xa5u8; 2048];
        let s = build(1234, &user);
        assert_eq!(edc(&s), 0);
        assert_eq!(edc(&[]), 0);
        // One bit flip anywhere changes it.
        let mut t = s;
        t[700] ^= 0x10;
        assert_ne!(
            edc(&t[..2060]),
            u32::from_be_bytes(t[2060..].try_into().unwrap())
        );
    }

    #[test]
    fn check_accepts_valid_and_rejects_wrong() {
        let mut user = [0u8; 2048];
        for (i, b) in user.iter_mut().enumerate() {
            *b = (i * 31 % 251) as u8;
        }
        let s = build(77, &user);
        let i = analyze(&s).unwrap();
        assert_eq!(
            (i.psn, i.layer, i.ied_ok, i.edc_ok),
            (0x3004d, 0, true, true)
        );
        let c = DvdRawCheck::default();
        assert_eq!(c.check(77, &s), CheckResult::Valid);
        assert_eq!(c.check(78, &s), CheckResult::Invalid);
        assert_eq!(
            DvdRawCheck {
                address_check: false
            }
            .check(78, &s),
            CheckResult::Valid
        );
        let mut bad = s;
        bad[100] ^= 1;
        assert_eq!(c.check(77, &bad), CheckResult::Invalid);
        let mut bad_id = s;
        bad_id[2] ^= 1;
        assert_eq!(c.check(77, &bad_id), CheckResult::Invalid);
        assert_eq!(c.check(77, &s[..2048]), CheckResult::Unknown);
        // Two damaged reads that differ vote back to the sector.
        let m = Merger::new(DVD_RAW_SECTOR, c, MergeConfig::default());
        let src = SourceId::new("d", 0, "omni");
        let mut a = s;
        a[500] ^= 0xff;
        let mut b = s;
        b[900] ^= 0xff;
        let mut d = s;
        d[1500] ^= 0x0f;
        let r = m.merge_sector(
            77,
            &[
                ReadSample::data(77, 1, src.clone(), a.to_vec(), None),
                ReadSample::data(77, 2, src.clone(), b.to_vec(), None),
                ReadSample::data(77, 3, src, d.to_vec(), None),
            ],
        );
        assert!(r.status.is_recovered(), "{:?}", r.status);
        assert_eq!(r.data.as_deref(), Some(&s[..]));
    }

    #[test]
    fn hostile_input_never_panics() {
        let c = DvdRawCheck::default();
        let mut x = 1u64;
        for n in [0usize, 1, 12, 2063, 2064, 2065] {
            let mut v = vec![0u8; n];
            for b in &mut v {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                *b = x as u8;
            }
            let _ = c.check(i64::MIN, &v);
            let _ = c.check(i64::MAX, &v);
            let _ = analyze(&v);
        }
    }
}
