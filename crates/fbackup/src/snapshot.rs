// SPDX-License-Identifier: GPL-3.0-or-later
//! Snapshot files: one small JSON file per backup run, naming the root tree
//! and what was backed up, when and how it went. Named by the SHA-256 of
//! the file. See docs/FBACKUP-FORMAT.md, "Snapshots".
//!
//! Provenance: original code; our own format.

use serde::{Deserialize, Serialize};

use crate::format::{SNAPSHOT_FORMAT, SNAPSHOT_KNOWN_FLAGS, VERSION};
use crate::{Error, Id, Result};

/// At most this many source errors are kept in a snapshot (the total is
/// counted).
pub const MAX_ERRORS: usize = 1000;

/// Something in the source that could not be backed up (completely).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceError {
    pub path: String,
    pub error: String,
    /// Bytes of the file that could not be read (stored as zeros).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unreadable_bytes: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Counters of one run.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Stats {
    pub files: u64,
    pub dirs: u64,
    pub symlinks: u64,
    pub others: u64,
    /// Bytes in all files of the snapshot.
    pub bytes: u64,
    /// Files new since the parent snapshot, changed, and unchanged (not
    /// read again).
    pub files_new: u64,
    pub files_changed: u64,
    pub files_unchanged: u64,
    /// Bytes read from the source.
    pub bytes_read: u64,
    /// Bytes that could not be read (stored as zeros).
    pub bytes_unreadable: u64,
    /// Blobs (chunks and listings) added to the repository, and found
    /// already there.
    pub blobs_new: u64,
    pub blobs_known: u64,
    /// Bytes of new data before and after compression.
    pub bytes_new: u64,
    pub bytes_stored: u64,
    pub packs_written: u64,
    /// Files recorded as another name of a file already backed up in this
    /// run (a hard link group); not read again.
    pub files_linked: u64,
    /// Folders on other file systems left empty (one file system).
    pub mounts_skipped: u64,
    pub excluded: u64,
    pub vanished: u64,
    pub seconds: f64,
}

/// One backup.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub format: String,
    pub version: u16,
    #[serde(default)]
    pub flags: u16,
    /// When the run started (RFC 3339, UTC) and the same in nanoseconds.
    pub time: String,
    pub time_ns: i64,
    #[serde(default)]
    pub hostname: String,
    #[serde(default)]
    pub username: String,
    /// The source folders and files, absolute.
    pub paths: Vec<String>,
    /// The root listing: one entry per source.
    pub tree: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Everything was read; `false` when some files or parts were not.
    pub complete: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<SourceError>,
    #[serde(default)]
    pub errors_total: u64,
    #[serde(default)]
    pub stats: Stats,
}

impl Snapshot {
    pub fn new(time_ns: i64, paths: Vec<String>, tree: Id) -> Snapshot {
        Snapshot {
            format: SNAPSHOT_FORMAT.into(),
            version: VERSION,
            flags: 0,
            time: crate::format::rfc3339(time_ns),
            time_ns,
            hostname: hostname(),
            username: username(),
            paths,
            tree,
            parent: None,
            job: None,
            tags: Vec::new(),
            complete: true,
            errors: Vec::new(),
            errors_total: 0,
            stats: Stats::default(),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut v = serde_json::to_vec_pretty(self).unwrap_or_default();
        v.push(b'\n');
        v
    }

    /// Parses and checks a snapshot file; `name`: the id its file name says.
    pub fn decode(b: &[u8], name: Option<&Id>) -> Result<Snapshot> {
        if name.is_some_and(|n| *n != Id::of(b)) {
            return Err(Error::Corrupt(
                "snapshot file: content does not match its name".into(),
            ));
        }
        let s: Snapshot =
            serde_json::from_slice(b).map_err(|e| Error::Corrupt(format!("snapshot file: {e}")))?;
        if s.format != SNAPSHOT_FORMAT {
            return Err(Error::Corrupt("not a snapshot file".into()));
        }
        if s.version != VERSION {
            return Err(Error::Unsupported(format!(
                "snapshot format version {}",
                s.version
            )));
        }
        if s.flags & !SNAPSHOT_KNOWN_FLAGS != 0 {
            return Err(Error::Unsupported(format!(
                "snapshot flags {:#06x}",
                s.flags
            )));
        }
        Ok(s)
    }

    /// The source a root entry came from (by position).
    pub fn label(&self) -> String {
        let mut s = self.paths.join(", ");
        if let Some(j) = &self.job {
            s = format!("job {j}: {s}");
        }
        s
    }
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .or_else(|_| std::fs::read_to_string("/etc/hostname"))
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

fn username() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_damage() {
        let mut s = Snapshot::new(1_700_000_000_000_000_000, vec!["/a".into()], Id::of(b"t"));
        s.errors.push(SourceError {
            path: "/a/x".into(),
            error: "Input/output error".into(),
            unreadable_bytes: 4096,
        });
        let b = s.encode();
        let id = Id::of(&b);
        assert_eq!(Snapshot::decode(&b, Some(&id)).unwrap(), s);
        let mut x = b.clone();
        x[10] ^= 1;
        assert!(Snapshot::decode(&x, Some(&id)).is_err());
        let mut v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        v["flags"] = 1.into();
        assert!(matches!(
            Snapshot::decode(&serde_json::to_vec(&v).unwrap(), None),
            Err(Error::Unsupported(_))
        ));
        // Hard link groups are known; any other new flag is refused.
        v["flags"] = crate::format::SNAPSHOT_HARDLINKS.into();
        assert!(Snapshot::decode(&serde_json::to_vec(&v).unwrap(), None).is_ok());
        v["flags"] = 4.into();
        assert!(matches!(
            Snapshot::decode(&serde_json::to_vec(&v).unwrap(), None),
            Err(Error::Unsupported(_))
        ));
        for n in 0..b.len() {
            let _ = Snapshot::decode(&b[..n], None);
        }
    }
}
