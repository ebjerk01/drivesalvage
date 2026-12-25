// SPDX-License-Identifier: GPL-3.0-or-later
//! The archive's trees (log-structured: an in-header "mem" part plus up to
//! ten on-disk trees per superblock).
//!
//! Superblock ("L-SB", from the tibreader notes, checked on every tree of our
//! samples): byte 4 version, byte 5 slot count; `0x10` key length, `0x14` value
//! length (both 0: variable-size cells); from `0x18` ten 32-byte slots
//! `{u64 root byte offset, u64 bytes, u32 items, u32, u64}` (root all ones:
//! empty); `0x158` mem encoding (low 7 bits 0 raw, 1 chained LZ4; `0x80`
//! encrypted), `0x15A` u16 mem cell count, `0x15C` u32 stored length, `0x160`
//! u32 decoded length (ours), payload from `0x178`.
//!
//! Tree pages (body offsets): `0x00` "LEAF" or "LDIR", `0x05` encoding, `0x06`
//! u16 cell count, `0x08` decoded and `0x0C` stored length, cells from `0x34`.
//! A directory cell is a key and the u64 byte offset of the child; its key is
//! the largest key in the child (ours). Leaf cells come in groups of up to 24
//! behind a 4-byte header: the count, then a bitmap of live cells whose bit
//! `k` is in byte `3 - k/8` (ours: a deleted cell has no value). Variable
//! cells are `[leb128 key length][leb128 value length][key][value]`.
//!
//! Encrypted payloads (`0x80`) are a 16-byte IV and AES-CBC ciphertext with
//! PKCS#7 padding (ours, on the mem trees of our encrypted samples; tree pages
//! are assumed to use the same layout).
//!
//! Provenance: the tibreader note `Format-Tibx.md` and the acronis-tib-reader write-up `FORMAT_TIBX.md` (prose and tables only), checked on our own samples, as detailed above.

use std::collections::HashSet;

use super::crypt::Crypt;
use super::store::{PageError, Store, BODY, T_DIR, T_LEAF};
use crate::lz4;
use crate::util::be;

/// Deepest tree followed.
const MAX_DEPTH: usize = 16;
/// Most pages one tree read visits.
const MAX_PAGES: usize = 4_000_000;
/// Largest decoded cell area accepted (a page holds 4 KiB; LZ4 expands).
const MAX_DECODED: usize = 1 << 20;

/// A superblock.
#[derive(Debug, Clone, Default)]
pub struct Superblock {
    /// Key bytes (0: variable).
    pub klen: usize,
    /// Value bytes.
    pub vlen: usize,
    /// On-disk tree roots (byte offsets), in slot order.
    pub roots: Vec<u64>,
    /// Mem part encoding byte.
    pub mem_enc: u8,
    /// Mem cell count.
    pub mem_count: usize,
    /// Mem decoded length.
    pub mem_decoded: usize,
    /// Mem payload as stored.
    pub mem: Vec<u8>,
}

impl Superblock {
    /// Parse a superblock (a header directory slot).
    pub fn parse(v: &[u8]) -> Result<Superblock, String> {
        if v.len() < 0x178 || &v[0..4] != b"L-SB" {
            return Err("not a tree superblock".into());
        }
        let klen = be(v, 0x10, 4).unwrap_or(0) as usize;
        let vlen = be(v, 0x14, 4).unwrap_or(0) as usize;
        let mut roots = Vec::new();
        for k in 0..10 {
            let o = 0x18 + 32 * k;
            let (Some(root), Some(bytes)) = (be(v, o, 8), be(v, o + 8, 8)) else {
                break;
            };
            if root != u64::MAX && bytes != 0 {
                roots.push(root);
            }
        }
        let mem_enc = v[0x158];
        let mem_count = be(v, 0x15A, 2).unwrap_or(0) as usize;
        let stored = be(v, 0x15C, 4).unwrap_or(0) as usize;
        let mem_decoded = be(v, 0x160, 4).unwrap_or(0) as usize;
        let mem = if mem_count == 0 {
            Vec::new()
        } else {
            v.get(0x178..0x178 + stored)
                .ok_or("tree superblock: mem part runs past the header")?
                .to_vec()
        };
        Ok(Superblock {
            klen,
            vlen,
            roots,
            mem_enc,
            mem_count,
            mem_decoded,
            mem,
        })
    }

    /// Whether any part is encrypted (mem flag; pages are checked as read).
    pub fn mem_encrypted(&self) -> bool {
        self.mem_count > 0 && self.mem_enc & 0x80 != 0
    }
}

/// A key range whose cells could not be read: from just after `after` (or
/// the start) up to and including `upto` (or the end).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lost {
    /// Last key known before the range.
    pub after: Option<Vec<u8>>,
    /// Last key of the range.
    pub upto: Option<Vec<u8>>,
    /// Why.
    pub why: String,
}

/// Every cell of one tree source, and what could not be read.
#[derive(Debug, Clone, Default)]
pub struct Cells {
    /// `(key, value)`; `None` for a deleted cell.
    pub cells: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    /// Damage.
    pub lost: Vec<Lost>,
}

/// Decode a cell area as stored (`enc`: encoding byte) to `declared` bytes.
pub fn decode_area(
    stored: &[u8],
    enc: u8,
    declared: usize,
    crypt: Option<&Crypt>,
) -> Result<Vec<u8>, String> {
    if declared > MAX_DECODED * 64 {
        return Err(format!("cell area of {declared} bytes is implausible"));
    }
    let plain;
    let data: &[u8] = if enc & 0x80 != 0 {
        let c = crypt.ok_or("encrypted tree and no key")?;
        plain = c.decrypt_cbc_padded(stored)?;
        &plain
    } else {
        stored
    };
    match enc & 0x7F {
        0 => {
            if data.len() < declared {
                return Err("raw cell area shorter than declared".into());
            }
            Ok(data[..declared].to_vec())
        }
        1 => lz4::decode_chained(data, declared),
        e => Err(format!("unknown tree encoding {e:#x}")),
    }
}

fn leb(b: &[u8], i: &mut usize) -> Result<usize, String> {
    let mut r: u64 = 0;
    for s in 0..10 {
        let x = *b.get(*i).ok_or("cell runs past the area")?;
        *i += 1;
        r |= u64::from(x & 0x7F) << (7 * s);
        if x < 0x80 {
            return usize::try_from(r).map_err(|_| "cell length overflow".to_string());
        }
    }
    Err("bad cell length".into())
}

fn take<'a>(b: &'a [u8], i: &mut usize, n: usize) -> Result<&'a [u8], String> {
    let end = i.checked_add(n).ok_or("cell overflow")?;
    let s = b.get(*i..end).ok_or("cell runs past the area")?;
    *i = end;
    Ok(s)
}

/// Cells as `(key, value)`; `None` for a deleted cell.
pub type CellList = Vec<(Vec<u8>, Option<Vec<u8>>)>;

/// Leaf cells (`klen` 0: variable).
pub fn leaf_cells(d: &[u8], count: usize, klen: usize, vlen: usize) -> Result<CellList, String> {
    leaf_cells_used(d, count, klen, vlen).map(|x| x.0)
}

/// [`leaf_cells`] and the bytes of `d` they took.
type LeafCells = (CellList, usize);

fn leaf_cells_used(d: &[u8], count: usize, klen: usize, vlen: usize) -> Result<LeafCells, String> {
    let mut out = Vec::with_capacity(count.min(4096));
    let mut i = 0usize;
    while out.len() < count {
        let h = take(d, &mut i, 4)?;
        let n = usize::from(h[0]);
        if n == 0 || n > 24 {
            return Err(format!("leaf group of {n} cells"));
        }
        let bitmap = u32::from(h[3]) | (u32::from(h[2]) << 8) | (u32::from(h[1]) << 16);
        for k in 0..n {
            let live = bitmap >> k & 1 != 0;
            if klen == 0 {
                let kl = leb(d, &mut i)?;
                let vl = leb(d, &mut i)?;
                let key = take(d, &mut i, kl)?.to_vec();
                let val = take(d, &mut i, vl)?.to_vec();
                out.push((key, live.then_some(val)));
            } else {
                let key = take(d, &mut i, klen)?.to_vec();
                let val = if live {
                    Some(take(d, &mut i, vlen)?.to_vec())
                } else {
                    None
                };
                out.push((key, val));
            }
            if out.len() == count {
                break;
            }
        }
    }
    Ok((out, i))
}

/// A live cell.
pub type Cell = (Vec<u8>, Vec<u8>);

/// Whether `k` is inside one of the `lost` key ranges.
pub fn in_lost(lost: &[Lost], k: &[u8]) -> bool {
    lost.iter().any(|l| {
        l.after.as_deref().is_none_or(|a| k > a) && l.upto.as_deref().is_none_or(|u| k <= u)
    })
}

/// The fallback when a tree walk lost pages: read every page of the
/// archive, keep the tree leaves whose cell area parses as exactly `count`
/// fixed `klen`/`vlen` cells with no byte left over (on our samples this
/// tells the data map, chunk map and slice leaves apart), and return their
/// live cells that fall in `lost` and whose key is not in `known` (every
/// key, live or deleted, the walk did read). Leaves of superseded trees may
/// be among them: callers only use what they can check.
///
/// Also returns whether the scan saw every leaf: false when a file is
/// missing or a page that might have been a leaf was unreadable.
pub fn scan_leaves(
    store: &Store,
    klen: usize,
    vlen: usize,
    crypt: Option<&Crypt>,
    lost: &[Lost],
    known: &HashSet<Vec<u8>>,
) -> (Vec<Cell>, bool) {
    let mut found: std::collections::BTreeMap<Vec<u8>, Vec<u8>> = Default::default();
    if klen == 0 || lost.is_empty() {
        return (Vec::new(), true);
    }
    let mut complete = store
        .parts
        .iter()
        .all(|p| p.present && p.bytes.is_multiple_of(super::store::PAGE as u64));
    let mut p = vec![0u8; super::store::PAGE];
    for g in 0..store.end_page() {
        match store.page_into(g, &mut p) {
            Ok(()) => {}
            // A damaged page whose envelope still names another page type.
            Err(PageError::Checksum) if p[0] == 0x41 && p[1] != T_LEAF => continue,
            Err(_) => {
                complete = false;
                continue;
            }
        }
        if p[1] != T_LEAF || &p[8..12] != b"LEAF" {
            continue;
        }
        let body = &p[8..];
        let enc = body[5];
        let count = be(body, 6, 2).unwrap_or(0) as usize;
        let declared = be(body, 8, 4).unwrap_or(0) as usize;
        let stored = be(body, 0xC, 4).unwrap_or(0) as usize;
        let Some(area) = body.get(0x34..0x34 + stored) else {
            continue;
        };
        let Ok(d) = decode_area(area, enc, declared.min(MAX_DECODED), crypt) else {
            continue;
        };
        let Ok((cells, used)) = leaf_cells_used(&d, count, klen, vlen) else {
            continue;
        };
        if used != d.len() || cells.len() != count {
            continue;
        }
        for (k, v) in cells {
            if let Some(v) = v {
                if !known.contains(&k) && in_lost(lost, &k) {
                    found.entry(k).or_insert(v);
                }
            }
        }
    }
    (found.into_iter().collect(), complete)
}

/// Directory cells: `(largest key of the child, child byte offset)`.
pub fn dir_cells(d: &[u8], count: usize, klen: usize) -> Result<Vec<(Vec<u8>, u64)>, String> {
    let mut out = Vec::with_capacity(count.min(4096));
    let mut i = 0usize;
    for _ in 0..count {
        let kl = if klen == 0 { leb(d, &mut i)? } else { klen };
        let key = take(d, &mut i, kl)?.to_vec();
        let child = be(take(d, &mut i, 8)?, 0, 8).unwrap_or(0);
        out.push((key, child));
    }
    Ok(out)
}

/// A tree page: (is directory, cell count, decoded cell area).
fn read_tree_page(
    store: &Store,
    byte_off: u64,
    crypt: Option<&Crypt>,
) -> Result<(bool, usize, Vec<u8>), String> {
    if !byte_off.is_multiple_of(super::store::PAGE as u64) {
        return Err(format!("tree page offset {byte_off} is not page aligned"));
    }
    let g = byte_off / super::store::PAGE as u64;
    let p = store
        .page(g)
        .map_err(|e: PageError| format!("tree page {g}: {e}"))?;
    let body = &p[8..];
    let is_dir = match (p[1], &body[0..4]) {
        (T_LEAF, b"LEAF") => false,
        (T_DIR, b"LDIR") => true,
        _ => return Err(format!("page {g} is not a tree page")),
    };
    let enc = body[5];
    let count = be(body, 6, 2).unwrap_or(0) as usize;
    let declared = be(body, 8, 4).unwrap_or(0) as usize;
    let stored = be(body, 0xC, 4).unwrap_or(0) as usize;
    let area = body
        .get(0x34..0x34 + stored)
        .filter(|_| stored <= BODY - 0x34)
        .ok_or_else(|| format!("tree page {g}: cell area of {stored} bytes does not fit"))?;
    let d = decode_area(area, enc, declared.min(MAX_DECODED), crypt)
        .map_err(|e| format!("tree page {g}: {e}"))?;
    Ok((is_dir, count, d))
}

/// Read every cell of every source of `sb`: the mem part first, then the
/// on-disk trees in slot order. Damaged pages become [`Lost`] ranges.
pub fn read_all(store: &Store, sb: &Superblock, crypt: Option<&Crypt>) -> Vec<Cells> {
    let mut out = Vec::new();
    if sb.mem_count > 0 {
        let mut c = Cells::default();
        match decode_area(&sb.mem, sb.mem_enc, sb.mem_decoded, crypt)
            .and_then(|d| leaf_cells(&d, sb.mem_count, sb.klen, sb.vlen))
        {
            Ok(cells) => c.cells = cells,
            Err(e) => c.lost.push(Lost {
                after: None,
                upto: None,
                why: format!("in-header part: {e}"),
            }),
        }
        out.push(c);
    }
    for &root in &sb.roots {
        let mut c = Cells::default();
        let mut seen = HashSet::new();
        walk(store, root, sb, crypt, 0, None, None, &mut seen, &mut c);
        out.push(c);
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn walk(
    store: &Store,
    off: u64,
    sb: &Superblock,
    crypt: Option<&Crypt>,
    depth: usize,
    after: Option<&[u8]>,
    upto: Option<&[u8]>,
    seen: &mut HashSet<u64>,
    c: &mut Cells,
) {
    let lost = |c: &mut Cells, why: String| {
        c.lost.push(Lost {
            after: after.map(<[u8]>::to_vec),
            upto: upto.map(<[u8]>::to_vec),
            why,
        })
    };
    if depth > MAX_DEPTH || seen.len() >= MAX_PAGES || !seen.insert(off) {
        lost(c, format!("tree page at byte {off}: loop or too deep"));
        return;
    }
    let (is_dir, count, d) = match read_tree_page(store, off, crypt) {
        Ok(x) => x,
        Err(e) => return lost(c, e),
    };
    if is_dir {
        let kids = match dir_cells(&d, count, sb.klen) {
            Ok(k) => k,
            Err(e) => return lost(c, format!("tree page at byte {off}: {e}")),
        };
        let mut prev: Option<Vec<u8>> = after.map(<[u8]>::to_vec);
        for (key, child) in kids {
            walk(
                store,
                child,
                sb,
                crypt,
                depth + 1,
                prev.as_deref(),
                Some(&key),
                seen,
                c,
            );
            prev = Some(key);
        }
    } else {
        match leaf_cells(&d, count, sb.klen, sb.vlen) {
            Ok(cells) => c.cells.extend(cells),
            Err(e) => lost(c, format!("tree page at byte {off}: {e}")),
        }
    }
}

/// Merge the sources newest first: the first occurrence of a key wins, a
/// deleted cell hides older ones. Returns live cells sorted by key.
pub fn merge(sources: &[Cells]) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut seen: std::collections::HashMap<&[u8], Option<&[u8]>> =
        std::collections::HashMap::new();
    for s in sources {
        for (k, v) in &s.cells {
            seen.entry(k.as_slice()).or_insert(v.as_deref());
        }
    }
    let mut out: Vec<(Vec<u8>, Vec<u8>)> = seen
        .into_iter()
        .filter_map(|(k, v)| v.map(|v| (k.to_vec(), v.to_vec())))
        .collect();
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_and_variable_leaves() {
        // Two fixed cells (key 2, value 3), the first deleted.
        let d = [2u8, 0, 0, 0b10, 0, 1, 0, 2, 7, 7, 7];
        let c = leaf_cells(&d, 2, 2, 3).unwrap();
        assert_eq!(
            c,
            vec![(vec![0, 1], None), (vec![0, 2], Some(vec![7, 7, 7]))]
        );
        let v = [1u8, 0, 0, 1, 2, 1, b'a', b'b', 9];
        let c = leaf_cells(&v, 1, 0, 0).unwrap();
        assert_eq!(c, vec![(b"ab".to_vec(), Some(vec![9]))]);
        assert!(leaf_cells(&v[..5], 1, 0, 0).is_err());
        assert!(leaf_cells(&[0, 0, 0, 0], 1, 2, 3).is_err());
    }

    #[test]
    fn merge_newest_wins_and_deletes_hide() {
        let new = Cells {
            cells: vec![(vec![1], Some(vec![10])), (vec![2], None)],
            lost: vec![],
        };
        let old = Cells {
            cells: vec![
                (vec![1], Some(vec![1])),
                (vec![2], Some(vec![2])),
                (vec![3], Some(vec![3])),
            ],
            lost: vec![],
        };
        assert_eq!(
            merge(&[new, old]),
            vec![(vec![1], vec![10]), (vec![3], vec![3])]
        );
    }

    #[test]
    fn superblock_rejects_garbage() {
        assert!(Superblock::parse(&[0u8; 10]).is_err());
        let mut v = vec![0u8; 0x178];
        v[0..4].copy_from_slice(b"L-SB");
        v[0x15B] = 1; // one mem cell
        v[0x15F] = 50; // 50 stored bytes: past the slot
        assert!(Superblock::parse(&v).is_err());
    }
}
