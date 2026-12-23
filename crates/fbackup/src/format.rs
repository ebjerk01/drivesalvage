// SPDX-License-Identifier: GPL-3.0-or-later
//! Object ids, constants of the repository format and small byte helpers.
//!
//! Provenance: original code; the format is our own and documented in
//! `docs/FBACKUP-FORMAT.md`. SHA-256 per FIPS 180-4 (RustCrypto `sha2`).

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};

/// Repository format version written by this code.
pub const VERSION: u16 = 1;
/// The `format` field of `config.json`.
pub const REPO_FORMAT: &str = "drivesalvage-fbackup";
/// The `format` field of a snapshot file.
pub const SNAPSHOT_FORMAT: &str = "drivesalvage-fbackup-snapshot";
/// Largest blob (uncompressed or stored) any reader accepts: a bound on
/// memory for hostile input.
pub const MAX_BLOB: u32 = 256 << 20;
/// Largest snapshot file a reader accepts.
pub const MAX_SNAPSHOT_FILE: u64 = 64 << 20;
/// Flag bits reserved for future features (encryption). A reader refuses
/// any flag it does not know.
pub const KNOWN_FLAGS: u16 = 0;
/// Snapshot flag (bit 1): some files of the snapshot carry a hard link
/// group (`link` in their folder listing). Readers that do not know it
/// refuse the snapshot instead of restoring the links as separate files
/// without saying so. Snapshots without hard links keep the flag clear.
pub const SNAPSHOT_HARDLINKS: u16 = 0x0002;
/// Flags a reader of this version accepts in a snapshot file.
pub const SNAPSHOT_KNOWN_FLAGS: u16 = KNOWN_FLAGS | SNAPSHOT_HARDLINKS;

/// A SHA-256 object id.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Id(pub [u8; 32]);

impl Id {
    /// The SHA-256 of `data`.
    pub fn of(data: &[u8]) -> Id {
        Id(Sha256::digest(data).into())
    }

    pub fn hex(&self) -> String {
        hex(&self.0)
    }

    /// The first 8 hex digits, as shown to people.
    pub fn short(&self) -> String {
        hex(&self.0[..4])
    }

    /// Parses 64 hex digits.
    pub fn parse(s: &str) -> Option<Id> {
        let b = unhex(s)?;
        Some(Id(b.try_into().ok()?))
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.hex())
    }
}

impl fmt::Debug for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Id({})", self.short())
    }
}

impl Serialize for Id {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.hex())
    }
}

impl<'de> Deserialize<'de> for Id {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Id, D::Error> {
        let s = String::deserialize(d)?;
        Id::parse(&s).ok_or_else(|| serde::de::Error::custom("not a 64-digit hex id"))
    }
}

/// Lower-case hex.
pub fn hex(b: &[u8]) -> String {
    const D: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push(char::from(D[usize::from(x >> 4)]));
        s.push(char::from(D[usize::from(x & 15)]));
    }
    s
}

/// Parses hex (either case); `None` for anything else.
pub fn unhex(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    if !b.len().is_multiple_of(2) {
        return None;
    }
    let v = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    b.chunks(2)
        .map(|p| Some(v(p[0])? << 4 | v(p[1])?))
        .collect()
}

/// Little-endian readers over a slice that never panic.
pub(crate) struct Le<'a> {
    pub b: &'a [u8],
    pub pos: usize,
}

impl<'a> Le<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Le { b, pos: 0 }
    }

    pub fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let s = self.b.get(self.pos..end)?;
        self.pos = end;
        Some(s)
    }

    pub fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    pub fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }

    pub fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    pub fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    pub fn id(&mut self) -> Option<Id> {
        Some(Id(self.take(32)?.try_into().ok()?))
    }
}

/// Now, nanoseconds since the Unix epoch (UTC).
pub fn now_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}

/// RFC 3339 (UTC, seconds) of a nanosecond time.
pub fn rfc3339(ns: i64) -> String {
    jiff::Timestamp::from_nanosecond(i128::from(ns))
        .map(|t| t.strftime("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(|_| "?".into())
}

/// Local date and time of a nanosecond time, for people (`2026-12-23 14:05`).
pub fn local_time(ns: i64) -> String {
    jiff::Timestamp::from_nanosecond(i128::from(ns))
        .map(|t| {
            t.to_zoned_datetime(jiff::tz::TimeZone::system())
                .strftime("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|_| "?".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_hex() {
        let id = Id::of(b"abc");
        assert_eq!(
            id.hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(Id::parse(&id.hex()), Some(id));
        assert_eq!(Id::parse(&id.hex().to_uppercase()), Some(id));
        assert_eq!(id.short(), "ba7816bf");
        assert!(Id::parse("ba78").is_none());
        assert!(Id::parse(&"zz".repeat(32)).is_none());
        assert!(unhex("abc").is_none());
        let j = serde_json::to_string(&id).unwrap();
        assert_eq!(serde_json::from_str::<Id>(&j).unwrap(), id);
        assert!(serde_json::from_str::<Id>("\"00\"").is_err());
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn le_reader_never_panics() {
        let mut r = Le::new(&[1, 2, 3]);
        assert_eq!(r.u16(), Some(0x0201));
        assert_eq!(r.u16(), None);
        assert_eq!(r.u8(), Some(3));
        assert_eq!(r.take(usize::MAX), None);
    }
}
