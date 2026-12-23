// SPDX-License-Identifier: GPL-3.0-or-later
//! Little-endian field readers and keys shared by the btrfs modules.
//!
//! Provenance: original code; the key layout (objectid u64, type u8,
//! offset u64, 17 bytes) is from the btrfs documentation "On-disk Format".

/// u16 at `o`, 0 when out of range.
pub(crate) fn le16(b: &[u8], o: usize) -> u16 {
    b.get(o..o + 2)
        .map_or(0, |s| u16::from_le_bytes([s[0], s[1]]))
}

/// u32 at `o`, 0 when out of range.
pub(crate) fn le32(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4)
        .map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// u64 at `o`, 0 when out of range.
pub(crate) fn le64(b: &[u8], o: usize) -> u64 {
    b.get(o..o + 8).map_or(0, |s| {
        let mut a = [0u8; 8];
        a.copy_from_slice(s);
        u64::from_le_bytes(a)
    })
}

/// A btrfs key (`btrfs_disk_key`), ordered as the trees order them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub(crate) struct Key {
    pub objectid: u64,
    pub ty: u8,
    pub offset: u64,
}

impl Key {
    pub(crate) const MIN: Key = Key {
        objectid: 0,
        ty: 0,
        offset: 0,
    };
    pub(crate) const MAX: Key = Key {
        objectid: u64::MAX,
        ty: u8::MAX,
        offset: u64::MAX,
    };

    pub(crate) fn new(objectid: u64, ty: u8, offset: u64) -> Key {
        Key {
            objectid,
            ty,
            offset,
        }
    }

    /// The 17-byte key at `o`.
    pub(crate) fn parse(b: &[u8], o: usize) -> Key {
        Key {
            objectid: le64(b, o),
            ty: b.get(o + 8).copied().unwrap_or(0),
            offset: le64(b, o + 9),
        }
    }
}

/// UUID bytes as text.
pub(crate) fn uuid_text(u: &[u8; 16]) -> String {
    let h: String = u.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}
