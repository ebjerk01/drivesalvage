// SPDX-License-Identifier: GPL-3.0-or-later
//! File backups that keep rescued data safe: versioned, deduplicating and
//! verifiable, with optional Reed-Solomon parity and systemd user timers.
//!
//! A **repository** is a folder (on another disk, a NAS mount, ...) with
//! content-defined chunks of the backed-up files, packed into pack files,
//! an index, and one small file per **snapshot**. Unchanged data is stored
//! once, however often it is backed up. Every object is named by its
//! SHA-256, so [`verify`] can read everything back and prove it intact, and
//! packs with parity (`drivesalvage-ecc` sidecars) can be repaired after bit
//! rot. The on-disk format is documented in `docs/FBACKUP-FORMAT.md`; the
//! user guide is `docs/FBACKUP.md`.
//!
//! - [`repo`]: create and open a repository, locks, atomic writes;
//! - [`backup`]: back up folders (globs, one file system, unreadable files
//!   recorded instead of fatal);
//! - [`restore`], [`browse`] (list, ls, diff), [`verify`], [`prune`];
//! - [`job`]: saved backup jobs, their status and their schedules.
//!
//! Provenance: original code. Chunking after the public FastCDC paper (Xia
//! et al., "FastCDC: a Fast and Efficient Content-Defined Chunking Approach
//! for Data Deduplication", USENIX ATC 2016); SHA-256 per FIPS 180-4 (the
//! RustCrypto `sha2` crate); LZ4 block format (lz4_flex) and raw deflate
//! (RFC 1951, flate2/miniz_oxide). Ideas only from the public design
//! documentation of other backup tools; no source code of restic, borg,
//! kopia, duplicacy or rdedup was read.

pub mod backup;
pub mod browse;
pub mod chunker;
pub mod format;
pub mod glob;
pub mod index;
pub mod job;
pub mod pack;
pub mod prune;
pub mod repo;
pub mod restore;
pub mod snapshot;
pub mod source;
pub mod tree;
pub mod verify;

pub use format::Id;
pub use repo::Repo;

/// Errors, in plain words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Reading or writing failed (the message names the file).
    Io(String),
    /// Bad arguments or a request that cannot be done.
    Invalid(String),
    /// Damaged repository data.
    Corrupt(String),
    /// A newer format, or a feature this version does not have.
    Unsupported(String),
    /// Something that should not exist does (and `--force` was not given).
    Exists(String),
    /// Something was not found.
    NotFound(String),
    /// Another backup or prune holds the repository.
    Locked(String),
    /// Stopped by the caller.
    Cancelled,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(s) | Error::Invalid(s) | Error::NotFound(s) | Error::Locked(s) => {
                f.write_str(s)
            }
            Error::Corrupt(s) => write!(f, "damaged repository data: {s}"),
            Error::Unsupported(s) => write!(f, "not supported: {s}"),
            Error::Exists(s) => write!(f, "{s} exists; pass --force to replace it"),
            Error::Cancelled => f.write_str("stopped"),
        }
    }
}

impl std::error::Error for Error {}

impl From<drivesalvage_ecc::Error> for Error {
    fn from(e: drivesalvage_ecc::Error) -> Self {
        match e {
            drivesalvage_ecc::Error::Cancelled => Error::Cancelled,
            other => Error::Io(format!("parity: {other}")),
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// An I/O error about `what` (a path or an object).
pub(crate) fn io_err(what: impl std::fmt::Display, e: std::io::Error) -> Error {
    Error::Io(format!("{what}: {e}"))
}

/// Bytes for people: `1.5 GiB`.
pub fn human_bytes(n: u64) -> String {
    const U: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i + 1 < U.len() {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

#[cfg(test)]
pub(crate) mod testutil {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A fresh directory under the system temp dir, removed on drop.
    pub struct TempDir(PathBuf);

    impl TempDir {
        pub fn new(tag: &str) -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let p = std::env::temp_dir().join(format!(
                "ds-fbackup-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).expect("create temp dir");
            TempDir(p)
        }

        pub fn path(&self) -> &Path {
            &self.0
        }

        pub fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Deterministic pseudo-random bytes (xorshift64*).
    pub fn noise(seed: u64, len: usize) -> Vec<u8> {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut out = Vec::with_capacity(len + 8);
        while out.len() < len {
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            out.extend_from_slice(&x.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes());
        }
        out.truncate(len);
        out
    }
}
