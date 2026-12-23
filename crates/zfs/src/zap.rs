// SPDX-License-Identifier: GPL-3.0-or-later
//! ZAP objects (name/value maps): micro ZAPs and fat ZAPs.
//!
//! Provenance: the "ZFS On-Disk Specification" (2006) chapter 5: block
//! types (micro 2^63+3, header 2^63+1, leaf 2^63), the micro ZAP entry
//! (64-bit value, collision differentiator, 50-byte name, 64 bytes per
//! entry after a 64-byte header), the fat ZAP header (magic 0x2F52AB2AB),
//! leaf blocks (header with magic 0x2AB1EAF, a hash table of 2-byte chunk
//! numbers, then 24-byte chunks: entry chunks (type 252) and array chunks
//! (type 251, 21 data bytes and a next index)), and integer values stored
//! in arrays most significant byte first. All leaf blocks are read in
//! block order rather than through the hash, so a damaged pointer table
//! loses nothing.

use serde::Serialize;

use crate::dmu::{u64at, Dnode};
use crate::pool::{BlockError, Pool};

const ZBT_LEAF: u64 = 1 << 63;
const ZBT_HEADER: u64 = (1 << 63) + 1;
const ZBT_MICRO: u64 = (1 << 63) + 3;
const LEAF_MAGIC: u32 = 0x2ab1eaf;
const CHUNK: usize = 24;

/// One entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ZapEntry {
    /// The name (lossy UTF-8).
    pub name: String,
    /// The name's bytes.
    #[serde(skip)]
    pub name_bytes: Vec<u8>,
    /// Bytes per integer of the value.
    pub intlen: u8,
    /// The value as integers.
    pub ints: Vec<u64>,
    /// The value's bytes (for 1-byte values).
    #[serde(skip)]
    pub raw: Vec<u8>,
}

/// A ZAP read.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Zap {
    /// Micro ZAP.
    pub micro: bool,
    /// Entries in block order.
    pub entries: Vec<ZapEntry>,
    /// Leaf blocks that could not be read (their names are lost).
    pub lost: Vec<String>,
}

impl Zap {
    /// First integer of the entry `name`.
    pub fn get_u64(&self, name: &str) -> Option<u64> {
        self.entries
            .iter()
            .find(|e| e.name == name)
            .and_then(|e| e.ints.first().copied())
    }
    /// The entry `name`.
    pub fn get(&self, name: &str) -> Option<&ZapEntry> {
        self.entries.iter().find(|e| e.name == name)
    }
}

fn trim_nul(b: &[u8]) -> &[u8] {
    let n = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    &b[..n]
}

/// Decode a micro ZAP block.
pub fn parse_micro(b: &[u8], le: bool) -> Vec<ZapEntry> {
    let mut out = Vec::new();
    for e in b.as_chunks::<64>().0.iter().skip(1) {
        let name = trim_nul(&e[14..64]);
        if name.is_empty() {
            continue;
        }
        let v = u64at(e, 0, le);
        out.push(ZapEntry {
            name: String::from_utf8_lossy(name).into_owned(),
            name_bytes: name.to_vec(),
            intlen: 8,
            ints: vec![v],
            raw: Vec::new(),
        });
    }
    out
}

/// Bytes of a chunk array starting at chunk `first`, `len` bytes.
fn read_array(chunks: &[u8], nchunks: usize, first: u16, len: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(len.min(1 << 16));
    let mut c = first as usize;
    let mut guard = 0;
    while out.len() < len {
        if c >= nchunks || guard > nchunks {
            return None;
        }
        guard += 1;
        let ch = &chunks[c * CHUNK..(c + 1) * CHUNK];
        if ch[0] != 251 {
            return None;
        }
        let take = (len - out.len()).min(21);
        out.extend_from_slice(&ch[1..1 + take]);
        c = u16::from_le_bytes([ch[22], ch[23]]) as usize;
        // The next index is in the block's byte order; little-endian pools
        // only produce little-endian here, big-endian ones are fixed below.
    }
    Some(out)
}

/// Decode a fat ZAP leaf block (`None` if it is not one).
pub fn parse_leaf(b: &[u8], le: bool) -> Option<Vec<ZapEntry>> {
    if u64at(b, 0, le) != ZBT_LEAF {
        return None;
    }
    // lh_magic is a 32-bit field at byte 24.
    let m: [u8; 4] = b.get(24..28)?.try_into().ok()?;
    let m = if le {
        u32::from_le_bytes(m)
    } else {
        u32::from_be_bytes(m)
    };
    if m != LEAF_MAGIC {
        return None;
    }
    let bs = b.len();
    let hash_entries = bs / 32;
    let start = 48 + hash_entries * 2;
    let nchunks = (bs - hash_entries * 2) / CHUNK - 2;
    let chunks = b.get(start..start + nchunks * CHUNK)?;
    let rd16 = |s: &[u8]| {
        if le {
            u16::from_le_bytes([s[0], s[1]])
        } else {
            u16::from_be_bytes([s[0], s[1]])
        }
    };
    let mut chunks_fixed: Vec<u8>;
    let chunks = if le {
        chunks
    } else {
        // Normalise the next-chunk indices to little-endian for read_array.
        chunks_fixed = chunks.to_vec();
        for c in chunks_fixed.as_chunks_mut::<CHUNK>().0 {
            if c[0] == 251 {
                c.swap(22, 23);
            }
        }
        &chunks_fixed[..]
    };
    let mut out = Vec::new();
    for i in 0..nchunks {
        let ch = &chunks[i * CHUNK..(i + 1) * CHUNK];
        if ch[0] != 252 {
            continue;
        }
        let intlen = ch[1];
        let name_chunk = rd16(&ch[4..6]);
        let name_n = rd16(&ch[6..8]) as usize;
        let val_chunk = rd16(&ch[8..10]);
        let val_n = rd16(&ch[10..12]) as usize;
        if !matches!(intlen, 1 | 2 | 4 | 8) || name_n == 0 {
            continue;
        }
        let Some(name) = read_array(chunks, nchunks, name_chunk, name_n) else {
            continue;
        };
        let Some(val) = read_array(chunks, nchunks, val_chunk, val_n * intlen as usize) else {
            continue;
        };
        let ints = val
            .chunks_exact(intlen as usize)
            .map(|c| c.iter().fold(0u64, |a, &x| a << 8 | u64::from(x)))
            .collect();
        let name = trim_nul(&name).to_vec();
        out.push(ZapEntry {
            name: String::from_utf8_lossy(&name).into_owned(),
            name_bytes: name,
            intlen,
            ints,
            raw: if intlen == 1 { val } else { Vec::new() },
        });
    }
    Some(out)
}

impl Pool {
    /// Read the ZAP object `dn`.
    pub fn zap(&mut self, dn: &Dnode) -> Result<Zap, BlockError> {
        let b0 = self.read_block(dn, 0, true)?;
        let le = self.block_ptr(dn, 0)?.map_or(dn.le, |bp| bp.le);
        match u64at(&b0, 0, le) {
            ZBT_MICRO => Ok(Zap {
                micro: true,
                entries: parse_micro(&b0, le),
                lost: Vec::new(),
            }),
            ZBT_HEADER => {
                let mut z = Zap::default();
                let last = dn.maxblkid.min(1 << 20);
                for blk in 1..=last {
                    let bp = match self.block_ptr(dn, blk) {
                        Ok(Some(bp)) => bp,
                        Ok(None) => continue,
                        Err(e) => {
                            z.lost.push(format!("block {blk}: {e}"));
                            continue;
                        }
                    };
                    match self.read_bp_cached(&bp, false) {
                        Ok(b) => {
                            if let Some(es) = parse_leaf(&b, bp.le) {
                                z.entries.extend(es);
                            }
                        }
                        Err(e) => z.lost.push(format!("block {blk}: {e}")),
                    }
                }
                Ok(z)
            }
            t => Err(BlockError::Invalid(format!(
                "not a ZAP (block type {t:#x})"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn micro_entries() {
        let mut b = vec![0u8; 512];
        b[..8].copy_from_slice(&ZBT_MICRO.to_le_bytes());
        b[64..72].copy_from_slice(&42u64.to_le_bytes());
        b[64 + 14..64 + 18].copy_from_slice(b"ROOT");
        let e = parse_micro(&b, true);
        assert_eq!(e.len(), 1);
        assert_eq!((e[0].name.as_str(), e[0].ints[0]), ("ROOT", 42));
    }

    #[test]
    fn leaf_entries_and_garbage() {
        let bs = 4096;
        let mut b = vec![0u8; bs];
        b[..8].copy_from_slice(&ZBT_LEAF.to_le_bytes());
        b[24..28].copy_from_slice(&LEAF_MAGIC.to_le_bytes());
        let start = 48 + bs / 32 * 2;
        // Entry in chunk 0, name in chunk 1, value in chunk 2.
        let c0 = start;
        b[c0] = 252;
        b[c0 + 1] = 8;
        b[c0 + 4..c0 + 6].copy_from_slice(&1u16.to_le_bytes());
        b[c0 + 6..c0 + 8].copy_from_slice(&5u16.to_le_bytes());
        b[c0 + 8..c0 + 10].copy_from_slice(&2u16.to_le_bytes());
        b[c0 + 10..c0 + 12].copy_from_slice(&1u16.to_le_bytes());
        let c1 = start + CHUNK;
        b[c1] = 251;
        b[c1 + 1..c1 + 6].copy_from_slice(b"file\0");
        b[c1 + 22..c1 + 24].copy_from_slice(&0xffffu16.to_le_bytes());
        let c2 = start + 2 * CHUNK;
        b[c2] = 251;
        b[c2 + 1..c2 + 9].copy_from_slice(&(0x8000_0000_0000_0007u64).to_be_bytes());
        let e = parse_leaf(&b, true).unwrap();
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].name, "file");
        assert_eq!(e[0].ints, vec![0x8000_0000_0000_0007]);
        // Fuzz: never panics.
        let mut seed = 3u64;
        for _ in 0..2000 {
            let mut m = b.clone();
            for _ in 0..8 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                let p = (seed >> 33) as usize % (start + 4 * CHUNK);
                m[p] = (seed >> 13) as u8;
            }
            let _ = parse_leaf(&m, true);
            let _ = parse_micro(&m, true);
        }
    }
}
