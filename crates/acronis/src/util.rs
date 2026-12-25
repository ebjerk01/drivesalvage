// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounds-checked byte readers and small helpers. Original code.
//!
//! Provenance: original code; CRC-32C (Castagnoli, polynomial 0x82F63B78) from RFC 3720 section 12.1 and its published check value.

/// Big-endian unsigned integer of `n` (1..=8) bytes at `at`; `None` past the end.
pub(crate) fn be(b: &[u8], at: usize, n: usize) -> Option<u64> {
    let s = b.get(at..at.checked_add(n)?)?;
    Some(s.iter().fold(0u64, |a, &x| (a << 8) | u64::from(x)))
}

/// Little-endian unsigned integer of `n` (1..=8) bytes at `at`.
pub(crate) fn le(b: &[u8], at: usize, n: usize) -> Option<u64> {
    let s = b.get(at..at.checked_add(n)?)?;
    Some(s.iter().rev().fold(0u64, |a, &x| (a << 8) | u64::from(x)))
}

/// CRC-32C (Castagnoli, reflected polynomial 0x82F63B78), RFC 3720 B.4.
pub(crate) fn crc32c(data: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[[u32; 256]; 8]> = std::sync::OnceLock::new();
    let t = TABLE.get_or_init(|| {
        let mut t = [[0u32; 256]; 8];
        for i in 0..256u32 {
            let mut c = i;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    (c >> 1) ^ 0x82F6_3B78
                } else {
                    c >> 1
                };
            }
            t[0][i as usize] = c;
        }
        for i in 0..256 {
            for k in 1..8 {
                let p = t[k - 1][i];
                t[k][i] = (p >> 8) ^ t[0][(p & 0xff) as usize];
            }
        }
        t
    });
    let mut c = !0u32;
    let (chunks, rest) = data.as_chunks::<8>();
    for ch in chunks {
        let lo = u32::from_le_bytes([ch[0], ch[1], ch[2], ch[3]]) ^ c;
        let hi = u32::from_le_bytes([ch[4], ch[5], ch[6], ch[7]]);
        c = t[7][(lo & 0xff) as usize]
            ^ t[6][((lo >> 8) & 0xff) as usize]
            ^ t[5][((lo >> 16) & 0xff) as usize]
            ^ t[4][(lo >> 24) as usize]
            ^ t[3][(hi & 0xff) as usize]
            ^ t[2][((hi >> 8) & 0xff) as usize]
            ^ t[1][((hi >> 16) & 0xff) as usize]
            ^ t[0][(hi >> 24) as usize];
    }
    for &x in rest {
        c = (c >> 8) ^ t[0][((c ^ u32::from(x)) & 0xff) as usize];
    }
    !c
}

/// Lowercase hex.
pub(crate) fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A GUID stored in its little-endian registry form.
pub(crate) fn guid_le(b: &[u8]) -> Option<String> {
    if b.len() != 16 {
        return None;
    }
    Some(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{}-{}",
        b[3],
        b[2],
        b[1],
        b[0],
        b[5],
        b[4],
        b[7],
        b[6],
        hex(&b[8..10]),
        hex(&b[10..16])
    ))
}

/// Milliseconds since 1970 as RFC 3339 UTC (`None` for 0 or absurd values).
pub(crate) fn ms_to_rfc3339(ms: u64) -> Option<String> {
    if ms == 0 || ms > 253_402_300_799_000 {
        return None;
    }
    let secs = ms / 1000;
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    Some(format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem / 60) % 60,
        rem % 60
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32c_check_value() {
        // RFC 3720 / iSCSI check value.
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(crc32c(&[0u8; 32]), 0x8A91_36AA);
        let long: Vec<u8> = (0..1000u32).map(|i| (i * 7) as u8).collect();
        let mut c = !0u32;
        for &x in &long {
            c ^= u32::from(x);
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    (c >> 1) ^ 0x82F6_3B78
                } else {
                    c >> 1
                };
            }
        }
        assert_eq!(crc32c(&long), !c);
    }

    #[test]
    fn readers_and_dates() {
        assert_eq!(be(&[1, 2, 3], 0, 3), Some(0x010203));
        assert_eq!(le(&[1, 2, 3], 0, 3), Some(0x030201));
        assert_eq!(be(&[1, 2], 1, 2), None);
        assert_eq!(be(&[1, 2], usize::MAX, 2), None);
        assert_eq!(
            ms_to_rfc3339(1_798_154_135_980).as_deref(),
            Some("2026-12-24T23:15:35Z")
        );
        assert_eq!(ms_to_rfc3339(0), None);
        assert_eq!(
            guid_le(&[
                0xe1, 0x8d, 0x40, 0xe4, 0xbd, 0xde, 0x3d, 0x4e, 0xb2, 0x19, 0xc3, 0x09, 0x13, 0xc8,
                0x2e, 0x1f
            ])
            .as_deref(),
            Some("e4408de1-debd-4e3d-b219-c30913c82e1f")
        );
    }
}
