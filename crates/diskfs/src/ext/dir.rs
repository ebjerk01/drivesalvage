// SPDX-License-Identifier: GPL-3.0-or-later
//! ext2/3/4 directory blocks: the linear entry list (which also covers the
//! leaf blocks of hashed `dir_index` directories), the checksum tail, and the
//! entries a deletion left behind in the slack of the entry before them.
//!
//! Provenance: written from the Linux kernel documentation "ext4 Data
//! Structures and Algorithms" (docs.kernel.org/filesystems/ext4/), page
//! "Directory Entries" (linear directories, `ext4_dir_entry_2`, file types,
//! the 0xDE checksum tail, hash tree root and interior node layout). That a
//! deletion only lengthens the previous entry's `rec_len`, leaving the old
//! entry's bytes in place, follows from that page's description of `rec_len`
//! and is the basis of the well-known directory-slack technique (B. Carrier,
//! *File System Forensic Analysis*, Addison-Wesley 2005, ch. 14-15); it was
//! confirmed by deleting files with `debugfs -w -R rm` and the kernel on our
//! own images. No file system implementation was read.

use super::util::le16;
use super::util::le32;

/// One directory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Dirent {
    pub ino: u32,
    pub name: Vec<u8>,
    /// `file_type` (0 without the filetype feature).
    pub ftype: u8,
}

/// What one directory block holds.
#[derive(Debug, Default)]
pub(crate) struct DirBlock {
    /// Entries in use (including `.` and `..`).
    pub live: Vec<Dirent>,
    /// Entries recovered from slack space (deleted).
    pub deleted: Vec<Dirent>,
    /// Why parsing stopped early, if it did.
    pub corrupt: Option<String>,
    /// The stored checksum from the 0xDE tail, and the length it covers.
    pub tail: Option<(u32, usize)>,
}

/// Parsing options.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DirOpts {
    pub filetype: bool,
    pub inodes_count: u32,
    pub block_size: u64,
    /// Look for deleted entries in slack space.
    pub slack: bool,
    /// This block is the root of a hash tree: the slack after `..` holds the
    /// index, not old entries.
    pub dx_root: bool,
}

fn rec_len(b: &[u8], o: usize, bs: u64) -> usize {
    let r = le16(b, o + 4) as usize;
    // With 64 KiB blocks a length of 65536 does not fit in 16 bits; the
    // Directory Entries page encodes it as 0 (or 65535).
    if bs >= 65536 && (r == 0 || r == 65535) {
        65536
    } else {
        r
    }
}

/// Parse a directory block (or the entry area of inline data).
pub(crate) fn parse(b: &[u8], o: DirOpts) -> DirBlock {
    let mut out = DirBlock::default();
    let len = b.len();
    let mut off = 0usize;
    let mut first = true;
    while off + 8 <= len {
        let ino = le32(b, off);
        let rl = rec_len(b, off, o.block_size);
        let (nl, ft) = if o.filetype {
            (b[off + 6] as usize, b[off + 7])
        } else {
            (le16(b, off + 6) as usize, 0)
        };
        if ino == 0 && rl == 12 && nl == 0 && ft == 0xDE && off + 12 == len {
            out.tail = Some((le32(b, off + 8), off));
            break;
        }
        if rl < 8 || !rl.is_multiple_of(4) || off + rl > len || (ino != 0 && 8 + nl > rl) {
            out.corrupt = Some(format!(
                "bad entry at byte {off} (rec_len {rl}, name_len {nl})"
            ));
            break;
        }
        if ino != 0 && ino <= o.inodes_count && nl > 0 {
            out.live.push(Dirent {
                ino,
                name: b[off + 8..off + 8 + nl].to_vec(),
                ftype: ft,
            });
        }
        // An interior hash-tree node is one empty entry spanning the block,
        // followed by index data: no old entries there.
        let dx_node = first && ino == 0 && nl == 0 && rl == len;
        let is_dotdot = nl == 2 && b.get(off + 8..off + 10) == Some(b"..");
        let skip = dx_node || (o.dx_root && is_dotdot);
        if o.slack && !skip {
            let used = if ino == 0 {
                0
            } else {
                (8 + nl).div_ceil(4) * 4
            };
            scan_slack(b, off + used, off + rl, o, &mut out.deleted);
        }
        first = false;
        off += rl;
    }
    out
}

/// Old entries in `b[from..to]`: each must look like an entry that fits
/// (name length within the slack, a 4-aligned record length, an inode number
/// in range, a known file type, a name without `/` or NUL).
fn scan_slack(b: &[u8], from: usize, to: usize, o: DirOpts, out: &mut Vec<Dirent>) {
    let mut p = from.div_ceil(4) * 4;
    while p + 12 <= to {
        let ino = le32(b, p);
        let rl = le16(b, p + 4) as usize;
        let (nl, ft) = if o.filetype {
            (b[p + 6] as usize, b[p + 7])
        } else {
            (le16(b, p + 6) as usize, 0)
        };
        let ok = ino != 0
            && ino <= o.inodes_count
            && nl > 0
            && p + 8 + nl <= to
            && rl >= 8 + nl
            && rl.is_multiple_of(4)
            && (!o.filetype || (1..=7).contains(&ft))
            && !b[p + 8..p + 8 + nl].iter().any(|&c| c == 0 || c == b'/')
            && &b[p + 8..p + 8 + nl] != b"."
            && &b[p + 8..p + 8 + nl] != b"..";
        if ok {
            out.push(Dirent {
                ino,
                name: b[p + 8..p + 8 + nl].to_vec(),
                ftype: ft,
            });
            p += (8 + nl).div_ceil(4) * 4;
        } else {
            p += 4;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ent(b: &mut Vec<u8>, ino: u32, rl: u16, name: &[u8], ft: u8) {
        let at = b.len();
        b.extend_from_slice(&ino.to_le_bytes());
        b.extend_from_slice(&rl.to_le_bytes());
        b.push(name.len() as u8);
        b.push(ft);
        b.extend_from_slice(name);
        b.resize(at + rl as usize, 0);
    }

    fn opts() -> DirOpts {
        DirOpts {
            filetype: true,
            inodes_count: 100,
            block_size: 1024,
            slack: true,
            dx_root: false,
        }
    }

    #[test]
    fn live_and_deleted() {
        let mut b = Vec::new();
        ent(&mut b, 2, 12, b".", 2);
        ent(&mut b, 2, 12, b"..", 2);
        // "a.txt" swallowed the deleted "gone.jpg" that followed it.
        let at = b.len();
        ent(&mut b, 12, 16 + 16, b"a.txt", 1);
        let mut g = Vec::new();
        ent(&mut g, 13, 16, b"gone.jpg", 1);
        b[at + 16..at + 32].copy_from_slice(&g);
        let rest = 1024 - b.len();
        ent(&mut b, 14, rest as u16, b"z", 2);
        let d = parse(&b, opts());
        assert!(d.corrupt.is_none());
        let names: Vec<_> = d.live.iter().map(|e| e.name.clone()).collect();
        assert_eq!(
            names,
            vec![
                b".".to_vec(),
                b"..".to_vec(),
                b"a.txt".to_vec(),
                b"z".to_vec()
            ]
        );
        assert_eq!(
            d.deleted,
            vec![Dirent {
                ino: 13,
                name: b"gone.jpg".to_vec(),
                ftype: 1
            }]
        );
    }

    #[test]
    fn garbage_does_not_panic() {
        let mut seed = 0x1234_5678u32;
        for _ in 0..2000 {
            let mut b = vec![0u8; 1024];
            for x in b.iter_mut() {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                *x = (seed >> 16) as u8;
            }
            let _ = parse(&b, opts());
            let _ = parse(&b[..37], opts());
        }
    }
}
