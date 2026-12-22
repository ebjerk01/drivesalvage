// SPDX-License-Identifier: GPL-3.0-or-later
//! UDF / ECMA-167 primitives: descriptor tags, CRC, character sets, timestamps.
//!
//! # Provenance
//!
//! Written from ECMA-167 3rd edition (June 1997) and OSTA UDF 2.60 (March 2005):
//! - ECMA-167 3/7.2 descriptor tag: field positions, tag checksum (3/7.2.3, sum of
//!   bytes 0-3 and 5-15 modulo 256), descriptor CRC (3/7.2.6: CRC-ITU-T,
//!   polynomial x^16 + x^12 + x^5 + 1, initial value 0, over the bytes after the
//!   tag; its worked example "70 6A 77" gives 3299 hex), tag location (3/7.2.8);
//! - ECMA-167 3/7.2.1 and 4/7.2.1 tag identifier values;
//! - ECMA-167 1/7.2.12 and UDF 2.1.1 / 2.1.3 (OSTA CS0, compression IDs 8 and 16;
//!   UDF 2.60 2.1.1 adds 254 and 255), 1/7.2.12 dstring (length in the last byte);
//! - ECMA-167 1/7.3 timestamp, 1/7.4 regid; UDF 2.1.5 domain identifier suffix
//!   (UDF revision as a 16-bit BCD-like value, e.g. 0x0250).
//!
//! No UDF implementation's source code was read.

use crate::bytes::{le16, slice, u8_at};

/// Primary Volume Descriptor (3/10.1).
pub(crate) const TAG_PVD: u16 = 1;
/// Anchor Volume Descriptor Pointer (3/10.2).
pub(crate) const TAG_AVDP: u16 = 2;
/// Volume Descriptor Pointer (3/10.3).
pub(crate) const TAG_VDP: u16 = 3;
/// Partition Descriptor (3/10.5).
pub(crate) const TAG_PD: u16 = 5;
/// Logical Volume Descriptor (3/10.6).
pub(crate) const TAG_LVD: u16 = 6;
/// Terminating Descriptor (3/10.9).
pub(crate) const TAG_TD: u16 = 8;
/// File Set Descriptor (4/14.1).
pub(crate) const TAG_FSD: u16 = 256;
/// File Identifier Descriptor (4/14.4).
pub(crate) const TAG_FID: u16 = 257;
/// Allocation Extent Descriptor (4/14.5).
pub(crate) const TAG_AED: u16 = 258;
/// Indirect Entry (4/14.7).
pub(crate) const TAG_IE: u16 = 259;
/// File Entry (4/14.9).
pub(crate) const TAG_FE: u16 = 261;
/// Extended File Entry (4/14.17).
pub(crate) const TAG_EFE: u16 = 266;

/// CRC-ITU-T as ECMA-167 3/7.2.6 specifies it.
pub(crate) fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0;
    for &b in data {
        crc ^= u16::from(b) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// The tag checksum of a 16-byte tag (3/7.2.3).
pub(crate) fn tag_checksum(t: &[u8]) -> u8 {
    t.iter()
        .take(16)
        .enumerate()
        .filter(|(i, _)| *i != 4)
        .fold(0u8, |a, (_, &b)| a.wrapping_add(b))
}

/// A verified descriptor tag (3/7.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Tag {
    pub id: u16,
    pub location: u32,
}

/// Why a tag was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TagError {
    /// Blank or a different descriptor: not what was looked for.
    Absent(u16),
    /// Tag checksum, CRC or CRC length is wrong: the descriptor is damaged.
    Corrupt(String),
}

impl std::fmt::Display for TagError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TagError::Absent(id) => write!(f, "no expected descriptor here (tag identifier {id})"),
            TagError::Corrupt(m) => f.write_str(m),
        }
    }
}

/// Check the tag at the start of `d` without the CRC: checksum and identifier.
pub(crate) fn check_tag_header(d: &[u8], want: &[u16]) -> Result<Tag, TagError> {
    let t = slice(d, 0, 16).ok_or_else(|| TagError::Corrupt("descriptor truncated".into()))?;
    let id = u16::from_le_bytes([t[0], t[1]]);
    if t.iter().all(|&b| b == 0) {
        return Err(TagError::Absent(0));
    }
    if tag_checksum(t) != t[4] {
        return Err(if want.contains(&id) {
            TagError::Corrupt(format!("descriptor (tag {id}) has a bad tag checksum"))
        } else {
            TagError::Absent(id)
        });
    }
    if !want.contains(&id) {
        return Err(TagError::Absent(id));
    }
    Ok(Tag {
        id,
        location: u32::from_le_bytes([t[12], t[13], t[14], t[15]]),
    })
}

/// Check the tag at the start of `d`: checksum, identifier in `want`, and the CRC
/// over the CRC length that follows the tag.
pub(crate) fn check_tag(d: &[u8], want: &[u16]) -> Result<Tag, TagError> {
    let tag = check_tag_header(d, want)?;
    let id = tag.id;
    let crc = u16::from_le_bytes([d[8], d[9]]);
    let crc_len = usize::from(u16::from_le_bytes([d[10], d[11]]));
    let body = slice(d, 16, crc_len).ok_or_else(|| {
        TagError::Corrupt(format!(
            "descriptor (tag {id}) CRC length {crc_len} runs past the descriptor"
        ))
    })?;
    if crc16(body) != crc {
        return Err(TagError::Corrupt(format!(
            "descriptor (tag {id}) fails its CRC"
        )));
    }
    Ok(tag)
}

/// Decode OSTA CS0 compressed Unicode (UDF 2.1.1): the first byte is the
/// compression ID.
pub(crate) fn cs0(b: &[u8]) -> Result<String, String> {
    let Some((&id, rest)) = b.split_first() else {
        return Ok(String::new());
    };
    match id {
        8 | 254 => Ok(rest.iter().map(|&c| char::from(c)).collect()),
        16 | 255 => Ok(char::decode_utf16(
            rest.as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_be_bytes([c[0], c[1]])),
        )
        .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()),
        other => Err(format!("unknown compression ID {other}")),
    }
}

/// A dstring field (1/7.2.12): CS0 bytes, used length in the last byte.
pub(crate) fn dstring(field: &[u8]) -> Option<String> {
    let (&n, body) = field.split_last()?;
    let n = usize::from(n).min(body.len());
    if n == 0 {
        return None;
    }
    let s = cs0(&body[..n]).ok()?;
    let s = s.trim_end_matches(['\0', ' ']).to_string();
    (!s.is_empty()).then_some(s)
}

/// The identifier of a regid (1/7.4), without trailing NULs.
pub(crate) fn regid_ident(r: &[u8]) -> String {
    let id = slice(r, 1, 23).unwrap_or(&[]);
    String::from_utf8_lossy(id)
        .trim_end_matches(['\0', ' '])
        .to_string()
}

/// A timestamp (1/7.3) as ISO 8601, `None` when blank or out of range.
pub(crate) fn timestamp(t: &[u8]) -> Option<String> {
    let tt = le16(t, 0)?;
    let year = le16(t, 2)? as i16;
    let (mo, d, h, mi, s) = (
        u8_at(t, 4)?,
        u8_at(t, 5)?,
        u8_at(t, 6)?,
        u8_at(t, 7)?,
        u8_at(t, 8)?,
    );
    if year <= 0 || !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 {
        return None;
    }
    // Type 1 (local time): the low 12 bits are a signed offset in minutes;
    // -2047 means "not specified".
    let raw = i32::from(tt & 0x0FFF);
    let off = if raw >= 0x800 { raw - 0x1000 } else { raw };
    let zone = if tt >> 12 == 1 && off != -2047 {
        crate::susp::tz(off)
    } else {
        String::new()
    };
    Some(format!(
        "{year:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{:02}{zone}",
        s.min(60)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_matches_ecma167_example() {
        // ECMA-167 3/7.2.6: "the CRC of the three bytes #70 #6A #77 is #3299".
        assert_eq!(crc16(&[0x70, 0x6A, 0x77]), 0x3299);
        assert_eq!(crc16(&[]), 0);
    }

    #[test]
    fn tags() {
        let mut d = vec![0u8; 64];
        d[0] = 2; // AVDP
        d[2] = 2;
        d[12] = 0x00;
        d[13] = 0x01; // location 256
        d[16..20].copy_from_slice(&[1, 2, 3, 4]);
        d[10] = 48;
        let c = crc16(&d[16..64]);
        d[8..10].copy_from_slice(&c.to_le_bytes());
        d[4] = tag_checksum(&d);
        let t = check_tag(&d, &[TAG_AVDP]).unwrap();
        assert_eq!(t.location, 256);
        assert_eq!(check_tag(&d, &[TAG_PVD]), Err(TagError::Absent(2)));
        d[17] ^= 1;
        assert!(matches!(
            check_tag(&d, &[TAG_AVDP]),
            Err(TagError::Corrupt(_))
        ));
        d[17] ^= 1;
        d[10] = 49; // CRC length past the end
        d[4] = tag_checksum(&d);
        assert!(matches!(
            check_tag(&d, &[TAG_AVDP]),
            Err(TagError::Corrupt(_))
        ));
        d[0] = 9;
        assert!(matches!(
            check_tag(&d, &[TAG_AVDP]),
            Err(TagError::Absent(_))
        ));
        assert_eq!(check_tag(&[0; 64], &[TAG_AVDP]), Err(TagError::Absent(0)));
        assert!(check_tag(&[1; 8], &[TAG_AVDP]).is_err());
    }

    #[test]
    fn cs0_and_dstrings() {
        assert_eq!(cs0(b"\x08caf\xe9").unwrap(), "café");
        assert_eq!(cs0(b"\x10\x00A\x04\x10").unwrap(), "AА");
        assert_eq!(cs0(b"\x10\x00A\x04").unwrap(), "A");
        assert!(cs0(b"\x07abc").is_err());
        assert_eq!(cs0(b"").unwrap(), "");
        let mut f = [0u8; 32];
        f[..5].copy_from_slice(b"\x08DISC");
        f[31] = 5;
        assert_eq!(dstring(&f).as_deref(), Some("DISC"));
        f[31] = 200;
        assert_eq!(dstring(&f).as_deref(), Some("DISC"));
        assert_eq!(dstring(&[0u8; 32]), None);
        assert_eq!(dstring(&[]), None);
    }

    #[test]
    fn timestamps() {
        let mut t = [0u8; 12];
        t[0..2].copy_from_slice(&(0x1000u16 | 60).to_le_bytes());
        t[2..4].copy_from_slice(&2009i16.to_le_bytes());
        t[4..9].copy_from_slice(&[7, 14, 9, 30, 5]);
        assert_eq!(timestamp(&t).as_deref(), Some("2009-07-14T09:30:05+01:00"));
        t[0..2].copy_from_slice(&(0x1000u16 | 0xFC4).to_le_bytes()); // -60
        assert_eq!(timestamp(&t).as_deref(), Some("2009-07-14T09:30:05-01:00"));
        t[4] = 13;
        assert_eq!(timestamp(&t), None);
        assert_eq!(timestamp(&[0; 12]), None);
        assert_eq!(timestamp(&[1, 2]), None);
    }
}
