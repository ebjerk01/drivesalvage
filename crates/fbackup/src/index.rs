// SPDX-License-Identifier: GPL-3.0-or-later
//! Index files: which pack holds each blob. Written after the packs they
//! list are safely on disk; named by the SHA-256 of their contents. Lost or
//! damaged index files can be rebuilt from the packs (`verify --repair`).
//! See docs/FBACKUP-FORMAT.md, "Index files".
//!
//! Provenance: original code; our own format.

use std::collections::{HashMap, HashSet};

use crate::format::{Le, KNOWN_FLAGS, VERSION};
use crate::pack::{Compression, Entry, Kind};
use crate::{Error, Id, Result};

pub const INDEX_MAGIC: &[u8; 8] = b"DSFBIDX\0";
const HEADER: usize = 24;
const ENTRY: usize = 84;
/// Index files larger than this are refused (hostile input).
pub const MAX_INDEX_FILE: u64 = 1 << 30;

/// Where a blob is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Loc {
    pub pack: Id,
    pub entry: Entry,
}

/// Encodes an index file; returns its bytes and id (the SHA-256 stored at
/// its end, which is also its file name).
pub fn encode(locs: &[Loc]) -> (Vec<u8>, Id) {
    let mut b = Vec::with_capacity(HEADER + locs.len() * ENTRY + 32);
    b.extend_from_slice(INDEX_MAGIC);
    b.extend_from_slice(&VERSION.to_le_bytes());
    b.extend_from_slice(&0u16.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&(locs.len() as u64).to_le_bytes());
    for l in locs {
        let e = &l.entry;
        b.extend_from_slice(&e.id.0);
        b.extend_from_slice(&l.pack.0);
        b.extend_from_slice(&e.offset.to_le_bytes());
        b.extend_from_slice(&e.stored_len.to_le_bytes());
        b.extend_from_slice(&e.raw_len.to_le_bytes());
        b.push(e.kind.code());
        b.push(e.comp.code());
        b.extend_from_slice(&0u16.to_le_bytes());
    }
    let id = Id::of(&b);
    b.extend_from_slice(&id.0);
    (b, id)
}

/// Decodes and checks an index file. `name`: the id its file name says.
pub fn decode(b: &[u8], name: Option<&Id>) -> Result<Vec<Loc>> {
    let bad = |m: &str| Error::Corrupt(format!("index file: {m}"));
    if b.len() < HEADER + 32 || b.len() as u64 > MAX_INDEX_FILE {
        return Err(bad("wrong size"));
    }
    let (body, tail) = b.split_at(b.len() - 32);
    let id = Id::of(body);
    if id.0 != tail {
        return Err(bad("checksum mismatch"));
    }
    if name.is_some_and(|n| *n != id) {
        return Err(bad("file name does not match its checksum"));
    }
    let mut r = Le::new(body);
    if r.take(8) != Some(INDEX_MAGIC.as_slice()) {
        return Err(bad("not an index file"));
    }
    let v = r.u16().unwrap_or(0);
    let flags = r.u16().unwrap_or(0);
    r.u32();
    if v != VERSION {
        return Err(Error::Unsupported(format!("index format version {v}")));
    }
    if flags & !KNOWN_FLAGS != 0 {
        return Err(Error::Unsupported(format!("index flags {flags:#06x}")));
    }
    let count = r.u64().ok_or_else(|| bad("header"))?;
    if count.checked_mul(ENTRY as u64) != Some((body.len() - HEADER) as u64) {
        return Err(bad("entry count does not match the size"));
    }
    let mut out = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let id = r.id().ok_or_else(|| bad("entry"))?;
        let pack = r.id().ok_or_else(|| bad("entry"))?;
        let offset = r.u64().ok_or_else(|| bad("entry"))?;
        let stored_len = r.u32().ok_or_else(|| bad("entry"))?;
        let raw_len = r.u32().ok_or_else(|| bad("entry"))?;
        let kind = r
            .u8()
            .and_then(Kind::from_code)
            .ok_or_else(|| bad("blob kind"))?;
        let comp = r
            .u8()
            .and_then(Compression::from_code)
            .ok_or_else(|| bad("compression"))?;
        r.u16();
        out.push(Loc {
            pack,
            entry: Entry {
                id,
                kind,
                comp,
                raw_len,
                stored_len,
                offset,
            },
        });
    }
    Ok(out)
}

/// All blobs of a repository, in memory.
#[derive(Debug, Clone, Default)]
pub struct Index {
    map: HashMap<Id, Vec<Loc>>,
}

impl Index {
    pub fn insert(&mut self, l: Loc) {
        let v = self.map.entry(l.entry.id).or_default();
        if !v
            .iter()
            .any(|x| x.pack == l.pack && x.entry.offset == l.entry.offset)
        {
            v.push(l);
        }
    }

    pub fn get(&self, id: &Id) -> &[Loc] {
        self.map.get(id).map_or(&[], Vec::as_slice)
    }

    pub fn contains(&self, id: &Id) -> bool {
        self.map.contains_key(id)
    }

    /// Number of distinct blobs.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Every pack the index names.
    pub fn packs(&self) -> HashSet<Id> {
        self.map
            .values()
            .flat_map(|v| v.iter().map(|l| l.pack))
            .collect()
    }

    /// Every location.
    pub fn locs(&self) -> impl Iterator<Item = &Loc> {
        self.map.values().flatten()
    }

    /// Forgets every location in `pack` (a pack found damaged or deleted).
    pub fn drop_pack(&mut self, pack: &Id) {
        self.map.retain(|_, v| {
            v.retain(|l| l.pack != *pack);
            !v.is_empty()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<Loc> {
        (0..5u8)
            .map(|i| Loc {
                pack: Id::of(&[i / 2]),
                entry: Entry {
                    id: Id::of(&[i, 9]),
                    kind: if i == 3 { Kind::Tree } else { Kind::Data },
                    comp: Compression::Lz4,
                    raw_len: 1000 + u32::from(i),
                    stored_len: 500,
                    offset: 16 + u64::from(i) * 600,
                },
            })
            .collect()
    }

    #[test]
    fn round_trip_and_damage() {
        let locs = sample();
        let (b, id) = encode(&locs);
        assert_eq!(decode(&b, Some(&id)).unwrap(), locs);
        assert!(decode(&b, Some(&Id::of(b"x"))).is_err());
        let mut idx = Index::default();
        for l in &locs {
            idx.insert(*l);
            idx.insert(*l);
        }
        assert_eq!(idx.len(), 5);
        assert_eq!(idx.packs().len(), 3);
        idx.drop_pack(&Id::of(&[0]));
        assert_eq!(idx.len(), 3);
        // Every single-bit flip and every truncation is refused.
        for i in 0..b.len() {
            let mut x = b.clone();
            x[i] ^= 0x10;
            assert!(decode(&x, None).is_err(), "flip at {i}");
        }
        for n in 0..b.len() {
            assert!(decode(&b[..n], None).is_err());
        }
        // A forged checksum over garbage still never panics.
        let mut seed = 5u64;
        for _ in 0..500 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let len = HEADER + (seed >> 40) as usize % 300;
            let mut body: Vec<u8> = (0..len).map(|k| (seed >> (k % 50)) as u8).collect();
            body[..8].copy_from_slice(INDEX_MAGIC);
            body[8] = 1;
            body[9] = 0;
            let id = Id::of(&body);
            body.extend_from_slice(&id.0);
            let _ = decode(&body, None);
        }
    }
}
