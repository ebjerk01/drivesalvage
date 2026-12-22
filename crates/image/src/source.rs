// SPDX-License-Identifier: GPL-3.0-or-later
//! Read-only sources for the native imaging engine.
//!
//! # Provenance
//!
//! Linux man pages: `open(2)` (`O_RDONLY`, `O_DIRECT` and its alignment rules:
//! buffer, length and offset aligned to the logical block size; `EINVAL` when a
//! filesystem does not support it), `pread(2)` (short reads, `EINTR`), `lseek(2)`
//! (`SEEK_END` gives the size of a block device), `errno(3)` (`ENODEV`, `ENXIO`,
//! `ETIMEDOUT`), `stat(2)` (`st_rdev`) and the kernel's sysfs block ABI
//! (`/sys/dev/block/MAJ:MIN` exists while the device does). GNU ddrescue manual
//! 1.30, chapter 12, "Direct disc access": unaligned domains are read as whole
//! sectors and only the requested part is used. No ddrescue source was read.
//!
//! # A device that goes away
//!
//! A USB disk whose bridge is reset, or that is unplugged, disappears while it is
//! read. [`PreadSource`] reports that as [`ReadError::Gone`] (not as a media
//! error): `ENODEV`/`ENXIO`; a read that ends before the device's size (the
//! kernel dropped the capacity); or an `EIO` after which the device node or its
//! sysfs entry no longer exists or names another device. The engine then stops,
//! or with a [`crate::engine::Reconnect`] waits for the same drive and continues
//! through [`BlockSource::reopen`].
//!
//! # Safety
//!
//! [`BlockSource`] has no write method: the engine cannot ask a source to write.
//! [`PreadSource`] opens its file read-only (`O_RDONLY`, plus `O_DIRECT` when
//! asked) and only ever calls `pread` and `lseek` on it; [`BlockSource::reopen`]
//! opens the new node the same way. Classifying an error only `stat`s the path
//! and checks that a sysfs entry exists.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::safety::{dev_major, dev_minor};

/// Why a read failed.
#[derive(Debug)]
pub enum ReadError {
    /// The medium could not deliver the data (`EIO` and similar). The first
    /// `good` bytes of the buffer were read and are valid; the rest are not. The
    /// engine marks the area as failed and goes on.
    Media {
        /// Bytes at the start of the buffer that were read successfully.
        good: usize,
        /// The error reported.
        error: io::Error,
    },
    /// The read did not finish in time and was aborted (`ETIMEDOUT`; with
    /// `--read-timeout` the kernel aborts reads after that many seconds). Like
    /// [`ReadError::Media`], the first `good` bytes are valid. The engine treats
    /// the area as failed for now and leaves it for a later pass.
    TimedOut {
        /// Bytes at the start of the buffer that were read successfully.
        good: usize,
        /// The error reported.
        error: io::Error,
    },
    /// The device went away (see the module docs). The engine saves the mapfile
    /// and stops, or waits for the same drive when reconnecting is enabled.
    Gone(io::Error),
    /// Anything else: a bad argument, an unexpected end of a file. The engine
    /// saves the mapfile and stops.
    Fatal(io::Error),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReadError::Media { good, error } => {
                write!(f, "read error after {good} good bytes: {error}")
            }
            ReadError::TimedOut { good, error } => {
                write!(f, "read timed out after {good} good bytes: {error}")
            }
            ReadError::Gone(e) => write!(f, "the source went away: {e}"),
            ReadError::Fatal(e) => write!(f, "fatal read error: {e}"),
        }
    }
}

/// Something the engine can read from, never write to.
pub trait BlockSource {
    /// Size in bytes.
    fn size(&self) -> u64;
    /// Logical sector size in bytes: the unit of trimming, scraping and retrying.
    fn sector_size(&self) -> u32;
    /// Fill `buf` from position `pos`. The engine never asks for bytes at or past
    /// [`BlockSource::size`].
    fn read_at(&mut self, pos: u64, buf: &mut [u8]) -> Result<(), ReadError>;
    /// Continue reading from `path`: the same drive, found again after it went
    /// away ([`ReadError::Gone`]). The source opens it read-only and must refuse
    /// it unless it has the same size. The default refuses: most sources cannot
    /// come back.
    fn reopen(&mut self, path: &Path) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("this source cannot be reopened (at {})", path.display()),
        ))
    }
}

/// Whether an errno means the medium failed (the engine marks the area bad and
/// goes on) rather than something fatal.
pub fn is_media_error(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(
            libc::EIO
                | libc::ENODATA
                | libc::EBADMSG
                | libc::EILSEQ
                | libc::ETIMEDOUT
                | libc::EREMOTEIO
        )
    )
}

/// A heap buffer with an aligned window, for `O_DIRECT` (no `unsafe`: the window
/// is found with `align_offset`).
#[derive(Debug, Default)]
struct AlignedBuf {
    raw: Vec<u8>,
    off: usize,
}

impl AlignedBuf {
    fn get(&mut self, len: usize, align: usize) -> &mut [u8] {
        if self.raw.len() < len + align || self.raw.as_ptr().align_offset(align) != self.off {
            self.raw = vec![0u8; len + align];
            self.off = self.raw.as_ptr().align_offset(align);
        }
        &mut self.raw[self.off..self.off + len]
    }
}

/// A regular file or block device read with `pread`.
#[derive(Debug)]
pub struct PreadSource {
    file: File,
    path: PathBuf,
    size: u64,
    sector: u32,
    is_device: bool,
    /// `st_rdev` of the device node opened (0 for a file).
    rdev: u64,
    direct: bool,
    direct_fell_back: Option<String>,
    abuf: AlignedBuf,
}

fn open_ro(path: &Path, direct: bool) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.read(true);
    if direct {
        o.custom_flags(libc::O_DIRECT);
    }
    o.open(path)
}

/// Open read-only, with `O_DIRECT` when asked and accepted: the file, whether
/// it is direct, and why direct access was given up.
fn open_maybe_direct(path: &Path, direct: bool) -> io::Result<(File, bool, Option<String>)> {
    match open_ro(path, direct) {
        Ok(f) => Ok((f, direct, None)),
        Err(e) if direct && e.raw_os_error() == Some(libc::EINVAL) => Ok((
            open_ro(path, false)?,
            false,
            Some(format!(
                "O_DIRECT refused at open ({e}); using the page cache"
            )),
        )),
        Err(e) => Err(e),
    }
}

impl PreadSource {
    /// Open `path` read-only. `sector_size` is the logical sector size (the CLI
    /// reads it from sysfs for devices; 512 for image files). With `direct`, the
    /// file is opened with `O_DIRECT` and read through a sector-aligned buffer;
    /// when the filesystem refuses `O_DIRECT` (`EINVAL`), or the first direct
    /// read fails with `EINVAL`, it falls back to the page cache and says so in
    /// [`PreadSource::direct_fallback`].
    ///
    /// Anything but a regular file or a block device is refused before opening.
    pub fn open(path: &Path, sector_size: u32, direct: bool) -> io::Result<Self> {
        if sector_size == 0 || !sector_size.is_power_of_two() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("sector size {sector_size} is not a power of two"),
            ));
        }
        let meta = std::fs::metadata(path)?;
        let ft = meta.file_type();
        let is_device = ft.is_block_device();
        if !is_device && !ft.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a regular file or block device", path.display()),
            ));
        }
        let (file, direct, fell_back) = open_maybe_direct(path, direct)?;
        let size = if is_device {
            (&file).seek(SeekFrom::End(0))?
        } else {
            file.metadata()?.len()
        };
        Ok(PreadSource {
            file,
            path: path.to_path_buf(),
            size,
            sector: sector_size,
            is_device,
            rdev: if is_device { meta.rdev() } else { 0 },
            direct,
            direct_fell_back: fell_back,
            abuf: AlignedBuf::default(),
        })
    }

    /// The path opened.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the source is a block device.
    pub fn is_device(&self) -> bool {
        self.is_device
    }

    /// Whether reads currently bypass the page cache.
    pub fn is_direct(&self) -> bool {
        self.direct
    }

    /// Why direct access was given up, if it was requested and then dropped.
    pub fn direct_fallback(&self) -> Option<&str> {
        self.direct_fell_back.as_deref()
    }

    /// Whether the device node still names the device that was opened: the path
    /// is a block device with the same number and its sysfs entry exists.
    fn still_present(&self) -> bool {
        let same_node = fs::metadata(&self.path)
            .is_ok_and(|m| m.file_type().is_block_device() && m.rdev() == self.rdev);
        let sys = Path::new("/sys/dev/block");
        // Without a mounted sysfs, trust the node alone.
        let in_sysfs = !sys.is_dir()
            || sys
                .join(format!("{}:{}", dev_major(self.rdev), dev_minor(self.rdev)))
                .exists();
        same_node && in_sysfs
    }

    /// The [`ReadError`] for an errno after `good` valid bytes.
    fn classify(&self, e: io::Error, good: usize) -> ReadError {
        let code = e.raw_os_error();
        if self.is_device && matches!(code, Some(libc::ENODEV | libc::ENXIO)) {
            return ReadError::Gone(e);
        }
        if code == Some(libc::ETIMEDOUT) {
            return ReadError::TimedOut { good, error: e };
        }
        if is_media_error(&e) {
            if self.is_device && !self.still_present() {
                return ReadError::Gone(io::Error::new(
                    e.kind(),
                    format!("{e}; {} is gone", self.path.display()),
                ));
            }
            return ReadError::Media { good, error: e };
        }
        ReadError::Fatal(e)
    }

    /// A read that returned 0 bytes at `at`, before the end.
    fn ended_early(&self, at: u64) -> ReadError {
        let e = io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!(
                "{} ended at byte {at} (expected {} bytes); did the device go away?",
                self.path.display(),
                self.size
            ),
        );
        if self.is_device {
            ReadError::Gone(e)
        } else {
            ReadError::Fatal(e)
        }
    }

    fn read_buffered(&self, pos: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        let mut done = 0;
        while done < buf.len() {
            match self.file.read_at(&mut buf[done..], pos + done as u64) {
                Ok(0) => return Err(self.ended_early(pos + done as u64)),
                Ok(n) => done += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(self.classify(e, done)),
            }
        }
        Ok(())
    }

    /// Read whole aligned sectors covering `[pos, pos + len)` into the aligned
    /// buffer and copy the requested part out.
    fn read_direct(&mut self, pos: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        let ss = u64::from(self.sector);
        let a0 = pos / ss * ss;
        let a1 = (pos + buf.len() as u64).div_ceil(ss) * ss;
        let len = usize::try_from(a1 - a0).map_err(|_| {
            ReadError::Fatal(io::Error::new(
                io::ErrorKind::InvalidInput,
                "read too large",
            ))
        })?;
        let align = (self.sector as usize).max(4096);
        let lead = (pos - a0) as usize;
        let want = buf.len();
        let size = self.size;
        let mut abuf = std::mem::take(&mut self.abuf);
        let window = abuf.get(len, align);
        let mut done = 0usize;
        let mut result = Ok(());
        while done < len {
            match self.file.read_at(&mut window[done..], a0 + done as u64) {
                // Past the end of a file whose size is not a sector multiple.
                Ok(0) if a0 + done as u64 >= size => {
                    window[done..].fill(0);
                    break;
                }
                Ok(0) => {
                    result = Err(self.ended_early(a0 + done as u64));
                    break;
                }
                Ok(n) => done += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    result = Err(self.classify(e, done.saturating_sub(lead).min(want)));
                    break;
                }
            }
        }
        let usable = match &result {
            Ok(()) => want,
            Err(ReadError::Media { good, .. } | ReadError::TimedOut { good, .. }) => *good,
            Err(ReadError::Gone(_) | ReadError::Fatal(_)) => 0,
        };
        buf[..usable].copy_from_slice(&window[lead..lead + usable]);
        self.abuf = abuf;
        result
    }
}

impl AsFd for PreadSource {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}

impl BlockSource for PreadSource {
    fn size(&self) -> u64 {
        self.size
    }

    fn sector_size(&self) -> u32 {
        self.sector
    }

    fn read_at(&mut self, pos: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        if !self.direct {
            return self.read_buffered(pos, buf);
        }
        match self.read_direct(pos, buf) {
            Err(ReadError::Fatal(e)) if e.raw_os_error() == Some(libc::EINVAL) => {
                // The device or filesystem does not take these direct reads
                // (wrong sector size, or no O_DIRECT support): reopen read-only
                // through the page cache and carry on.
                self.file = open_ro(&self.path, false).map_err(ReadError::Fatal)?;
                self.direct = false;
                self.direct_fell_back = Some(format!(
                    "direct read failed with EINVAL ({e}); using the page cache"
                ));
                self.read_buffered(pos, buf)
            }
            r => r,
        }
    }

    /// Open `path` read-only in place of the device that went away. Refused
    /// unless it is a block device of the same size.
    fn reopen(&mut self, path: &Path) -> io::Result<()> {
        if !self.is_device {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "only a block-device source can be reopened",
            ));
        }
        let meta = fs::metadata(path)?;
        if !meta.file_type().is_block_device() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a block device", path.display()),
            ));
        }
        let (file, direct, fell_back) = open_maybe_direct(path, self.direct)?;
        let size = (&file).seek(SeekFrom::End(0))?;
        if size != self.size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} has {size} bytes, the source had {}",
                    path.display(),
                    self.size
                ),
            ));
        }
        self.file = file;
        self.path = path.to_path_buf();
        self.rdev = meta.rdev();
        self.direct = direct;
        if fell_back.is_some() {
            self.direct_fell_back = fell_back;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligned_window() {
        let mut b = AlignedBuf::default();
        for (len, align) in [(512, 4096), (8192, 4096), (100, 512), (4096, 65536)] {
            let s = b.get(len, align);
            assert_eq!(s.len(), len);
            assert_eq!(s.as_ptr() as usize % align, 0);
        }
    }

    #[test]
    fn media_errnos() {
        assert!(is_media_error(&io::Error::from_raw_os_error(libc::EIO)));
        assert!(is_media_error(&io::Error::from_raw_os_error(libc::ENODATA)));
        assert!(!is_media_error(&io::Error::from_raw_os_error(libc::ENODEV)));
        assert!(!is_media_error(&io::Error::from_raw_os_error(libc::EINVAL)));
        assert!(!is_media_error(&io::Error::other("x")));
    }
}
