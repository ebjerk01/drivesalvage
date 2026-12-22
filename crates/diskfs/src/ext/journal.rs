// SPDX-License-Identifier: GPL-3.0-or-later
//! The jbd2 journal of ext3/ext4: finding every copy of a file system block
//! the log still holds (for deleted-file recovery), and replaying committed
//! transactions in memory when the volume was not cleanly unmounted.
//!
//! Provenance: written from the Linux kernel documentation "ext4 Data
//! Structures and Algorithms", page "Journal (jbd2)"
//! (docs.kernel.org/filesystems/ext4/journal.html): block header, journal
//! superblock, feature flags, descriptor tags (`journal_block_tag3_t` and
//! `journal_block_tag_t`), tag flags, the checksum tail, revocation and
//! commit blocks, and the escaping of data blocks that begin with the magic
//! number. Using older copies of inode table blocks left in the log to
//! recover deleted files is a publicly described technique (K. D. Fairbanks,
//! "An analysis of Ext4 for digital forensics", DFRWS 2012, Digital
//! Investigation 9; B. Carrier, *File System Forensic Analysis*, 2005,
//! ch. 15 on the ext3 journal), cited for the idea only; the code follows the
//! format page above and was checked against `debugfs -R logdump` output
//! (e2fsprogs 1.47.2, black box). No journal implementation (kernel jbd2,
//! e2fsprogs, extundelete, ext4magic) was read.

use std::collections::HashMap;
use std::io::{Read, Seek};

use drivesalvage_discfs::DiscImage;

use super::util::be32;

pub(crate) const JBD2_MAGIC: u32 = 0xC03B_3998;
const T_DESCRIPTOR: u32 = 1;
const T_COMMIT: u32 = 2;
const T_SB_V1: u32 = 3;
const T_SB_V2: u32 = 4;
const T_REVOKE: u32 = 5;

const F_64BIT: u32 = 0x2;
const F_CSUM_V2: u32 = 0x8;
const F_CSUM_V3: u32 = 0x10;

const TAG_ESCAPE: u32 = 0x1;
const TAG_SAME_UUID: u32 = 0x2;
const TAG_LAST: u32 = 0x8;

/// One copy of a file system block found in the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Copy {
    /// Transaction sequence number.
    pub seq: u32,
    /// Volume byte position of the copy.
    pub pos: u64,
    /// The first four bytes were the magic number and are stored as zeros.
    pub escaped: bool,
}

/// What the log holds.
#[derive(Debug, Default)]
pub(crate) struct Journal {
    pub block_size: u64,
    pub maxlen: u32,
    pub first: u32,
    pub start: u32,
    pub sequence: u32,
    pub incompat: u32,
    /// Journal block -> volume byte position.
    map: Vec<Option<u64>>,
    /// Every copy of each file system block, in the order found.
    pub copies: HashMap<u64, Vec<Copy>>,
    pub descriptors: u64,
    /// Journal blocks that could not be read.
    pub unreadable: u64,
}

/// Whether sequence `a` is later than `b` (wrapping).
pub(crate) fn later(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

impl Journal {
    /// Open the journal whose blocks are at the given volume byte positions
    /// (`map[j]` for journal block `j`). `None` when block 0 is not a jbd2
    /// superblock.
    pub fn open<R: Read + Seek>(
        img: &mut DiscImage<R>,
        map: Vec<Option<u64>>,
        fs_bs: u64,
    ) -> Result<Journal, String> {
        let p0 = map
            .first()
            .copied()
            .flatten()
            .ok_or("journal block 0 is not mapped")?;
        let b = img
            .read_meta(p0, 1024)
            .map_err(|e| format!("journal superblock: {e}"))?;
        let bt = be32(&b, 4);
        if be32(&b, 0) != JBD2_MAGIC || !(bt == T_SB_V1 || bt == T_SB_V2) {
            return Err("journal superblock not found (bad magic)".into());
        }
        let bs = be32(&b, 0xC) as u64;
        if bs != fs_bs {
            return Err(format!(
                "journal block size {bs} differs from the file system's {fs_bs}"
            ));
        }
        let maxlen = be32(&b, 0x10);
        let first = be32(&b, 0x14);
        if maxlen as usize > map.len() || first == 0 || first >= maxlen {
            return Err(format!(
                "journal superblock geometry is inconsistent (first {first}, length {maxlen}, {} blocks mapped)",
                map.len()
            ));
        }
        Ok(Journal {
            block_size: bs,
            maxlen,
            first,
            sequence: be32(&b, 0x18),
            start: be32(&b, 0x1C),
            incompat: if bt == T_SB_V2 { be32(&b, 0x28) } else { 0 },
            map,
            ..Journal::default()
        })
    }

    fn wrap(&self, j: u64) -> u64 {
        let (f, m) = (self.first as u64, self.maxlen as u64);
        if j >= m {
            f + (j - f) % (m - f)
        } else {
            j
        }
    }

    fn pos(&self, j: u64) -> Option<u64> {
        self.map.get(j as usize).copied().flatten()
    }

    fn read<R: Read + Seek>(&self, img: &mut DiscImage<R>, j: u64) -> Option<Vec<u8>> {
        img.read_meta(self.pos(j)?, self.block_size).ok()
    }

    /// Tags of a descriptor block: (file system block, flags).
    fn tags(&self, b: &[u8]) -> Vec<(u64, u32)> {
        let v3 = self.incompat & F_CSUM_V3 != 0;
        let b64 = self.incompat & F_64BIT != 0;
        let csum = self.incompat & (F_CSUM_V2 | F_CSUM_V3) != 0;
        let size = if v3 {
            16
        } else if b64 {
            12
        } else {
            8
        };
        let end = b.len() - if csum { 4 } else { 0 };
        let mut off = 12;
        let mut v = Vec::new();
        while off + size <= end {
            let lo = be32(b, off) as u64;
            let (flags, hi) = if v3 {
                (be32(b, off + 4), be32(b, off + 8) as u64)
            } else {
                (
                    u16::from_be_bytes([b[off + 6], b[off + 7]]) as u32,
                    if b64 { be32(b, off + 8) as u64 } else { 0 },
                )
            };
            let blk = if b64 { hi << 32 | lo } else { lo };
            v.push((blk, flags));
            off += size;
            if flags & TAG_SAME_UUID == 0 {
                off += 16;
            }
            if flags & TAG_LAST != 0 {
                break;
            }
        }
        v
    }

    /// Read the whole log area and record every block copy that a
    /// descriptor block announces, whatever transaction it belongs to (old,
    /// checkpointed transactions stay in the log until overwritten).
    pub fn scan<R: Read + Seek>(&mut self, img: &mut DiscImage<R>) {
        let mut j = self.first as u64;
        while j < self.maxlen as u64 {
            let Some(b) = self.read(img, j) else {
                self.unreadable += 1;
                j += 1;
                continue;
            };
            if be32(&b, 0) == JBD2_MAGIC && be32(&b, 4) == T_DESCRIPTOR {
                self.descriptors += 1;
                let seq = be32(&b, 8);
                for (i, (blk, flags)) in self.tags(&b).into_iter().enumerate() {
                    let dj = self.wrap(j + 1 + i as u64);
                    if let Some(pos) = self.pos(dj) {
                        self.copies.entry(blk).or_default().push(Copy {
                            seq,
                            pos,
                            escaped: flags & TAG_ESCAPE != 0,
                        });
                    }
                }
            }
            j += 1;
        }
    }

    /// Copies of `blk`, newest first.
    pub fn copies_of(&self, blk: u64) -> Vec<Copy> {
        let mut v = self.copies.get(&blk).cloned().unwrap_or_default();
        v.sort_by(|a, b| {
            if later(a.seq, b.seq) {
                std::cmp::Ordering::Less
            } else if later(b.seq, a.seq) {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        });
        v
    }

    /// Read a copy (restoring an escaped magic number).
    pub fn read_copy<R: Read + Seek>(&self, img: &mut DiscImage<R>, c: &Copy) -> Option<Vec<u8>> {
        let mut b = img.read_meta(c.pos, self.block_size).ok()?;
        if c.escaped {
            b[..4].copy_from_slice(&JBD2_MAGIC.to_be_bytes());
        }
        Some(b)
    }

    /// The committed transactions from the log start that a mount would
    /// replay: file system block -> the copy to use. Revocation records
    /// cancel copies from earlier transactions.
    pub fn replay<R: Read + Seek>(&self, img: &mut DiscImage<R>) -> (HashMap<u64, Copy>, u32) {
        let mut out: HashMap<u64, (Copy, u32)> = HashMap::new();
        let mut done = 0u32;
        if self.start == 0 {
            return (HashMap::new(), 0);
        }
        let mut j = self.start as u64;
        let mut seq = self.sequence;
        let mut pending: Vec<(u64, Copy)> = Vec::new();
        let mut revoked: Vec<u64> = Vec::new();
        let b64 = self.incompat & F_64BIT != 0;
        let csum = self.incompat & (F_CSUM_V2 | F_CSUM_V3) != 0;
        for _ in 0..self.maxlen {
            let Some(b) = self.read(img, j) else { break };
            if be32(&b, 0) != JBD2_MAGIC || be32(&b, 8) != seq {
                break;
            }
            match be32(&b, 4) {
                T_DESCRIPTOR => {
                    let tags = self.tags(&b);
                    for (i, (blk, flags)) in tags.iter().enumerate() {
                        let dj = self.wrap(j + 1 + i as u64);
                        if let Some(pos) = self.pos(dj) {
                            pending.push((
                                *blk,
                                Copy {
                                    seq,
                                    pos,
                                    escaped: flags & TAG_ESCAPE != 0,
                                },
                            ));
                        }
                    }
                    j = self.wrap(j + 1 + tags.len() as u64);
                }
                T_REVOKE => {
                    let count = (be32(&b, 12) as usize).min(b.len() - if csum { 4 } else { 0 });
                    let rs = if b64 { 8 } else { 4 };
                    let mut o = 16;
                    while o + rs <= count {
                        let blk = if b64 {
                            (be32(&b, o) as u64) << 32 | be32(&b, o + 4) as u64
                        } else {
                            be32(&b, o) as u64
                        };
                        revoked.push(blk);
                        o += rs;
                    }
                    j = self.wrap(j + 1);
                }
                T_COMMIT => {
                    // A revocation cancels copies from earlier transactions;
                    // a copy in this same transaction still counts.
                    for r in revoked.drain(..) {
                        out.remove(&r);
                    }
                    for (blk, c) in pending.drain(..) {
                        out.insert(blk, (c, seq));
                    }
                    done += 1;
                    seq = seq.wrapping_add(1);
                    j = self.wrap(j + 1);
                }
                _ => break,
            }
        }
        (out.into_iter().map(|(k, (c, _))| (k, c)).collect(), done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapping_order() {
        assert!(later(5, 4));
        assert!(later(1, u32::MAX));
        assert!(!later(4, 5));
    }
}
