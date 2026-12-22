// SPDX-License-Identifier: GPL-3.0-or-later
//! Atomic file writes, the library lock and file hashing.
//!
//! Provenance: original code. Atomic replacement relies on `rename(2)`
//! replacing the target in one step (POSIX); the lock on `open(2)` with
//! `O_CREAT | O_EXCL`.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::Result;

fn err(p: &Path, e: impl std::fmt::Display) -> String {
    format!("{}: {e}", p.display())
}

/// Writes `data` to `path` atomically: a temporary file next to it, synced,
/// then renamed over the target. Creates the parent folders.
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let dir = path.parent().ok_or_else(|| err(path, "no parent folder"))?;
    fs::create_dir_all(dir).map_err(|e| err(dir, e))?;
    let name = path
        .file_name()
        .ok_or_else(|| err(path, "no file name"))?
        .to_string_lossy();
    // Unique per process and call, so that two threads of a multi-drive
    // batch never share a temporary file.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(".{name}.tmp-{}-{n}", std::process::id()));
    let write = || -> std::io::Result<()> {
        let mut f = File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()
    };
    if let Err(e) = write() {
        let _ = fs::remove_file(&tmp);
        return Err(err(&tmp, e));
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        err(path, e)
    })
}

/// [`write_atomic`] of pretty JSON with a final newline.
pub fn write_json<T: serde::Serialize>(path: &Path, v: &T) -> Result<()> {
    let mut s = serde_json::to_string_pretty(v).map_err(|e| err(path, e))?;
    s.push('\n');
    write_atomic(path, s.as_bytes())
}

/// Reads and parses a JSON file.
pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let data = fs::read(path).map_err(|e| err(path, e))?;
    serde_json::from_slice(&data).map_err(|e| err(path, e))
}

/// SHA-256 of a file, hex. `stop` is polled between 1 MiB blocks.
pub fn sha256_file(path: &Path, stop: &dyn Fn() -> bool) -> Result<String> {
    let mut f = File::open(path).map_err(|e| err(path, e))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        if stop() {
            return Err("Cancelled".into());
        }
        let n = f.read(&mut buf).map_err(|e| err(path, e))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex(&h.finalize()))
}

/// Lower-case hex.
pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// SHA-256 of bytes, hex.
pub fn sha256(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

/// An exclusive lock on a library, held while it exists: a lock file created
/// with `O_EXCL` holding the owner's process id. A lock whose process is gone
/// (no `/proc/PID`) is taken over.
#[derive(Debug)]
pub struct Lock {
    path: PathBuf,
}

impl Lock {
    pub fn acquire(path: &Path, what: &str) -> Result<Lock> {
        if let Some(d) = path.parent() {
            fs::create_dir_all(d).map_err(|e| err(d, e))?;
        }
        for _ in 0..2 {
            match OpenOptions::new().write(true).create_new(true).open(path) {
                Ok(mut f) => {
                    let _ = writeln!(f, "{} {what}", std::process::id());
                    return Ok(Lock {
                        path: path.to_owned(),
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let text = fs::read_to_string(path).unwrap_or_default();
                    let pid = text.split_whitespace().next().unwrap_or("");
                    let alive = !pid.is_empty()
                        && pid.bytes().all(|b| b.is_ascii_digit())
                        && Path::new("/proc").join(pid).exists();
                    if alive {
                        return Err(format!(
                            "The library is in use by another drivesalvage process ({}). \
                             Wait for it to finish, or delete {} if no other run is active.",
                            text.trim(),
                            path.display()
                        ));
                    }
                    let _ = fs::remove_file(path);
                }
                Err(e) => return Err(err(path, e)),
            }
        }
        Err(err(path, "cannot take the library lock"))
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_replaces_and_leaves_no_temp() {
        let d = std::env::temp_dir().join(format!("ds-arch-fs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let p = d.join("a/b.json");
        write_atomic(&p, b"one").unwrap();
        write_atomic(&p, b"two").unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"two");
        assert_eq!(fs::read_dir(d.join("a")).unwrap().count(), 1);
        let l = Lock::acquire(&d.join("lock"), "test").unwrap();
        assert!(Lock::acquire(&d.join("lock"), "test").is_err());
        drop(l);
        // A stale lock (no such process) is taken over.
        fs::write(d.join("lock"), "999999999 old").unwrap();
        drop(Lock::acquire(&d.join("lock"), "test").unwrap());
        assert_eq!(
            sha256(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        fs::remove_dir_all(d).unwrap();
    }
}
