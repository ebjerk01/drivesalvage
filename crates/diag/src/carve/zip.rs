// SPDX-License-Identifier: GPL-3.0-or-later
//! ZIP reading from PKWARE's APPNOTE.TXT 6.3: the end of central directory
//! record (4.3.16), ZIP64 records (4.3.14, 4.3.15, 4.5.3), central directory
//! headers (4.3.12) and local file headers (4.3.7). Methods 0 (stored) and 8
//! (deflate) are read; others and encrypted members are reported and skipped.
//! Prepended data (self-extracting archives) is handled by computing the
//! archive start from the central directory's position.
//!
//! Provenance: original code from the public APPNOTE.

use super::{crc32, le16, le32, le64, Budget, Member, Opened};

const EOCD: &[u8] = b"PK\x05\x06";
const CDH: u32 = 0x0201_4b50;
const LFH: u32 = 0x0403_4b50;

struct Eocd {
    pos: usize,
    end: usize,
    entries: u64,
    cd_size: u64,
    cd_offset: u64,
}

/// Finds the last valid end-of-central-directory record.
fn find_eocd(data: &[u8]) -> Option<Eocd> {
    if data.len() < 22 {
        return None;
    }
    let lo = data.len().saturating_sub(22 + 0xffff);
    let mut i = data.len() - 22;
    loop {
        if &data[i..i + 4] == EOCD {
            let comment = usize::from(le16(data, i + 20)?);
            if i + 22 + comment <= data.len() {
                let mut e = Eocd {
                    pos: i,
                    end: i + 22 + comment,
                    entries: u64::from(le16(data, i + 10)?),
                    cd_size: u64::from(le32(data, i + 12)?),
                    cd_offset: u64::from(le32(data, i + 16)?),
                };
                // ZIP64 locator right before the EOCD.
                if i >= 20 && le32(data, i - 20) == Some(0x0706_4b50) {
                    let rec = le64(data, i - 12)?;
                    // The record offset is relative to the archive start; try
                    // it as-is and, for prepended data, just before the locator.
                    let at = usize::try_from(rec)
                        .ok()
                        .filter(|&r| le32(data, r) == Some(0x0606_4b50))
                        .or_else(|| {
                            let r = i.checked_sub(20 + 56)?;
                            (le32(data, r) == Some(0x0606_4b50)).then_some(r)
                        });
                    if let Some(r) = at {
                        e.entries = le64(data, r + 32)?;
                        e.cd_size = le64(data, r + 40)?;
                        e.cd_offset = le64(data, r + 48)?;
                        // The central directory ends where the ZIP64 record starts.
                        e.pos = r;
                    }
                }
                return Some(e);
            }
        }
        if i == lo {
            return None;
        }
        i -= 1;
    }
}

/// The span (start, end) of a ZIP archive inside `data`, if there is one.
pub(crate) fn embedded_span(data: &[u8]) -> Option<(usize, usize)> {
    let e = find_eocd(data)?;
    let cd_start = e.pos.checked_sub(usize::try_from(e.cd_size).ok()?)?;
    let start = cd_start.checked_sub(usize::try_from(e.cd_offset).ok()?)?;
    (le32(data, start) == Some(LFH) && le32(data, cd_start) == Some(CDH)).then_some((start, e.end))
}

pub(crate) fn open(data: &[u8], budget: &mut Budget) -> Opened {
    let mut o = Opened::default();
    let Some(e) = find_eocd(data) else {
        o.warnings
            .push("no end of central directory record: truncated or not a ZIP".into());
        return o;
    };
    let Some(cd_start) = usize::try_from(e.cd_size)
        .ok()
        .and_then(|s| e.pos.checked_sub(s))
    else {
        o.warnings
            .push("central directory size is larger than the archive".into());
        return o;
    };
    // Prepended data shifts every offset by `base`.
    let base = cd_start.saturating_sub(usize::try_from(e.cd_offset).unwrap_or(usize::MAX));
    let mut p = cd_start;
    let entries = e.entries.min(65_536 * 4);
    for _ in 0..entries {
        if le32(data, p) != Some(CDH) {
            o.warnings.push(format!(
                "central directory entry at {p:#x} is damaged; stopping"
            ));
            break;
        }
        let (
            Some(flags),
            Some(method),
            Some(crc),
            Some(csize),
            Some(usize_),
            Some(nlen),
            Some(xlen),
            Some(clen),
            Some(loff),
        ) = (
            le16(data, p + 8),
            le16(data, p + 10),
            le32(data, p + 16),
            le32(data, p + 20),
            le32(data, p + 24),
            le16(data, p + 28),
            le16(data, p + 30),
            le16(data, p + 32),
            le32(data, p + 42),
        )
        else {
            o.warnings.push("truncated central directory".into());
            break;
        };
        let name_at = p + 46;
        let Some(name_b) = data.get(name_at..name_at + usize::from(nlen)) else {
            o.warnings.push("truncated central directory name".into());
            break;
        };
        let name = String::from_utf8_lossy(name_b).into_owned();
        let (mut csize, mut usize_, mut loff) =
            (u64::from(csize), u64::from(usize_), u64::from(loff));
        // ZIP64 extended information extra field (header 0001h).
        if let Some(extra) =
            data.get(name_at + usize::from(nlen)..name_at + usize::from(nlen) + usize::from(xlen))
        {
            let mut q = 0usize;
            while q + 4 <= extra.len() {
                let id = le16(extra, q).unwrap_or(0);
                let len = usize::from(le16(extra, q + 2).unwrap_or(0));
                if id == 1 {
                    let mut r = q + 4;
                    for field in [&mut usize_, &mut csize, &mut loff] {
                        if *field == 0xffff_ffff {
                            if let Some(v) = le64(extra, r) {
                                *field = v;
                                r += 8;
                            }
                        }
                    }
                }
                q += 4 + len;
            }
        }
        p = name_at + usize::from(nlen) + usize::from(xlen) + usize::from(clen);
        if name.ends_with('/') {
            continue;
        }
        if flags & 1 != 0 {
            o.warnings.push(format!("{name}: encrypted; skipped"));
            continue;
        }
        // Local header: its own name and extra lengths decide where data starts.
        let Some(lh) = usize::try_from(loff).ok().and_then(|l| l.checked_add(base)) else {
            o.warnings.push(format!("{name}: bad local header offset"));
            continue;
        };
        let (Some(LFH), Some(ln), Some(lx)) =
            (le32(data, lh), le16(data, lh + 26), le16(data, lh + 28))
        else {
            o.warnings
                .push(format!("{name}: local header missing at {lh:#x}"));
            continue;
        };
        let start = lh + 30 + usize::from(ln) + usize::from(lx);
        let Some(raw) = usize::try_from(csize)
            .ok()
            .and_then(|c| data.get(start..start.checked_add(c)?))
        else {
            o.warnings
                .push(format!("{name}: data runs past the end of the archive"));
            continue;
        };
        if let Err(e) = budget.take(usize_) {
            o.warnings.push(format!("{name}: {e}; skipped"));
            continue;
        }
        let out = match method {
            0 => raw.to_vec(),
            8 => match miniz_oxide::inflate::decompress_to_vec_with_limit(
                raw,
                usize::try_from(usize_).unwrap_or(0),
            ) {
                Ok(v) => v,
                Err(err) => {
                    o.warnings.push(format!(
                        "{name}: deflate data is damaged ({:?}); skipped",
                        err.status
                    ));
                    continue;
                }
            },
            m => {
                o.warnings.push(format!(
                    "{name}: compression method {m} is not supported; skipped"
                ));
                continue;
            }
        };
        if out.len() as u64 != usize_ {
            o.warnings.push(format!(
                "{name}: unpacked to {} bytes, the directory says {usize_}",
                out.len()
            ));
        }
        if crc32(&out) != crc {
            o.warnings.push(format!(
                "{name}: CRC-32 mismatch (damaged member); hashed as found"
            ));
        }
        o.members.push(Member { name, data: out });
    }
    o
}
