// SPDX-License-Identifier: GPL-3.0-or-later
//! XFS directories: short form (in the inode), and the data blocks of block,
//! leaf, node and B+tree directories, plus names of removed entries still in
//! a data block's free space.
//!
//! Provenance: written from "XFS Algorithms & Data Structures", chapter
//! "Directories" (Short Form, Block, Leaf, Node and B+tree Directories).
//! Every directory format keeps its entries in data blocks below the
//! `XFS_DIR2_LEAF_OFFSET` (32 GiB) of the directory's file, so reading those
//! covers all of them. The fate of a removed entry (its first four bytes
//! become the free tag 0xffff and the free length; the rest of the inode
//! number and the name stay) was observed on directories changed by Linux
//! 7.0 and inspected with `xfs_db` as a black box.

use super::sb::{be16, be32, be64, crc_ok};

pub(crate) const DIR2_BLOCK_MAGIC: u32 = 0x5844_3242; // XD2B
pub(crate) const DIR3_BLOCK_MAGIC: u32 = 0x5844_4233; // XDB3
pub(crate) const DIR2_DATA_MAGIC: u32 = 0x5844_3244; // XD2D
pub(crate) const DIR3_DATA_MAGIC: u32 = 0x5844_4433; // XDD3
/// Byte offset in a directory's file where the leaf blocks start.
pub(crate) const LEAF_OFFSET: u64 = 32 << 30;

/// One directory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Dirent {
    pub ino: u64,
    pub name: Vec<u8>,
    pub ftype: Option<u8>,
}

/// A short-form directory: entries and the parent.
pub(crate) fn shortform(b: &[u8], ftype: bool) -> Result<(Vec<Dirent>, u64), String> {
    if b.len() < 6 {
        return Err("short-form directory too short".into());
    }
    let count = b[0] as usize;
    let i8 = b[1] as usize;
    let isz = if i8 > 0 { 8 } else { 4 };
    let rd = |o: usize| {
        if isz == 8 {
            be64(b, o)
        } else {
            be32(b, o) as u64
        }
    };
    let parent = rd(2);
    let mut o = 2 + isz;
    let mut v = Vec::new();
    for _ in 0..count.max(i8) {
        let Some(&n) = b.get(o) else { break };
        let n = n as usize;
        let name_at = o + 3;
        let after = name_at + n + usize::from(ftype);
        if n == 0 || after + isz > b.len() {
            return Err(format!(
                "short-form directory: entry at byte {o} runs past the end"
            ));
        }
        v.push(Dirent {
            ino: rd(after),
            name: b[name_at..name_at + n].to_vec(),
            ftype: ftype.then(|| b[name_at + n]),
        });
        o = after + isz;
    }
    Ok((v, parent))
}

/// What one directory data block holds.
#[derive(Debug, Default)]
pub(crate) struct Block {
    pub entries: Vec<Dirent>,
    /// Names in free space: (inode number low 32 bits, name).
    pub removed: Vec<(u64, Vec<u8>)>,
    pub crc_bad: bool,
}

fn plausible_name(n: &[u8]) -> bool {
    !n.is_empty() && n.iter().all(|&c| c != 0 && c != b'/') && n != b"." && n != b".."
}

/// Parse a directory data block (`XD2B`/`XDB3` block directory or
/// `XD2D`/`XDD3` data block). `v5` selects the header size.
pub(crate) fn data_block(b: &[u8], v5: bool, ftype: bool, removed: bool) -> Result<Block, String> {
    if b.len() < 512 {
        return Err("directory block too short".into());
    }
    let magic = be32(b, 0);
    let is_block = match magic {
        DIR2_BLOCK_MAGIC | DIR3_BLOCK_MAGIC => true,
        DIR2_DATA_MAGIC | DIR3_DATA_MAGIC => false,
        m => return Err(format!("not a directory data block (magic 0x{m:08x})")),
    };
    let mut out = Block::default();
    let hdr = if v5 { 64 } else { 16 };
    if v5 {
        out.crc_bad = !crc_ok(b, 4);
    }
    let mut end = b.len();
    if is_block {
        let count = be32(b, b.len().saturating_sub(8)) as usize;
        end = b.len().saturating_sub(8 + count.saturating_mul(8));
        if end < hdr {
            return Err("directory block tail is corrupt".into());
        }
    }
    let mut o = hdr;
    while o + 8 <= end {
        if be16(b, o) == 0xffff {
            let len = be16(b, o + 2) as usize;
            if len < 8 || !len.is_multiple_of(8) || o + len > end {
                return Err(format!("directory free space at byte {o} is corrupt"));
            }
            if removed {
                scan_free(b, o, o + len, ftype, &mut out.removed);
            }
            o += len;
            continue;
        }
        if o + 9 > end {
            return Err(format!("directory entry at byte {o} is corrupt"));
        }
        let n = b[o + 8] as usize;
        let size = (8 + 1 + n + usize::from(ftype) + 2).div_ceil(8) * 8;
        if n == 0 || o + size > end {
            return Err(format!("directory entry at byte {o} is corrupt"));
        }
        let name = b[o + 9..o + 9 + n].to_vec();
        if name != b"." && name != b".." {
            out.entries.push(Dirent {
                ino: be64(b, o),
                name,
                ftype: ftype.then(|| b[o + 9 + n]),
            });
        }
        o += size;
    }
    Ok(out)
}

/// Names of removed entries inside free space `[from, to)`: at each 8-byte
/// step, an entry whose name looks real and fits.
fn scan_free(b: &[u8], from: usize, to: usize, ftype: bool, out: &mut Vec<(u64, Vec<u8>)>) {
    let mut o = from;
    while o + 12 <= to {
        let n = b[o + 8] as usize;
        let size = (8 + 1 + n + usize::from(ftype) + 2).div_ceil(8) * 8;
        if n > 0 && o + size <= to {
            let name = &b[o + 9..o + 9 + n];
            let ino = be32(b, o + 4) as u64;
            if plausible_name(name) && ino != 0 && std::str::from_utf8(name).is_ok() {
                out.push((ino, name.to_vec()));
                o += size;
                continue;
            }
        }
        o += 8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortform_with_ftype() {
        // count 2, i8count 0, parent 128; "a" -> 131 (ftype 1), "bc" -> 132.
        let mut b = vec![2u8, 0, 0, 0, 0, 128];
        b.extend_from_slice(&[1, 0, 0x30, b'a', 1, 0, 0, 0, 131]);
        b.extend_from_slice(&[2, 0, 0x40, b'b', b'c', 2, 0, 0, 0, 132]);
        let (v, parent) = shortform(&b, true).unwrap();
        assert_eq!(parent, 128);
        assert_eq!(v.len(), 2);
        assert_eq!(v[1].name, b"bc");
        assert_eq!(v[1].ino, 132);
        assert_eq!(v[0].ftype, Some(1));
        assert!(shortform(&b[..10], true).is_err());
    }

    #[test]
    fn garbage_blocks() {
        for k in 0..500u32 {
            let mut b: Vec<u8> = (0..4096u32)
                .map(|i| (i.wrapping_mul(k * 31 + 7) >> 5) as u8)
                .collect();
            b[0..4].copy_from_slice(
                &[DIR3_BLOCK_MAGIC, DIR2_DATA_MAGIC][k as usize % 2].to_be_bytes(),
            );
            let _ = data_block(&b, k % 3 == 0, k % 2 == 0, true);
            let _ = shortform(&b[..(k as usize % 300)], k % 2 == 0);
        }
    }
}
