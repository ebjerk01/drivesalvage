// SPDX-License-Identifier: GPL-3.0-or-later
//! Object sets and dnodes: finding an object's dnode, walking its tree of
//! indirect blocks, reading its data blocks.
//!
//! Provenance: the "ZFS On-Disk Specification" (2006) chapter 3: `objset_phys_t`
//! (meta dnode, ZIL header, object set type at byte 704), `dnode_phys_t`
//! (type, indirect block shift, levels, number of block pointers, bonus
//! type, data block size in 512-byte sectors, bonus length, max block id,
//! the block pointers at byte 64 and the bonus buffer after them), the
//! object number as an index into the meta dnode's data (512 bytes each),
//! and the indirect tree (each indirect block an array of block pointers).
//! Large dnodes (`dn_extra_slots` at byte 12, spanning 1 + extra 512-byte
//! slots) and the spill block pointer in the last 128 bytes of a dnode
//! (flag 4) were observed with `zdb -dddd` on datasets with
//! `dnodesize=auto` and `xattr=sa` of our own pools.

use std::rc::Rc;

use serde::Serialize;

use crate::blkptr::{BlkPtr, BP_SIZE};
use crate::pool::{BlockError, Pool};

/// Called for each level-0 block (or unreadable range) of an object:
/// `(pool, first block id, block count, pointer or error)`; false stops.
pub type Visitor<'a> = &'a mut dyn FnMut(&mut Pool, u64, u64, Result<BlkPtr, BlockError>) -> bool;

/// Size of a dnode slot.
pub const DNODE_SIZE: usize = 512;

/// Object types used here (DMU object types of the specification).
pub mod ot {
    /// Unused slot.
    pub const NONE: u8 = 0;
    /// Object directory.
    pub const OBJECT_DIRECTORY: u8 = 1;
    /// Dnode block.
    pub const DNODE: u8 = 10;
    /// Object set.
    pub const OBJSET: u8 = 11;
    /// DSL directory.
    pub const DSL_DIR: u8 = 12;
    /// DSL dataset.
    pub const DSL_DATASET: u8 = 16;
    /// ZPL znode (old bonus).
    pub const ZNODE: u8 = 17;
    /// Plain file contents.
    pub const PLAIN_FILE: u8 = 19;
    /// Directory contents.
    pub const DIRECTORY: u8 = 20;
    /// ZPL master node.
    pub const MASTER_NODE: u8 = 21;
    /// zvol data.
    pub const ZVOL: u8 = 23;
    /// System attributes (bonus).
    pub const SA: u8 = 44;
}

/// A dnode.
#[derive(Debug, Clone, Serialize)]
pub struct Dnode {
    /// Object type.
    pub typ: u8,
    /// log2 of the indirect block size.
    pub indblkshift: u8,
    /// Levels of the block tree (1: the pointers point at data).
    pub nlevels: u8,
    /// Block pointers in the dnode.
    pub nblkptr: u8,
    /// Bonus buffer type.
    pub bonustype: u8,
    /// Checksum setting.
    pub checksum: u8,
    /// Compression setting.
    pub compress: u8,
    /// Flags (4: has a spill block pointer).
    pub flags: u8,
    /// Data block size in bytes.
    pub datablksz: u64,
    /// Extra 512-byte slots (large dnodes).
    pub extra_slots: u8,
    /// Highest block id in use.
    pub maxblkid: u64,
    /// Bytes (or sectors) used.
    pub used: u64,
    /// The block pointers.
    #[serde(skip)]
    pub bps: Vec<BlkPtr>,
    /// The bonus buffer.
    #[serde(skip)]
    pub bonus: Vec<u8>,
    /// Spill block pointer.
    #[serde(skip)]
    pub spill: Option<BlkPtr>,
    /// Byte order of the dnode block.
    pub le: bool,
}

fn u16at(b: &[u8], at: usize, le: bool) -> u16 {
    let s = [
        b.get(at).copied().unwrap_or(0),
        b.get(at + 1).copied().unwrap_or(0),
    ];
    if le {
        u16::from_le_bytes(s)
    } else {
        u16::from_be_bytes(s)
    }
}

/// A 64-bit word at `at` in byte order `le` (0 past the end).
pub fn u64at(b: &[u8], at: usize, le: bool) -> u64 {
    let s: [u8; 8] = b
        .get(at..at + 8)
        .and_then(|s| s.try_into().ok())
        .unwrap_or([0; 8]);
    if le {
        u64::from_le_bytes(s)
    } else {
        u64::from_be_bytes(s)
    }
}

impl Dnode {
    /// Decode the dnode at the start of `b` (`b` may extend past it).
    pub fn parse(b: &[u8], le: bool) -> Option<Dnode> {
        if b.len() < DNODE_SIZE {
            return None;
        }
        let typ = b[0];
        let extra = b[12];
        let size = (DNODE_SIZE * (1 + extra as usize)).min(b.len());
        let d = &b[..size];
        let nblkptr = b[3];
        let flags = b[7];
        let spill_flag = flags & 4 != 0;
        let bonus_off = 64 + BP_SIZE * nblkptr as usize;
        let tail = if spill_flag { BP_SIZE } else { 0 };
        if nblkptr == 0 && typ != 0 || bonus_off + tail > size {
            return None;
        }
        let bonuslen = u16at(d, 10, le) as usize;
        let bonus_max = size - bonus_off - tail;
        let bps = (0..nblkptr as usize)
            .map(|i| BlkPtr::parse(&d[64 + i * BP_SIZE..64 + (i + 1) * BP_SIZE], le))
            .collect();
        Some(Dnode {
            typ,
            indblkshift: b[1],
            nlevels: b[2],
            nblkptr,
            bonustype: b[4],
            checksum: b[5],
            compress: b[6],
            flags,
            datablksz: u64::from(u16at(d, 8, le)) << 9,
            extra_slots: extra,
            maxblkid: u64at(d, 16, le),
            used: u64at(d, 24, le),
            bps,
            bonus: d[bonus_off..bonus_off + bonuslen.min(bonus_max)].to_vec(),
            spill: spill_flag.then(|| BlkPtr::parse(&d[size - BP_SIZE..], le)),
            le,
        })
    }

    /// Whether the slot is in use.
    pub fn in_use(&self) -> bool {
        self.typ != ot::NONE
    }

    /// Pointers per indirect block, as a shift.
    fn epbs(&self) -> u32 {
        u32::from(self.indblkshift.clamp(10, 17)) - 7
    }

    /// Plausible geometry (not garbage).
    pub fn sane(&self) -> bool {
        self.nlevels >= 1
            && self.nlevels <= 7
            && (1..=3).contains(&self.nblkptr)
            && (10..=17).contains(&self.indblkshift)
            && self.datablksz >= 512
            && self.datablksz <= 16 << 20
    }
}

/// An object set.
#[derive(Debug, Clone, Serialize)]
pub struct ObjSet {
    /// Its meta dnode (the array of all dnodes).
    pub meta: Dnode,
    /// 1 MOS, 2 ZPL file system, 3 zvol.
    pub os_type: u64,
    /// Object set flags.
    pub flags: u64,
}

impl ObjSet {
    /// Decode an object set block.
    pub fn parse(b: &[u8], le: bool) -> Option<ObjSet> {
        let meta = Dnode::parse(b, le)?;
        Some(ObjSet {
            meta,
            os_type: u64at(b, 704, le),
            flags: u64at(b, 712, le),
        })
    }
}

/// Name of an object set type.
pub fn os_type_name(t: u64) -> &'static str {
    match t {
        1 => "meta",
        2 => "filesystem",
        3 => "volume",
        _ => "unknown",
    }
}

impl Pool {
    /// Read and decode the object set a block pointer points to.
    pub fn objset(&mut self, bp: &BlkPtr) -> Result<ObjSet, BlockError> {
        let b = self.read_bp_cached(bp, true)?;
        let os = ObjSet::parse(&b, bp.le)
            .ok_or_else(|| BlockError::Invalid("not an object set".into()))?;
        if os.meta.typ != ot::DNODE || !os.meta.sane() {
            return Err(BlockError::Invalid(
                "object set with a bad meta dnode".into(),
            ));
        }
        Ok(os)
    }

    /// The level-0 block pointer of block `blkid` of `dn` (`None`: a hole
    /// or beyond the end).
    pub fn block_ptr(&mut self, dn: &Dnode, blkid: u64) -> Result<Option<BlkPtr>, BlockError> {
        if blkid > dn.maxblkid || dn.nblkptr == 0 {
            return Ok(None);
        }
        let epbs = dn.epbs();
        let levels = u32::from(dn.nlevels.clamp(1, 7));
        let shift = epbs * (levels - 1);
        let top = if shift >= 64 { 0 } else { blkid >> shift };
        let Some(mut bp) = dn.bps.get(top as usize).cloned() else {
            return Ok(None);
        };
        for level in (1..levels).rev() {
            if bp.is_hole() {
                return Ok(None);
            }
            let blk = self.read_bp_cached(&bp, true)?;
            let idx = ((blkid >> (epbs * (level - 1))) & ((1 << epbs) - 1)) as usize;
            let s = blk
                .get(idx * BP_SIZE..(idx + 1) * BP_SIZE)
                .ok_or_else(|| BlockError::Invalid("indirect block too short".into()))?;
            bp = BlkPtr::parse(s, bp.le);
        }
        Ok(if bp.is_hole() { None } else { Some(bp) })
    }

    /// Block `blkid` of `dn`, `datablksz` bytes (holes as zeros).
    pub fn read_block(
        &mut self,
        dn: &Dnode,
        blkid: u64,
        keep: bool,
    ) -> Result<Rc<Vec<u8>>, BlockError> {
        match self.block_ptr(dn, blkid)? {
            None => Ok(Rc::new(vec![0; dn.datablksz as usize])),
            Some(bp) => self.read_bp_cached(&bp, keep),
        }
    }

    /// The dnode of object `obj` in `os`.
    pub fn dnode(&mut self, os: &ObjSet, obj: u64) -> Result<Dnode, BlockError> {
        let bs = os.meta.datablksz.max(512);
        let pos = obj
            .checked_mul(DNODE_SIZE as u64)
            .ok_or_else(|| BlockError::Invalid("object number too large".into()))?;
        let blk = self.read_block(&os.meta, pos / bs, true)?;
        let at = (pos % bs) as usize;
        let le = self
            .block_ptr(&os.meta, pos / bs)?
            .map_or(os.meta.le, |bp| bp.le);
        let d = Dnode::parse(blk.get(at..).unwrap_or(&[]), le)
            .ok_or_else(|| BlockError::Invalid(format!("object {obj}: bad dnode")))?;
        if !d.in_use() {
            return Err(BlockError::Invalid(format!("object {obj} is free")));
        }
        if !d.sane() {
            return Err(BlockError::Invalid(format!(
                "object {obj}: implausible dnode"
            )));
        }
        Ok(d)
    }

    /// Call `f(first_blkid, count, pointer)` for every level-0 block of `dn`
    /// in order; an unreadable indirect block yields an error covering the
    /// blocks below it. Holes are skipped. `f` returning false stops.
    pub fn walk(&mut self, dn: &Dnode, f: Visitor) -> bool {
        let epbs = dn.epbs();
        let levels = u32::from(dn.nlevels.clamp(1, 7));
        for (i, bp) in dn.bps.iter().enumerate() {
            let span_shift = epbs * (levels - 1);
            let first = if span_shift >= 64 {
                0
            } else {
                (i as u64) << span_shift
            };
            if first > dn.maxblkid {
                break;
            }
            if !self.walk_bp(dn, bp, levels - 1, first, f) {
                return false;
            }
        }
        true
    }

    fn walk_bp(&mut self, dn: &Dnode, bp: &BlkPtr, level: u32, first: u64, f: Visitor) -> bool {
        if first > dn.maxblkid || bp.is_hole() {
            return true;
        }
        if level == 0 {
            return f(self, first, 1, Ok(bp.clone()));
        }
        let epbs = dn.epbs();
        let span = 1u64.checked_shl(epbs * level).unwrap_or(u64::MAX);
        let blk = match self.read_bp_cached(bp, false) {
            Ok(b) => b,
            Err(e) => {
                let count = span.min(dn.maxblkid - first + 1);
                return f(self, first, count, Err(e));
            }
        };
        let child_span = 1u64.checked_shl(epbs * (level - 1)).unwrap_or(u64::MAX);
        for (i, c) in blk.as_chunks::<BP_SIZE>().0.iter().enumerate() {
            let cfirst = first.saturating_add((i as u64).saturating_mul(child_span));
            if cfirst > dn.maxblkid {
                break;
            }
            let cbp = BlkPtr::parse(c, bp.le);
            if !self.walk_bp(dn, &cbp, level - 1, cfirst, f) {
                return false;
            }
        }
        true
    }
}
