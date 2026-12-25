// SPDX-License-Identifier: GPL-3.0-or-later
//! What a `.tibx` archive holds, per backup version: the `slices` tree (the
//! versions), the name tree (disks and partitions and their streams) and the
//! disk and partition descriptors. All layouts here were worked out on our
//! own samples against the known source disk; the tibreader notes named the
//! slot of the `slices` tree and the start and end times.
//!
//! - Version record (`slices`, key u32 version number, 132-byte value):
//!   `0x00` UUID, `0x10` start and `0x18` end time (ms since 1970), `0x20`
//!   source bytes, `0x28` stored bytes, `0x44` flags (0x01 full, 0x06
//!   incremental, 0x0A differential, 0x0B an internal copy of the full
//!   version a differential is built on), `0x48` last chunk id.
//! - Name record (slot 0, variable cells): key `[u32 version][u16 type][u8 0]
//!   [name]` (`disk1`, `disk1/part2`, ...; type 1 disk or file, 3 partition,
//!   257 removed), value `[u8][records of {u8 index, u8, u64 stream, u64
//!   bytes}]`: index 0 is the data stream, 1 the descriptor.
//! - Descriptors are tag-length-value lists: u16 tag (little-endian), a length
//!   byte (top bit set: 15-bit big-endian length with the next byte), the
//!   value. Disk: `0x07` sectors of the disk start stored, `0x12` sectors,
//!   `0x58` model, `0x8006` GUID. Partition: `0x11` first sector, `0x12`
//!   sectors, `0x20` sector size, `0x3C` type byte, `0x45` number, `0x6A`
//!   GUID, `0xCB` label (UTF-16), `0x8022` mount point. Integers are
//!   little-endian.
//!
//! Provenance: our own samples (against the known source disk) and the tibreader note `Format-Tibx.md` (prose only), as detailed above.

use serde::Serialize;

use crate::util::{be, guid_le, le, ms_to_rfc3339};

/// A version's kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VersionKind {
    /// A full backup.
    Full,
    /// Changes since the version before it.
    Incremental,
    /// Changes since the full version.
    Differential,
    /// An internal copy of the full version that a differential is built on
    /// (True Image adds one per differential; not shown by True Image).
    BaseCopy,
    /// Flags not seen before.
    Unknown,
}

impl VersionKind {
    /// From the flags byte.
    pub fn from_flags(f: u8) -> VersionKind {
        match f {
            0x01 => VersionKind::Full,
            0x0B => VersionKind::BaseCopy,
            f if f & 0x04 != 0 && f & 0x01 == 0 => VersionKind::Incremental,
            f if f & 0x08 != 0 && f & 0x01 == 0 => VersionKind::Differential,
            _ => VersionKind::Unknown,
        }
    }
    /// Name.
    pub fn name(self) -> &'static str {
        match self {
            VersionKind::Full => "full",
            VersionKind::Incremental => "incremental",
            VersionKind::Differential => "differential",
            VersionKind::BaseCopy => "base copy",
            VersionKind::Unknown => "unknown",
        }
    }
}

/// A backup version ("slice").
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VersionRec {
    /// Version number inside the archive.
    pub id: u32,
    /// Kind.
    pub kind: VersionKind,
    /// Flags byte as stored.
    pub flags: u8,
    /// UUID (hex).
    pub uuid: String,
    /// Start, RFC 3339.
    pub started: Option<String>,
    /// End, RFC 3339.
    pub finished: Option<String>,
    /// Start, ms since 1970.
    pub started_ms: u64,
    /// Bytes backed up.
    pub source_bytes: u64,
    /// Bytes stored.
    pub stored_bytes: u64,
}

impl VersionRec {
    /// From a `slices` cell.
    pub fn parse(key: &[u8], v: &[u8]) -> Option<VersionRec> {
        let id = be(key, 0, 4)? as u32;
        if v.len() < 0x4C {
            return None;
        }
        let flags = v[0x44];
        let start = be(v, 0x10, 8)?;
        Some(VersionRec {
            id,
            kind: VersionKind::from_flags(flags),
            flags,
            uuid: crate::util::hex(&v[0..16]),
            started: ms_to_rfc3339(start),
            finished: ms_to_rfc3339(be(v, 0x18, 8)?),
            started_ms: start,
            source_bytes: be(v, 0x20, 8)?,
            stored_bytes: be(v, 0x28, 8)?,
        })
    }
}

/// One stream reference of a name record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct StreamRef {
    /// Role index (0 data, 1 descriptor, others: bitmaps and the like).
    pub index: u8,
    /// Stream id.
    pub stream: u64,
    /// Bytes.
    pub bytes: u64,
}

/// A name record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameRec {
    /// Version.
    pub version: u32,
    /// Type (1 disk or file, 3 partition, 257 removed).
    pub kind: u16,
    /// Name.
    pub name: String,
    /// Streams.
    pub streams: Vec<StreamRef>,
}

impl NameRec {
    /// From a name-tree cell.
    pub fn parse(key: &[u8], v: &[u8]) -> Option<NameRec> {
        let version = be(key, 0, 4)? as u32;
        let kind = be(key, 4, 2)? as u16;
        let name = String::from_utf8_lossy(key.get(7..)?).into_owned();
        let mut streams = Vec::new();
        let mut i = 1;
        while i + 18 <= v.len() {
            streams.push(StreamRef {
                index: v[i],
                stream: be(v, i + 2, 8)?,
                bytes: be(v, i + 10, 8)?,
            });
            i += 18;
        }
        Some(NameRec {
            version,
            kind,
            name,
            streams,
        })
    }

    /// The stream with role `index`.
    pub fn stream(&self, index: u8) -> Option<StreamRef> {
        self.streams.iter().copied().find(|s| s.index == index)
    }
}

/// Tag-length-value items of a descriptor.
pub fn tlv(b: &[u8]) -> Vec<(u16, &[u8])> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 3 <= b.len() {
        let tag = le(b, i, 2).unwrap_or(0) as u16;
        let mut len = usize::from(b[i + 2]);
        i += 3;
        if len & 0x80 != 0 {
            let Some(&x) = b.get(i) else { break };
            len = ((len & 0x7F) << 8) | usize::from(x);
            i += 1;
        }
        let Some(v) = b.get(i..i + len) else { break };
        out.push((tag, v));
        i += len;
    }
    out
}

fn tag<'a>(items: &[(u16, &'a [u8])], t: u16) -> Option<&'a [u8]> {
    items.iter().find(|x| x.0 == t).map(|x| x.1)
}

fn tag_int(items: &[(u16, &[u8])], t: u16) -> Option<u64> {
    let v = tag(items, t)?;
    if v.is_empty() || v.len() > 8 {
        return None;
    }
    le(v, 0, v.len())
}

/// A disk descriptor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DiskDesc {
    /// Sectors.
    pub sectors: Option<u64>,
    /// Model.
    pub model: Option<String>,
    /// GUID.
    pub guid: Option<String>,
    /// Sectors of the disk's start stored with the backup.
    pub head_sectors: Option<u64>,
}

impl DiskDesc {
    /// Parse.
    pub fn parse(b: &[u8]) -> DiskDesc {
        let t = tlv(b);
        DiskDesc {
            sectors: tag_int(&t, 0x12),
            model: tag(&t, 0x58).map(|v| String::from_utf8_lossy(v).trim().to_string()),
            guid: tag(&t, 0x8006).and_then(guid_le),
            head_sectors: tag_int(&t, 0x07),
        }
    }
}

/// A partition descriptor.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PartDesc {
    /// First sector on the disk.
    pub first_sector: Option<u64>,
    /// Sectors.
    pub sectors: Option<u64>,
    /// Sector size.
    pub sector_size: Option<u64>,
    /// Partition type byte (MBR-style id).
    pub type_byte: Option<u8>,
    /// Partition number on the disk.
    pub number: Option<u64>,
    /// Partition GUID.
    pub guid: Option<String>,
    /// Volume label.
    pub label: Option<String>,
    /// Mount point (`N:\`).
    pub mount: Option<String>,
}

impl PartDesc {
    /// Parse.
    pub fn parse(b: &[u8]) -> PartDesc {
        let t = tlv(b);
        let label = tag(&t, 0xCB).map(|v| {
            let u: Vec<u16> = v
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .take_while(|&c| c != 0)
                .collect();
            String::from_utf16_lossy(&u)
        });
        PartDesc {
            first_sector: tag_int(&t, 0x11),
            sectors: tag_int(&t, 0x12),
            sector_size: tag_int(&t, 0x20),
            type_byte: tag(&t, 0x3C).and_then(|v| v.first().copied()),
            number: tag_int(&t, 0x45),
            guid: tag(&t, 0x6A).and_then(guid_le),
            label: label.filter(|s| !s.is_empty()),
            mount: tag(&t, 0x8022)
                .map(|v| {
                    String::from_utf8_lossy(v)
                        .trim_end_matches('\0')
                        .to_string()
                })
                .filter(|s| !s.is_empty()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptors() {
        // 0x11: 0x8000, 0x12: 0x800000, a long-form length item, 0xCB label.
        let mut b = vec![0x11, 0, 2, 0x00, 0x80, 0x12, 0, 3, 0, 0, 0x80];
        b.extend_from_slice(&[0x66, 0, 0x80, 2, 1, 2]);
        b.extend_from_slice(&[0xCB, 0, 4, b'N', 0, b'T', 0]);
        let p = PartDesc::parse(&b);
        assert_eq!(p.first_sector, Some(0x8000));
        assert_eq!(p.sectors, Some(0x800000));
        assert_eq!(p.label.as_deref(), Some("NT"));
        // Truncated input stops cleanly.
        for n in 0..b.len() {
            let _ = PartDesc::parse(&b[..n]);
            let _ = DiskDesc::parse(&b[..n]);
        }
        assert_eq!(VersionKind::from_flags(0x06), VersionKind::Incremental);
        assert_eq!(VersionKind::from_flags(0x0A), VersionKind::Differential);
        assert_eq!(VersionKind::from_flags(0x0B), VersionKind::BaseCopy);
        assert_eq!(VersionKind::from_flags(0x01), VersionKind::Full);
    }
}
