// SPDX-License-Identifier: GPL-3.0-or-later
//! Where a backup reads file content from: the local file system, or (in
//! tests) a wrapper that fails reads in given byte ranges like a failing
//! disk does.
//!
//! Provenance: original code. `O_NOATIME` and `O_NOFOLLOW` after open(2).

use std::fs::File;
use std::io;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;

/// An open source file.
pub trait SourceFile: Send {
    /// Reads at `off`; `Ok(0)` at the end.
    fn read_at(&mut self, buf: &mut [u8], off: u64) -> io::Result<usize>;
}

/// Opens source files.
pub trait Source: Sync {
    fn open(&self, path: &Path) -> io::Result<Box<dyn SourceFile>>;
}

/// The local file system. Files are opened without following a symlink
/// that replaced them since they were listed, and without changing their
/// access time where the kernel allows it.
#[derive(Debug, Clone, Copy, Default)]
pub struct LocalFs;

struct Local(File);

impl SourceFile for Local {
    fn read_at(&mut self, buf: &mut [u8], off: u64) -> io::Result<usize> {
        self.0.read_at(buf, off)
    }
}

impl Source for LocalFs {
    fn open(&self, path: &Path) -> io::Result<Box<dyn SourceFile>> {
        let open = |flags| File::options().read(true).custom_flags(flags).open(path);
        // O_NOATIME is only allowed on one's own files.
        let f = match open(libc::O_NOFOLLOW | libc::O_NOATIME) {
            Err(e) if e.raw_os_error() == Some(libc::EPERM) => open(libc::O_NOFOLLOW)?,
            r => r?,
        };
        Ok(Box::new(Local(f)))
    }
}

/// A source whose reads fail with EIO where they touch a bad range of a
/// file (`name`: the file name, `[start, end)` in bytes). For tests and
/// demonstrations of `--skip-unreadable`.
#[derive(Debug, Clone, Default)]
pub struct Faulty {
    pub bad: Vec<(String, u64, u64)>,
    /// File names whose open fails with EACCES.
    pub unopenable: Vec<String>,
}

struct FaultyFile {
    inner: Box<dyn SourceFile>,
    bad: Vec<(u64, u64)>,
}

impl SourceFile for FaultyFile {
    fn read_at(&mut self, buf: &mut [u8], off: u64) -> io::Result<usize> {
        let end = off + buf.len() as u64;
        if self.bad.iter().any(|(s, e)| off < *e && *s < end) {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        self.inner.read_at(buf, off)
    }
}

impl Source for Faulty {
    fn open(&self, path: &Path) -> io::Result<Box<dyn SourceFile>> {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if self.unopenable.contains(&name) {
            return Err(io::Error::from_raw_os_error(libc::EACCES));
        }
        let bad = self
            .bad
            .iter()
            .filter(|(n, _, _)| *n == name)
            .map(|(_, s, e)| (*s, *e))
            .collect();
        Ok(Box::new(FaultyFile {
            inner: LocalFs.open(path)?,
            bad,
        }))
    }
}
