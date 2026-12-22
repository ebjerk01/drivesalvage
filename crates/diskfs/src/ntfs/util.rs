// SPDX-License-Identifier: GPL-3.0-or-later
//! Small helpers: bounds-checked little-endian reads, UTF-16 names, NTFS times.
//!
//! Provenance: original code. NTFS times count 100-nanosecond intervals since
//! 1601-01-01 00:00 UTC (Microsoft Learn, "FILETIME structure"); the civil
//! date conversion is the public-domain days-from-civil algorithm by Howard
//! Hinnant ("chrono-Compatible Low-Level Date Algorithms").

/// u16 at `o`.
pub fn le16(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        b.get(o..o.checked_add(2)?)?.try_into().ok()?,
    ))
}

/// u32 at `o`.
pub fn le32(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        b.get(o..o.checked_add(4)?)?.try_into().ok()?,
    ))
}

/// u64 at `o`.
pub fn le64(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        b.get(o..o.checked_add(8)?)?.try_into().ok()?,
    ))
}

/// `n` UTF-16LE code units at `o`, lossily decoded.
pub fn utf16(b: &[u8], o: usize, n: usize) -> Option<String> {
    let s = b.get(o..o.checked_add(n.checked_mul(2)?)?)?;
    let u: Vec<u16> = s
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    Some(String::from_utf16_lossy(&u))
}

/// An NTFS time (100 ns units since 1601-01-01 UTC) as ISO 8601 UTC.
pub fn filetime(t: u64) -> Option<String> {
    if t == 0 {
        return None;
    }
    // 1601-01-01 to 1970-01-01: 11644473600 seconds.
    let secs = (t / 10_000_000) as i64 - 11_644_473_600;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil(days);
    if !(1601..=9999).contains(&y) {
        return None;
    }
    Some(format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    ))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        // 2024-02-29T12:34:56Z = 1709210096 Unix seconds.
        let t = (1_709_210_096u64 + 11_644_473_600) * 10_000_000 + 1234;
        assert_eq!(filetime(t).unwrap(), "2024-02-29T12:34:56Z");
        assert_eq!(filetime(0), None);
        assert_eq!(filetime(1).unwrap(), "1601-01-01T00:00:00Z");
        assert_eq!(filetime(u64::MAX), None);
        assert_eq!(le16(&[1], 0), None);
        assert_eq!(le32(&[1, 0, 0, 0], usize::MAX), None);
        assert_eq!(utf16(&[0x41, 0, 0xE5, 0], 0, 2).unwrap(), "Aå");
    }
}
