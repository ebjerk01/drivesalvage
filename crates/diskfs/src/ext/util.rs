// SPDX-License-Identifier: GPL-3.0-or-later
//! Small helpers for the ext2/3/4 reader: bounds-checked little/big-endian
//! fields, the two checksums ext4 uses, and timestamps.
//!
//! Provenance: original code. CRC-32C is the Castagnoli polynomial
//! (0x1EDC6F41, reflected 0x82F63B78) as defined in RFC 3720 B.4; ext4 feeds
//! it a running seed with no final inversion ("ext4 Data Structures and
//! Algorithms", Checksums, docs.kernel.org/filesystems/ext4/checksums.html;
//! the seeding convention was confirmed against images made by mke2fs 1.47.2).
//! CRC-16 is the ANSI/IBM polynomial (0x8005, reflected 0xA001) the same page
//! names for `gdt_csum` group descriptors. The calendar conversion is the
//! well-known days-from-civil inverse (H. Hinnant, "chrono-compatible
//! low-level date algorithms").

/// Little-endian `u16` at `o`, 0 when out of range.
pub(crate) fn le16(b: &[u8], o: usize) -> u16 {
    b.get(o..o + 2)
        .map_or(0, |s| u16::from_le_bytes([s[0], s[1]]))
}

/// Little-endian `u32` at `o`, 0 when out of range.
pub(crate) fn le32(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4)
        .map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// Big-endian `u32` at `o`, 0 when out of range.
pub(crate) fn be32(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4)
        .map_or(0, |s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

const fn crc32c_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0x82F6_3B78
            } else {
                c >> 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

static CRC32C: [u32; 256] = crc32c_table();

/// CRC-32C continued from `seed`, without the final inversion (ext4's
/// convention: the first seed is `!0`).
pub(crate) fn crc32c(seed: u32, data: &[u8]) -> u32 {
    let mut c = seed;
    for &b in data {
        c = CRC32C[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    c
}

/// CRC-16 (polynomial 0x8005, reflected) continued from `seed`.
pub(crate) fn crc16(seed: u16, data: &[u8]) -> u16 {
    let mut c = seed;
    for &b in data {
        c ^= b as u16;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xA001
            } else {
                c >> 1
            };
        }
    }
    c
}

/// Seconds since 1970 plus nanoseconds as ISO 8601 UTC.
pub(crate) fn iso_time(secs: i64, nsec: u32) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil(days);
    let base = format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    );
    if nsec == 0 || nsec >= 1_000_000_000 {
        format!("{base}Z")
    } else {
        format!("{base}.{nsec:09}Z")
    }
}

/// Days since 1970-01-01 to (year, month, day), proleptic Gregorian.
fn civil(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// An ext timestamp: the signed 32-bit seconds field, extended by the low two
/// bits of the `_extra` field (epoch bits) when present, whose upper 30 bits
/// are nanoseconds ("ext4 Data Structures and Algorithms", Inode Timestamps).
pub(crate) fn ext_time(secs: u32, extra: Option<u32>) -> (i64, u32) {
    let mut s = secs as i32 as i64;
    let mut ns = 0;
    if let Some(x) = extra {
        s += ((x & 3) as i64) << 32;
        ns = x >> 2;
    }
    (s, ns)
}

/// `name` as text: UTF-8 when it is, else lossy (the caller notes it).
pub(crate) fn name_text(name: &[u8]) -> (String, bool) {
    match std::str::from_utf8(name) {
        Ok(s) => (s.to_string(), true),
        Err(_) => (String::from_utf8_lossy(name).into_owned(), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32c_standard_check_value() {
        // RFC 3720 / the CRC catalogue: CRC-32C("123456789") = 0xE3069283
        // with initial !0 and final inversion.
        assert_eq!(!crc32c(!0, b"123456789"), 0xE306_9283);
    }

    #[test]
    fn crc16_check_value() {
        // CRC-16/MODBUS (poly 0x8005 reflected, init 0xFFFF): 0x4B37.
        assert_eq!(crc16(0xFFFF, b"123456789"), 0x4B37);
    }

    #[test]
    fn times() {
        assert_eq!(iso_time(0, 0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_time(951_782_400, 5), "2000-02-29T00:00:00.000000005Z");
        assert_eq!(iso_time(-1, 0), "1969-12-31T23:59:59Z");
        // 2038 overflow handled by the epoch bits.
        let (s, ns) = ext_time(0x8000_0000, Some(1 | (7 << 2)));
        assert_eq!((s, ns), (2_147_483_648, 7));
        assert_eq!(ext_time(0xFFFF_FFFF, None), (-1, 0));
    }
}
