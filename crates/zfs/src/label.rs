// SPDX-License-Identifier: GPL-3.0-or-later
//! Vdev labels and uberblocks.
//!
//! Provenance: the "ZFS On-Disk Specification" (2006) chapter 1: four
//! 256 KiB labels per leaf vdev (two at the start, two at the end of the
//! device rounded down to 256 KiB), each with 8 KiB blank, 8 KiB boot
//! header, 112 KiB of name/value pairs and a 128 KiB uberblock ring; the
//! uberblock fields (magic 0x00bab10c, version, txg, guid sum, timestamp,
//! root block pointer). Observed on our own pools (OpenZFS 2.4, `zdb -l` and
//! `zdb -lu` as oracles): ring slots are 2^max(ashift, 10) bytes up to 8 KiB;
//! the slot for txg t is t mod the slot count; every slot and the
//! name/value area end in an embedded SHA-256 trailer whose verifier is the
//! slot's byte offset on the device; newer uberblocks carry the software
//! version, MMP fields and checkpoint txg after the root pointer.

use serde::Serialize;

use crate::blkptr::BlkPtr;
use crate::checksum;
use crate::nvlist::{self, NvList};
use crate::vdev::Source;

/// Size of one label.
pub const LABEL_SIZE: u64 = 256 << 10;
/// Offset of the name/value pairs within a label.
pub const NVLIST_OFF: u64 = 16 << 10;
/// Size of the name/value area.
pub const NVLIST_SIZE: u64 = 112 << 10;
/// Offset of the uberblock ring within a label.
pub const RING_OFF: u64 = 128 << 10;
/// Size of the uberblock ring.
pub const RING_SIZE: u64 = 128 << 10;
/// Uberblock magic.
pub const UB_MAGIC: u64 = 0x00ba_b10c;

/// Byte offsets of the four labels on a device of `size` bytes.
pub fn label_offsets(size: u64) -> [u64; 4] {
    let s = size / LABEL_SIZE * LABEL_SIZE;
    [
        0,
        LABEL_SIZE,
        s.saturating_sub(2 * LABEL_SIZE),
        s.saturating_sub(LABEL_SIZE),
    ]
}

/// One uberblock slot.
#[derive(Debug, Clone, Serialize)]
pub struct Uberblock {
    /// Label (0-3) it was read from.
    pub label: u8,
    /// Slot in the ring.
    pub slot: u32,
    /// Byte offset on the device.
    pub offset: u64,
    /// Transaction group.
    pub txg: u64,
    /// On-disk version.
    pub version: u64,
    /// Sum of the GUIDs of all leaf vdevs.
    pub guid_sum: u64,
    /// Seconds since 1970 when written.
    pub timestamp: u64,
    /// Little-endian pool.
    pub le: bool,
    /// The embedded checksum matches.
    pub checksum_ok: bool,
    /// Software version of the writer (0 when not recorded).
    pub software_version: u64,
    /// Pool checkpoint txg (0: none).
    pub checkpoint_txg: u64,
    /// Multi-modifier protection is on.
    pub mmp: bool,
    /// Root block pointer (the MOS).
    pub rootbp: BlkPtr,
}

/// One of the four labels of a member.
#[derive(Debug, Clone, Serialize)]
pub struct Label {
    /// 0-3.
    pub index: u8,
    /// Byte offset on the device.
    pub offset: u64,
    /// The configuration, when it decoded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<NvList>,
    /// The name/value area's embedded checksum matches.
    pub config_checksum_ok: bool,
    /// Why the configuration could not be used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Valid-looking uberblocks (magic matches), checksum good or not.
    pub uberblocks: Vec<Uberblock>,
}

impl Label {
    /// Pool txg recorded in the configuration.
    pub fn txg(&self) -> u64 {
        self.config.as_ref().and_then(|c| c.u64("txg")).unwrap_or(0)
    }
}

fn rd(b: &[u8], at: usize, le: bool) -> u64 {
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

/// Decode an uberblock slot; `None` without the magic.
pub fn parse_uberblock(b: &[u8], label: u8, slot: u32, offset: u64) -> Option<Uberblock> {
    let le = if rd(b, 0, true) == UB_MAGIC {
        true
    } else if rd(b, 0, false) == UB_MAGIC {
        false
    } else {
        return None;
    };
    // The verifier is the slot's offset on the device; also accept the
    // offset within the label.
    let rel = offset % crate::label::LABEL_SIZE;
    let ok = [offset, rel]
        .iter()
        .any(|&v| checksum::verify_embedded(b, [v, 0, 0, 0]) == Some(true));
    Some(Uberblock {
        label,
        slot,
        offset,
        version: rd(b, 8, le),
        txg: rd(b, 16, le),
        guid_sum: rd(b, 24, le),
        timestamp: rd(b, 32, le),
        le,
        checksum_ok: ok,
        rootbp: BlkPtr::parse(b.get(40..168)?, le),
        software_version: rd(b, 168, le),
        mmp: rd(b, 176, le) == 0xa11c_ea11,
        checkpoint_txg: rd(b, 200, le),
    })
}

/// Read the label at `off` of `src`.
pub fn read_label(src: &mut dyn Source, index: u8, off: u64) -> Label {
    let mut l = Label {
        index,
        offset: off,
        config: None,
        config_checksum_ok: false,
        error: None,
        uberblocks: Vec::new(),
    };
    let mut nv = vec![0u8; NVLIST_SIZE as usize];
    match src.read_at(off + NVLIST_OFF, &mut nv) {
        Err(e) => l.error = Some(e),
        Ok(()) => {
            l.config_checksum_ok = [off + NVLIST_OFF, NVLIST_OFF]
                .iter()
                .any(|&v| checksum::verify_embedded(&nv, [v, 0, 0, 0]) == Some(true));
            match nvlist::unpack(&nv) {
                Ok(c) if c.get("pool_guid").is_some() || c.get("guid").is_some() => {
                    l.config = Some(c)
                }
                Ok(_) => l.error = Some("no pool configuration".into()),
                Err(_) if nv.iter().all(|&b| b == 0) => l.error = Some("blank (no label)".into()),
                Err(e) => l.error = Some(e),
            }
        }
    }
    let mut ring = vec![0u8; RING_SIZE as usize];
    if let Err(e) = src.read_at(off + RING_OFF, &mut ring) {
        if l.error.is_none() {
            l.error = Some(format!("uberblock ring: {e}"));
        }
        return l;
    }
    let ashift = l
        .config
        .as_ref()
        .and_then(|c| c.list("vdev_tree"))
        .and_then(|t| t.u64("ashift"));
    // The slot size follows the ashift; without a configuration, use the
    // size at which the most slots verify.
    let shifts: Vec<u32> = match ashift {
        Some(a) => vec![(a as u32).clamp(10, 13)],
        None => vec![10, 11, 12, 13],
    };
    let mut best: Vec<Uberblock> = Vec::new();
    for sh in shifts {
        let size = 1usize << sh;
        let mut found = Vec::new();
        for (slot, b) in ring.chunks_exact(size).enumerate() {
            let at = off + RING_OFF + (slot * size) as u64;
            if let Some(u) = parse_uberblock(b, index, slot as u32, at) {
                found.push(u);
            }
        }
        let good = |v: &[Uberblock]| v.iter().filter(|u| u.checksum_ok).count();
        if good(&found) > good(&best) || best.is_empty() {
            best = found;
        }
    }
    l.uberblocks = best;
    l
}

/// Read all four labels of a member.
pub fn read_labels(src: &mut dyn Source) -> Vec<Label> {
    let len = src.len();
    let offs = label_offsets(len);
    if len < 4 * LABEL_SIZE {
        return offs[..2]
            .iter()
            .enumerate()
            .filter(|(_, &o)| o + LABEL_SIZE <= len)
            .map(|(i, &o)| read_label(src, i as u8, o))
            .collect();
    }
    offs.iter()
        .enumerate()
        .map(|(i, &o)| read_label(src, i as u8, o))
        .collect()
}

/// Quick test for a ZFS member: any label with a configuration or an
/// uberblock magic.
pub fn is_member(src: &mut dyn Source) -> bool {
    read_labels(src)
        .iter()
        .any(|l| l.config.is_some() || !l.uberblocks.is_empty())
}

/// Pool states as recorded in the configuration.
pub fn state_name(s: u64) -> &'static str {
    match s {
        0 => "active",
        1 => "exported",
        2 => "destroyed",
        3 => "spare",
        4 => "l2cache",
        _ => "unknown",
    }
}
