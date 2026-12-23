// SPDX-License-Identifier: GPL-3.0-or-later
//! Old inode images in the XFS journal, for deleted files.
//!
//! Linux clears a freed inode's block map and compacts short-form
//! directories when a name is removed, so the volume itself keeps little of
//! a deleted file. The internal log, though, is a ring of log records that
//! still holds earlier copies of the inodes changed by recent transactions:
//! the core (mode, size), the extent list and short-form directory
//! contents. This module reads every log record it finds in the log area
//! (whatever its cycle), restores the first word of each sector from the
//! record header's cycle data and collects the inode log items and logged
//! directory blocks (a directory block that lived only in the log before
//! it was freed is never written to its place on the volume).
//!
//! Provenance: written from "XFS Algorithms & Data Structures", chapter
//! "Journaling Log" (Log Records, Log Operations, Log Items, Inode Log Item,
//! Inode Data Log Item). The byte order of logged extent lists and the
//! layout were checked with `xfs_logprint` (as a black box) on logs written
//! by Linux 7.0.

use std::io::{Read, Seek};

use drivesalvage_discfs::DiscImage;

use super::dir::{DIR2_BLOCK_MAGIC, DIR2_DATA_MAGIC, DIR3_BLOCK_MAGIC, DIR3_DATA_MAGIC};
use super::inode::{unpack, Ext};
use super::sb::{be32, be64, Super};

const REC_MAGIC: u32 = 0xfeed_babe;
const LI_INODE: u16 = 0x123b;
const LI_BUF: u16 = 0x123c;
/// Bytes per bit of a buffer item's dirty map.
const BLF_CHUNK: usize = 128;
const BB: usize = 512;
/// Sectors whose first word one header (or extension header) restores.
const CYCLE_SLOTS: usize = 64;
/// Largest log read whole.
pub(crate) const LOG_READ_LIMIT: u64 = 512 << 20;

const ILOG_CORE: u32 = 0x1;
const ILOG_DDATA: u32 = 0x2;
const ILOG_DEXT: u32 = 0x4;
const ILOG_DBROOT: u32 = 0x8;
const ILOG_DEV: u32 = 0x10;
const ILOG_UUID: u32 = 0x20;

/// One logged inode image.
#[derive(Debug, Clone)]
pub(crate) struct LogInode {
    pub ino: u64,
    /// Log sequence number of the record (cycle << 32 | block).
    pub lsn: u64,
    pub mode: Option<u16>,
    pub size: Option<u64>,
    /// Short-form data fork bytes (`XFS_ILOG_DDATA`).
    pub local: Option<Vec<u8>>,
    /// Extent list (`XFS_ILOG_DEXT`).
    pub extents: Option<Vec<Ext>>,
}

/// What a scan of the log found.
#[derive(Debug, Default)]
pub(crate) struct LogScan {
    pub records: u64,
    pub inodes: Vec<LogInode>,
    /// Logged buffers that start with a directory data block magic,
    /// rebuilt from their logged chunks (unlogged chunks are zero).
    pub dir_blocks: Vec<Vec<u8>>,
    pub note: Option<String>,
}

fn rd16(b: &[u8], o: usize, le: bool) -> u16 {
    let x = [b[o], b[o + 1]];
    if le {
        u16::from_le_bytes(x)
    } else {
        u16::from_be_bytes(x)
    }
}

fn rd32(b: &[u8], o: usize, le: bool) -> u32 {
    let x: [u8; 4] = b[o..o + 4].try_into().unwrap();
    if le {
        u32::from_le_bytes(x)
    } else {
        u32::from_be_bytes(x)
    }
}

fn rd64(b: &[u8], o: usize, le: bool) -> u64 {
    let x: [u8; 8] = b[o..o + 8].try_into().unwrap();
    if le {
        u64::from_le_bytes(x)
    } else {
        u64::from_be_bytes(x)
    }
}

/// Read the internal log and collect its inode images.
pub(crate) fn scan<R: Read + Seek>(img: &mut DiscImage<R>, sb: &Super) -> LogScan {
    let mut out = LogScan::default();
    if sb.logstart == 0 {
        out.note = Some("the log is on an external device".into());
        return out;
    }
    let Some(start) = sb.fsb_pos(sb.logstart) else {
        out.note = Some("the log start is outside the volume".into());
        return out;
    };
    let len = sb.logblocks as u64 * sb.bs();
    if len == 0 || len > LOG_READ_LIMIT {
        out.note = Some(format!(
            "the log ({} MiB) is larger than the {} MiB read for deleted files",
            len >> 20,
            LOG_READ_LIMIT >> 20
        ));
        return out;
    }
    let mut log = vec![0u8; len as usize];
    const PIECE: u64 = 1 << 20;
    let mut bad = 0u64;
    for at in (0..len).step_by(PIECE as usize) {
        let n = PIECE.min(len - at);
        match img.read_meta(start + at, n) {
            Ok(b) => log[at as usize..(at + n) as usize].copy_from_slice(&b),
            Err(_) => {
                for s in (0..n).step_by(BB) {
                    match img.read_meta(start + at + s, BB as u64) {
                        Ok(b) => log[(at + s) as usize..(at + s) as usize + BB].copy_from_slice(&b),
                        Err(_) => bad += 1,
                    }
                }
            }
        }
    }
    if bad > 0 {
        out.note = Some(format!("{bad} log sector(s) unreadable"));
    }
    let nsect = log.len() / BB;
    for s in 0..nsect {
        let h = &log[s * BB..(s + 1) * BB];
        if be32(h, 0) != REC_MAGIC || !(1..=2).contains(&be32(h, 8)) || h[304..320] != sb.uuid {
            continue;
        }
        if let Some((items, dirs)) = record(&log, s, sb) {
            out.records += 1;
            out.inodes.extend(items);
            out.dir_blocks.extend(dirs);
        }
    }
    out.inodes.sort_by_key(|i| i.lsn);
    out
}

/// Parse the log record whose header is at sector `s`; the log wraps.
fn record(log: &[u8], s: usize, sb: &Super) -> Option<(Vec<LogInode>, Vec<Vec<u8>>)> {
    let nsect = log.len() / BB;
    let h = &log[s * BB..(s + 1) * BB];
    let version = be32(h, 8);
    let dlen = be32(h, 12) as usize;
    let lsn = be64(h, 16);
    let nops = be32(h, 40) as usize;
    let le = match be32(h, 300) {
        1 => true,
        2 | 3 => false,
        _ if version == 1 => false,
        _ => return None,
    };
    let hsize = be32(h, 320) as usize;
    let hblks = if version == 2 && hsize > CYCLE_SLOTS * BB {
        hsize.div_ceil(CYCLE_SLOTS * BB)
    } else {
        1
    };
    let dsect = dlen.div_ceil(BB);
    if dlen == 0 || dsect + hblks > nsect || dsect > 4 * 512 || hblks > 16 {
        return None;
    }
    // The data, unwrapped, with each sector's first word restored.
    let mut d = Vec::with_capacity(dsect * BB);
    for i in 0..dsect {
        let sec = (s + hblks + i) % nsect;
        let at = d.len();
        d.extend_from_slice(&log[sec * BB..(sec + 1) * BB]);
        let (hdr, slot) = (i / CYCLE_SLOTS, i % CYCLE_SLOTS);
        if hdr >= hblks {
            return None;
        }
        let hs = (s + hdr) % nsect;
        let off = if hdr == 0 { 44 } else { 4 } + 4 * slot;
        d[at..at + 4].copy_from_slice(&log[hs * BB + off..hs * BB + off + 4]);
    }
    d.truncate(dlen);
    // The operations: each a 12-byte header and its region.
    let mut regions: Vec<&[u8]> = Vec::new();
    let mut p = 0usize;
    for _ in 0..nops.min(1 << 16) {
        if p + 12 > d.len() {
            break;
        }
        let n = be32(&d, p + 4) as usize;
        if p + 12 + n > d.len() {
            break;
        }
        regions.push(&d[p + 12..p + 12 + n]);
        p += 12 + n;
    }
    let mut out = Vec::new();
    let mut dirs = Vec::new();
    let mut k = 0;
    while k < regions.len() {
        let r = regions[k];
        k += 1;
        if r.len() >= 24 && rd16(r, 0, le) == LI_BUF {
            let nreg = rd16(r, 2, le) as usize;
            let blen = rd16(r, 6, le) as usize * BB;
            let words = rd32(r, 16, le) as usize;
            if nreg < 1 || k + nreg - 1 > regions.len() || 20 + 4 * words > r.len() {
                continue;
            }
            let parts = &regions[k..k + nreg - 1];
            k += nreg - 1;
            if blen == 0 || blen > 64 << 10 {
                continue;
            }
            // Runs of set bits in the dirty map, in order, one region each.
            let bit =
                |c: usize| c / 32 < words && rd32(r, 20 + 4 * (c / 32), le) & (1 << (c % 32)) != 0;
            let mut buf = vec![0u8; blen];
            let mut c = 0;
            let mut q = 0;
            let chunks = blen / BLF_CHUNK;
            while c < chunks && q < parts.len() {
                if !bit(c) {
                    c += 1;
                    continue;
                }
                let at = c * BLF_CHUNK;
                let n = parts[q].len().min(blen - at);
                buf[at..at + n].copy_from_slice(&parts[q][..n]);
                q += 1;
                while c < chunks && bit(c) {
                    c += 1;
                }
            }
            if [
                DIR2_BLOCK_MAGIC,
                DIR3_BLOCK_MAGIC,
                DIR2_DATA_MAGIC,
                DIR3_DATA_MAGIC,
            ]
            .contains(&be32(&buf, 0))
            {
                dirs.push(buf);
            }
            continue;
        }
        if r.len() != 56 && r.len() != 52 || rd16(r, 0, le) != LI_INODE {
            continue;
        }
        let nreg = rd16(r, 2, le) as usize;
        let fields = rd32(r, 4, le);
        let ino = if r.len() == 56 {
            rd64(r, 16, le)
        } else {
            rd64(r, 12, le)
        };
        if nreg < 1 || k + nreg - 1 > regions.len() {
            continue;
        }
        let parts = &regions[k..k + nreg - 1];
        k += nreg - 1;
        let mut li = LogInode {
            ino,
            lsn,
            mode: None,
            size: None,
            local: None,
            extents: None,
        };
        let mut q = 0;
        if fields & ILOG_CORE != 0 {
            let Some(c) = parts.get(q) else { continue };
            q += 1;
            if c.len() < 96 || rd16(c, 0, le) != 0x494e {
                continue;
            }
            li.mode = Some(rd16(c, 2, le));
            li.size = Some(rd64(c, 56, le));
        }
        if fields & (ILOG_DDATA | ILOG_DEXT | ILOG_DBROOT) != 0
            && fields & (ILOG_DEV | ILOG_UUID) == 0
        {
            let Some(f) = parts.get(q) else { continue };
            if fields & ILOG_DDATA != 0 {
                li.local = Some(f.to_vec());
            } else if fields & ILOG_DEXT != 0 {
                let v: Vec<Ext> = (0..f.len() / 16).map(|j| unpack(f, 16 * j)).collect();
                let fs_blocks = (sb.agcount as u64) << sb.agblklog;
                if v.iter().all(|e| e.count > 0 && e.startblock < fs_blocks) {
                    li.extents = Some(v);
                }
            }
        }
        out.push(li);
    }
    Some((out, dirs))
}
