// SPDX-License-Identifier: GPL-3.0-or-later
//! Carving: search members for object set blocks that no uberblock points
//! at any more (older MOS copies, object sets of destroyed datasets).
//!
//! Provenance: original method over the structures of the "ZFS On-Disk
//! Specification" (2006): an object set block starts with its meta dnode
//! (type 10, three block pointers) and holds the object set type at byte
//! 704. Metadata blocks are stored LZ4-compressed in current pools (a
//! big-endian length word, then LZ4 data; observed with `zdb`), so each
//! sector is tried as plain and as LZ4. The block pointers inside a found
//! object set are ordinary DVAs, read through the pool's vdevs with their
//! checksums. Blocks compressed with other functions (lzjb, gzip, zstd
//! metadata) are not found by this scan, and on RAID-Z a block is only found
//! when it lies in one column (single-sector object sets, usual with
//! ashift 12).

use serde::Serialize;

use crate::blkptr::LABEL_START;
use crate::dmu::{self, ObjSet};
use crate::pool::Pool;

/// An object set found by the scan.
#[derive(Debug, Clone, Serialize)]
pub struct Found {
    /// Member index (as given on the command line, from 0).
    pub member: usize,
    /// Byte offset on the member.
    pub offset: u64,
    /// `--objset-at` / `--mos-at` value: `MEMBER:OFFSET`.
    pub at: String,
    /// `meta` (a MOS), `filesystem` or `volume`.
    pub kind: String,
    /// Stored compressed with LZ4.
    pub lz4: bool,
    /// Newest birth txg among its meta dnode's block pointers.
    pub txg: u64,
    /// The structures below it read (MOS: object directory; file system:
    /// master node and root folder).
    pub readable: bool,
    /// What was read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Try to decode an object set at the start of `b` (a sector or more).
pub fn try_objset(b: &[u8]) -> Option<(ObjSet, bool)> {
    let plain = |x: &[u8]| -> Option<ObjSet> {
        if x.len() < 1024 || x[0] != dmu::ot::DNODE || x[3] != 3 {
            return None;
        }
        let os = ObjSet::parse(x, true)?;
        (os.meta.sane() && (1..=3).contains(&os.os_type)).then_some(os)
    };
    if let Some(os) = plain(b) {
        return Some((os, false));
    }
    let n = u32::from_be_bytes(b.get(..4)?.try_into().ok()?) as usize;
    if !(16..=4092).contains(&n) || n + 4 > b.len() {
        return None;
    }
    let mut out = vec![0u8; 4096];
    let got = lz4_flex::block::decompress_into(&b[4..4 + n], &mut out).ok()?;
    if !matches!(got, 1024 | 2048 | 4096) {
        return None;
    }
    out.truncate(got);
    plain(&out).map(|os| (os, true))
}

/// Read an object set at `member:offset` (as reported by [`scan`]).
pub fn objset_at(pool: &mut Pool, member: usize, offset: u64) -> Result<ObjSet, String> {
    let src = pool
        .devs
        .members
        .get_mut(member)
        .and_then(Option::as_mut)
        .ok_or_else(|| format!("no member {member}"))?;
    let mut b = vec![0u8; 8192.min(src.len().saturating_sub(offset)) as usize];
    src.read_at(offset, &mut b)?;
    try_objset(&b)
        .map(|(os, _)| os)
        .ok_or_else(|| format!("no object set at {member}:{offset}"))
}

/// Parse `MEMBER:OFFSET` (offset decimal or 0x hex).
pub fn parse_at(s: &str) -> Result<(usize, u64), String> {
    let (m, o) = s.split_once(':').ok_or("expected MEMBER:OFFSET")?;
    let m = m.parse().map_err(|_| format!("bad member number '{m}'"))?;
    let o = match o.strip_prefix("0x") {
        Some(h) => u64::from_str_radix(h, 16),
        None => o.parse(),
    }
    .map_err(|_| format!("bad offset '{o}'"))?;
    Ok((m, o))
}

fn describe(pool: &mut Pool, os: &ObjSet) -> (bool, Option<String>) {
    match os.os_type {
        1 => match pool.dnode(os, 1).and_then(|d| pool.zap(&d)) {
            Ok(z) => match z.get_u64("root_dataset") {
                Some(_) => (
                    true,
                    Some(format!("object directory with {} entries", z.entries.len())),
                ),
                None => (false, Some("object directory without root_dataset".into())),
            },
            Err(e) => (false, Some(format!("object directory: {e}"))),
        },
        2 => match crate::zpl::Fs::open(pool, os.clone(), "(carved)") {
            Ok(fs) => match pool.dnode(&fs.os, fs.root).and_then(|d| pool.zap(&d)) {
                Ok(z) => (
                    true,
                    Some(format!("root folder with {} entries", z.entries.len())),
                ),
                Err(e) => (false, Some(format!("root folder: {e}"))),
            },
            Err(e) => (false, Some(e)),
        },
        _ => (true, None),
    }
}

/// Scan every member's allocatable space for object sets, in steps of
/// `step` bytes. `progress(done, total)` returning false cancels.
pub fn scan(
    pool: &mut Pool,
    step: u64,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<Vec<Found>, String> {
    let step = step.clamp(512, 1 << 20);
    const CHUNK: u64 = 4 << 20;
    let total: u64 = pool
        .devs
        .members
        .iter()
        .flatten()
        .map(|s| s.len().saturating_sub(LABEL_START))
        .sum();
    let mut done = 0u64;
    let mut raw: Vec<(usize, u64, ObjSet, bool)> = Vec::new();
    let n = pool.devs.members.len();
    for m in 0..n {
        let len = match pool.devs.members.get(m).and_then(Option::as_ref) {
            Some(s) => s.len(),
            None => continue,
        };
        let mut pos = LABEL_START;
        let mut buf = vec![0u8; (CHUNK + 8192) as usize];
        while pos < len {
            let want = (CHUNK + 8192).min(len - pos) as usize;
            let src = pool
                .devs
                .members
                .get_mut(m)
                .and_then(Option::as_mut)
                .ok_or("member vanished")?;
            if src.read_at(pos, &mut buf[..want]).is_err() {
                // Unreadable: try it in sector steps so the rest is still searched.
                for s in (0..CHUNK.min(len - pos)).step_by(step as usize) {
                    let mut sb = vec![0u8; 8192.min((len - pos - s) as usize)];
                    if src.read_at(pos + s, &mut sb).is_ok() {
                        if let Some((os, lz)) = try_objset(&sb) {
                            raw.push((m, pos + s, os, lz));
                        }
                    }
                }
            } else {
                let limit = CHUNK.min(len - pos) as usize;
                let mut off = 0usize;
                while off < limit {
                    if let Some((os, lz)) = try_objset(&buf[off..want]) {
                        raw.push((m, pos + off as u64, os, lz));
                    }
                    off += step as usize;
                }
            }
            done += CHUNK.min(len - pos);
            pos += CHUNK;
            if !progress(done, total) {
                return Err("cancelled".into());
            }
            if raw.len() > 100_000 {
                break;
            }
        }
    }
    // Distinct by the meta dnode's first block pointer (copies of the same
    // object set).
    let mut out: Vec<Found> = Vec::new();
    let mut keys: Vec<[u64; 4]> = Vec::new();
    for (m, off, os, lz) in raw {
        let key = os.meta.bps.first().map_or([0; 4], |b| b.checksum);
        if keys.contains(&key) {
            continue;
        }
        keys.push(key);
        let txg = os.meta.bps.iter().map(|b| b.birth).max().unwrap_or(0);
        let (readable, detail) = describe(pool, &os);
        out.push(Found {
            member: m,
            offset: off,
            at: format!("{m}:{off:#x}"),
            kind: dmu::os_type_name(os.os_type).into(),
            lz4: lz,
            txg,
            readable,
            detail,
        });
    }
    out.sort_by(|a, b| b.txg.cmp(&a.txg).then(a.kind.cmp(&b.kind)));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn garbage_is_not_an_objset() {
        let mut seed = 5u64;
        for _ in 0..2000 {
            let b: Vec<u8> = (0..4096)
                .map(|_| {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                    (seed >> 33) as u8
                })
                .collect();
            assert!(try_objset(&b).is_none());
        }
        assert!(try_objset(&[0u8; 4096]).is_none());
        assert_eq!(parse_at("1:0x400000").unwrap(), (1, 0x400000));
        assert!(parse_at("x").is_err());
    }
}
