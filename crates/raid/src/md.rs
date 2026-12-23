// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux md (software RAID) superblocks, read-only.
//!
//! Where a member's superblock sits (md(4), "MD SUPERBLOCK FORMATS"):
//!
//! - 0.90: 4 KiB at the last 64 KiB-aligned 64 KiB block of the device
//!   (`(size & !0xFFFF) - 0x10000`); data starts at byte 0. Host-endian
//!   32-bit words (little-endian here); ids and counts in the first 32 words,
//!   state from word 32, the personality (layout, chunk bytes) from word 64,
//!   27 device descriptors of 32 words from word 128, this device's
//!   descriptor at word 992.
//! - 1.0: at the end, 8 KiB or more before it, 4 KiB-aligned
//!   (`((sectors - 16) & !7)` sectors); 1.1: at byte 0; 1.2: at byte 4096.
//!   Little-endian; 256 bytes then a 16-bit role per device number
//!   (`0xFFFF` spare, `0xFFFE` faulty, `0xFFFD` journal). Data starts at
//!   `data_offset` sectors on each member.
//!
//! The checksum is the sum of the 32-bit words with the checksum field zero,
//! folded from 64 to 32 bits (v1: over the 256 bytes and the role table).
//! It is reported, never required: a member with a bad checksum is still
//! usable, with a note.
//!
//! Provenance: the md(4) and mdadm(8) man pages (superblock locations and
//! meanings), the Linux RAID wiki page "RAID superblock formats" (public field
//! tables for 0.90 and 1.x), and our own `mdadm --examine` / hex dumps of
//! arrays mdadm made (black box). Original code; no mdadm or kernel source was
//! read.

use serde::Serialize;

use crate::source::Source;

/// md superblock magic.
pub const MAGIC: u32 = 0xa92b_4efc;

/// What a member's slot in the array is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "state", content = "slot")]
pub enum Role {
    /// An active member in this slot.
    Active(u32),
    /// A spare (no data).
    Spare,
    /// Marked faulty.
    Faulty,
    /// A write journal.
    Journal,
}

/// One member's md superblock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MdSuper {
    /// `0.90`, `1.0`, `1.1` or `1.2`.
    pub version: String,
    /// Byte offset of the superblock on the member.
    pub super_offset: u64,
    /// Array UUID, as mdadm prints it (four groups of 8 hex digits).
    pub array_uuid: String,
    /// Array name (1.x).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// Level field (-1 linear, 0, 1, 4, 5, 6, 10).
    pub level: i32,
    /// Layout field.
    pub layout: u32,
    /// Chunk bytes.
    pub chunk: u64,
    /// Members of the array.
    pub raid_disks: u32,
    /// This member's role.
    pub role: Role,
    /// Event counter (members with a lower count are stale).
    pub events: u64,
    /// Byte offset of the data area on this member.
    pub data_offset: u64,
    /// Bytes of the data area the array uses (per member).
    pub used_size: u64,
    /// Bytes available for data on this member (1.x).
    pub data_size: u64,
    /// Creation time (Unix seconds).
    pub ctime: u64,
    /// Last update time (Unix seconds).
    pub utime: u64,
    /// Feature bits (1.x).
    pub feature_map: u32,
    /// Device UUID (1.x).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub device_uuid: String,
    /// Whether the stored checksum matches.
    pub checksum_ok: bool,
    /// Whether the array was cleanly stopped (no resync pending).
    pub clean: bool,
    /// When a rebuild onto this member was under way: how far (bytes from
    /// the data start) it had come; data past it on this member is not valid.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_offset: Option<u64>,
    /// Roles of all members by device number (1.x), or per descriptor (0.90).
    pub roles: Vec<Role>,
    /// Observations (reshape in progress, bitmap, bad block log, ...).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

impl MdSuper {
    /// Level and layout as text.
    pub fn level_name(&self) -> String {
        match crate::geometry::Level::from_md(self.level, self.layout) {
            Ok(l) => l.describe(),
            Err(_) => format!("level {} layout {}", self.level, self.layout),
        }
    }
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn le64(b: &[u8], at: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(a)
}

fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn uuid_text(b: &[u8]) -> String {
    b.chunks(4)
        .map(|c| c.iter().map(|x| format!("{x:02x}")).collect::<String>())
        .collect::<Vec<_>>()
        .join(":")
}

fn fold(sum: u64) -> u32 {
    ((sum & 0xffff_ffff) + (sum >> 32)) as u32
}

/// Every md superblock found on `src` (normally one).
pub fn examine(src: &dyn Source) -> Vec<MdSuper> {
    let size = src.size();
    let mut out = Vec::new();
    let mut cands: Vec<(u64, &str)> = vec![(0, "1.1"), (4096, "1.2")];
    if size >= 16 * 512 {
        cands.push(((((size / 512) - 16) & !7) * 512, "1.0"));
    }
    if size >= 0x20000 {
        cands.push(((size & !0xFFFF) - 0x10000, "0.90"));
    }
    for (off, which) in cands {
        let mut b = vec![0u8; 4096];
        if off + 4096 > size || src.read_at(off, &mut b).is_err() {
            continue;
        }
        if !src.bad().intersect(off, off + 4096).is_empty() {
            continue;
        }
        if le32(&b, 0) != MAGIC {
            continue;
        }
        let sb = if which == "0.90" {
            parse_090(&b, off)
        } else {
            parse_1(&b, off, which)
        };
        if let Some(sb) = sb {
            out.push(sb);
        }
    }
    out
}

fn parse_1(b: &[u8], off: u64, which: &str) -> Option<MdSuper> {
    if le32(b, 4) != 1 {
        return None;
    }
    let super_offset = le64(b, 144).saturating_mul(512);
    let mut notes = Vec::new();
    if super_offset != off {
        notes.push(format!(
            "the superblock records offset {super_offset}, found at {off}"
        ));
    }
    let max_dev = le32(b, 220) as usize;
    let max_dev = if max_dev > (4096 - 256) / 2 {
        notes.push(format!("implausible max_dev {max_dev}; role table cut"));
        (4096 - 256) / 2
    } else {
        max_dev
    };
    let n = 256 + max_dev * 2;
    let mut sum = 0u64;
    for i in (0..n & !3).step_by(4) {
        if i != 216 {
            sum += u64::from(le32(b, i));
        }
    }
    if n % 4 == 2 {
        sum += u64::from(le16(b, n - 2));
    }
    let checksum_ok = fold(sum) == le32(b, 216);
    let roles: Vec<Role> = (0..max_dev)
        .map(|i| match le16(b, 256 + 2 * i) {
            0xFFFF => Role::Spare,
            0xFFFE => Role::Faulty,
            0xFFFD => Role::Journal,
            r => Role::Active(u32::from(r)),
        })
        .collect();
    let dev_number = le32(b, 160) as usize;
    let role = roles.get(dev_number).copied().unwrap_or(Role::Spare);
    let feature_map = le32(b, 8);
    if feature_map & 1 != 0 {
        notes.push("has a write-intent bitmap".into());
    }
    if feature_map & 2 != 0 {
        notes.push(format!(
            "a rebuild onto this member had reached byte {} of its data; the rest of it \
             is rebuilt from the other members",
            le64(b, 152).saturating_mul(512)
        ));
    }
    if feature_map & 4 != 0 {
        notes.push(format!(
            "a reshape was in progress (at sector {}, new level {}, {} more disks): the \
             geometry before the reshape point differs; data past it may read wrong",
            le64(b, 104),
            le32(b, 100) as i32,
            le32(b, 112) as i32
        ));
    }
    if feature_map & 8 != 0 {
        notes.push("has a bad block log".into());
    }
    let name_end = b[32..64].iter().position(|&c| c == 0).unwrap_or(32);
    Some(MdSuper {
        version: which.to_string(),
        super_offset: off,
        array_uuid: uuid_text(&b[16..32]),
        name: String::from_utf8_lossy(&b[32..32 + name_end]).into_owned(),
        level: le32(b, 72) as i32,
        layout: le32(b, 76),
        chunk: u64::from(le32(b, 88)) * 512,
        raid_disks: le32(b, 92),
        role,
        events: le64(b, 200),
        data_offset: le64(b, 128).saturating_mul(512),
        used_size: le64(b, 80).saturating_mul(512),
        data_size: le64(b, 136).saturating_mul(512),
        ctime: le64(b, 64) & 0xff_ffff_ffff,
        utime: le64(b, 192) & 0xff_ffff_ffff,
        feature_map,
        device_uuid: uuid_text(&b[168..184]),
        checksum_ok,
        clean: le64(b, 208) == u64::MAX,
        recovery_offset: (feature_map & 2 != 0).then(|| le64(b, 152).saturating_mul(512)),
        roles,
        notes,
    })
}

fn parse_090(b: &[u8], off: u64) -> Option<MdSuper> {
    let w = |i: usize| le32(b, i * 4);
    if w(1) != 0 || w(2) != 90 {
        return None;
    }
    let mut sum = 0u64;
    for i in 0..1024 {
        if i != 38 {
            sum += u64::from(w(i));
        }
    }
    let checksum_ok = fold(sum) == w(38);
    // Show the words as mdadm does: each 32-bit word in hex.
    let array_uuid = [5usize, 13, 14, 15]
        .iter()
        .map(|&i| format!("{:08x}", w(i)))
        .collect::<Vec<_>>()
        .join(":");
    let desc = |k: usize| -> Role {
        let base = 128 + 32 * k;
        let state = w(base + 4);
        if state & 1 != 0 {
            Role::Faulty
        } else if state & 2 != 0 {
            Role::Active(w(base + 3))
        } else {
            Role::Spare
        }
    };
    let this = {
        let base = 992;
        let state = w(base + 4);
        if state & 1 != 0 {
            Role::Faulty
        } else if state & 2 != 0 {
            Role::Active(w(base + 3))
        } else {
            Role::Spare
        }
    };
    let raid_disks = w(10);
    let nr = (w(9) as usize).clamp(raid_disks as usize, 27);
    let level = w(7) as i32;
    let events = (u64::from(w(40)) << 32) | u64::from(w(39));
    let used = u64::from(w(8)) * 1024;
    let mut notes = Vec::new();
    if w(12) != 0 {
        notes.push("marked not persistent".into());
    }
    Some(MdSuper {
        version: "0.90".into(),
        super_offset: off,
        array_uuid,
        name: String::new(),
        level,
        layout: w(64),
        chunk: u64::from(w(65)),
        raid_disks,
        role: this,
        events,
        data_offset: 0,
        used_size: used,
        data_size: off,
        ctime: u64::from(w(6)),
        utime: u64::from(w(32)),
        feature_map: 0,
        device_uuid: String::new(),
        checksum_ok,
        clean: w(33) & 1 != 0,
        recovery_offset: None,
        roles: (0..nr).map(desc).collect(),
        notes,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::source::MemSource;
    use drivesalvage_discfs::BadRanges;

    /// A v1.2 superblock as mdadm lays it out (field offsets observed in our
    /// own `mdadm --create` dumps).
    #[allow(clippy::too_many_arguments)]
    pub fn sb1(
        uuid: [u8; 16],
        level: i32,
        layout: u32,
        chunk_sectors: u32,
        raid_disks: u32,
        dev_number: u32,
        data_offset_sectors: u64,
        size_sectors: u64,
        events: u64,
        super_sectors: u64,
    ) -> Vec<u8> {
        let mut b = vec![0u8; 4096];
        b[0..4].copy_from_slice(&MAGIC.to_le_bytes());
        b[4..8].copy_from_slice(&1u32.to_le_bytes());
        b[16..32].copy_from_slice(&uuid);
        b[32..39].copy_from_slice(b"dstest1");
        b[72..76].copy_from_slice(&(level as u32).to_le_bytes());
        b[76..80].copy_from_slice(&layout.to_le_bytes());
        b[80..88].copy_from_slice(&size_sectors.to_le_bytes());
        b[88..92].copy_from_slice(&chunk_sectors.to_le_bytes());
        b[92..96].copy_from_slice(&raid_disks.to_le_bytes());
        b[128..136].copy_from_slice(&data_offset_sectors.to_le_bytes());
        b[136..144].copy_from_slice(&size_sectors.to_le_bytes());
        b[144..152].copy_from_slice(&super_sectors.to_le_bytes());
        b[160..164].copy_from_slice(&dev_number.to_le_bytes());
        b[200..208].copy_from_slice(&events.to_le_bytes());
        b[208..216].copy_from_slice(&u64::MAX.to_le_bytes());
        b[220..224].copy_from_slice(&128u32.to_le_bytes());
        for i in 0..128u32 {
            let r: u16 = if i < raid_disks { i as u16 } else { 0xFFFF };
            b[256 + 2 * i as usize..258 + 2 * i as usize].copy_from_slice(&r.to_le_bytes());
        }
        let mut sum = 0u64;
        for i in (0..512).step_by(4) {
            sum += u64::from(le32(&b, i));
        }
        b[216..220].copy_from_slice(&fold(sum).to_le_bytes());
        b
    }

    #[test]
    fn v12_round_trip() {
        let mut img = vec![0u8; 1 << 20];
        let sb = sb1([7; 16], 5, 2, 128, 4, 2, 2048, 1000, 5, 8);
        img[4096..8192].copy_from_slice(&sb);
        let src = MemSource::new("m", img, BadRanges::new());
        let v = examine(&src);
        assert_eq!(v.len(), 1);
        let s = &v[0];
        assert_eq!(s.version, "1.2");
        assert!(s.checksum_ok);
        assert_eq!(s.role, Role::Active(2));
        assert_eq!(s.chunk, 65536);
        assert_eq!(s.data_offset, 1 << 20);
        assert_eq!(s.level_name(), "raid5 left-symmetric");
        assert_eq!(s.array_uuid, "07070707:07070707:07070707:07070707");
    }

    #[test]
    fn hostile_superblocks() {
        let sb = sb1([1; 16], 6, 2, 128, 5, 1, 2048, 1000, 5, 8);
        let mut x = 0x1234_5678_9abc_def1u64;
        for i in 0..2000 {
            let mut img = vec![0u8; 64 << 10];
            img[4096..8192].copy_from_slice(&sb);
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let p = 4096 + (x as usize % 4096);
            img[p] ^= 1 << (i % 8);
            img[4096 + 220 + (i % 4)] = (x >> 8) as u8;
            let _ = examine(&MemSource::new("m", img, BadRanges::new()));
        }
    }
}
