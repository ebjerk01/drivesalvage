// SPDX-License-Identifier: GPL-3.0-or-later
//! Byte sources: member images and devices, windows into them, and the bad
//! areas each one carries.
//!
//! A [`Source`] is random-access and shared (`&self` reads through `pread`),
//! so an assembled array, an LVM logical volume and a window into either are
//! sources too and compose freely (LVM on md, md on partitions, ...).
//!
//! Every source knows which of its bytes hold no rescued data ([`Source::bad`]):
//! for a member image that is the ddrescue mapfile beside it (`IMAGE.map` or
//! the image name with `.map`), for an assembled volume the areas no member
//! (and no parity) can give back. Bytes past a source's end read as zeros and
//! count as bad.
//!
//! Provenance: original code. The meaning of mapfile blocks (only `+` blocks
//! hold rescued data) is from the GNU ddrescue manual, version 1.30, chapter 8,
//! via `drivesalvage-image`.

use std::fs::File;
use std::io;
use std::os::unix::fs::{FileExt, FileTypeExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use drivesalvage_discfs::{BadRanges, ByteRange};
use drivesalvage_image::mapfile::Mapfile;

/// Random access to bytes, shared between threads.
pub trait Source: Send + Sync {
    /// Bytes in the source.
    fn size(&self) -> u64;
    /// Fills `buf` from `off`. Bytes past [`Source::size`] read as zeros. An
    /// error means the bytes could not be read (a device I/O error).
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()>;
    /// Bytes that hold no rescued data (sorted, merged).
    fn bad(&self) -> &BadRanges;
    /// A short name for reports.
    fn name(&self) -> String;
}

/// A shared source.
pub type Shared = Arc<dyn Source>;

/// A member image file or a block device, opened read-only.
pub struct FileSource {
    f: File,
    path: PathBuf,
    size: u64,
    device: bool,
    bad: BadRanges,
    map: Option<PathBuf>,
}

impl std::fmt::Debug for FileSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileSource")
            .field("path", &self.path)
            .field("size", &self.size)
            .finish()
    }
}

/// A mapfile next to `image`: `IMAGE.map`, or the image's name with its
/// extension replaced by `.map`.
pub fn find_map(image: &Path) -> Option<PathBuf> {
    let mut a = image.as_os_str().to_owned();
    a.push(".map");
    [PathBuf::from(a), image.with_extension("map")]
        .into_iter()
        .find(|p| p != image && p.is_file())
}

impl FileSource {
    /// Opens `path` (a regular file or a block device) for reading only. `map`
    /// is its ddrescue mapfile; with `auto_map` one beside the image is used
    /// when none is given. Devices never get a mapfile automatically.
    pub fn open(path: &Path, map: Option<&Path>, auto_map: bool) -> io::Result<FileSource> {
        let m = std::fs::metadata(path)?;
        let device = m.file_type().is_block_device();
        if !m.is_file() && !device {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{} is neither a regular file nor a block device",
                    path.display()
                ),
            ));
        }
        let f = File::open(path)?;
        let size = if device {
            use std::io::{Seek, SeekFrom};
            let mut g = &f;
            g.seek(SeekFrom::End(0))?
        } else {
            m.len()
        };
        let map = match map {
            Some(p) => Some(p.to_path_buf()),
            None if auto_map && !device => find_map(path),
            None => None,
        };
        let bad = match &map {
            Some(p) => {
                let mf = Mapfile::load(p).map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("mapfile {}: {e:?}", p.display()),
                    )
                })?;
                BadRanges::from_mapfile(&mf, 0)
            }
            None => BadRanges::new(),
        };
        Ok(FileSource {
            f,
            path: path.to_path_buf(),
            size,
            device,
            bad,
            map,
        })
    }

    /// The path opened.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether it is a block device.
    pub fn is_device(&self) -> bool {
        self.device
    }

    /// The mapfile used, if any.
    pub fn map(&self) -> Option<&Path> {
        self.map.as_deref()
    }
}

impl Source for FileSource {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        let avail = self.size.saturating_sub(off).min(buf.len() as u64) as usize;
        let mut got = 0;
        while got < avail {
            match self.f.read_at(&mut buf[got..avail], off + got as u64) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        buf[got..].fill(0);
        Ok(())
    }

    fn bad(&self) -> &BadRanges {
        &self.bad
    }

    fn name(&self) -> String {
        self.path.display().to_string()
    }
}

/// Bytes in memory (tests, small fixtures).
pub struct MemSource {
    data: Vec<u8>,
    bad: BadRanges,
    name: String,
}

impl MemSource {
    /// `data` with the bad ranges `bad`.
    pub fn new(name: &str, data: Vec<u8>, bad: BadRanges) -> MemSource {
        MemSource {
            data,
            bad,
            name: name.to_string(),
        }
    }
}

impl Source for MemSource {
    fn size(&self) -> u64 {
        self.data.len() as u64
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        buf.fill(0);
        if off < self.data.len() as u64 {
            let s = off as usize;
            let n = (self.data.len() - s).min(buf.len());
            buf[..n].copy_from_slice(&self.data[s..s + n]);
        }
        Ok(())
    }
    fn bad(&self) -> &BadRanges {
        &self.bad
    }
    fn name(&self) -> String {
        self.name.clone()
    }
}

/// `[start, start + len)` of another source, as a source of its own.
pub struct Window {
    inner: Shared,
    start: u64,
    len: u64,
    bad: BadRanges,
    name: String,
}

impl Window {
    /// A window; bytes of it past the inner source's end are bad.
    pub fn new(inner: Shared, start: u64, len: u64, name: String) -> Window {
        let end = start.saturating_add(len);
        let mut v: Vec<ByteRange> = inner
            .bad()
            .intersect(start, end)
            .into_iter()
            .map(|r| ByteRange::new(r.start - start, r.end - start))
            .collect();
        if end > inner.size() {
            v.push(ByteRange::new(inner.size().saturating_sub(start), len));
        }
        Window {
            inner,
            start,
            len,
            bad: BadRanges::from_ranges(v),
            name,
        }
    }
}

impl Source for Window {
    fn size(&self) -> u64 {
        self.len
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        let avail = self.len.saturating_sub(off).min(buf.len() as u64) as usize;
        self.inner.read_at(self.start + off, &mut buf[..avail])?;
        buf[avail..].fill(0);
        Ok(())
    }
    fn bad(&self) -> &BadRanges {
        &self.bad
    }
    fn name(&self) -> String {
        self.name.clone()
    }
}

/// Another source with more of its bytes marked bad (a member whose rebuild
/// had not finished: the rest of it holds no valid data).
pub struct Masked {
    inner: Shared,
    bad: BadRanges,
}

impl Masked {
    /// `inner` with `extra` bad as well.
    pub fn new(inner: Shared, extra: impl IntoIterator<Item = ByteRange>) -> Masked {
        let mut v: Vec<ByteRange> = inner.bad().ranges().to_vec();
        v.extend(extra);
        Masked {
            bad: BadRanges::from_ranges(v),
            inner,
        }
    }
}

impl Source for Masked {
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        self.inner.read_at(off, buf)
    }
    fn bad(&self) -> &BadRanges {
        &self.bad
    }
    fn name(&self) -> String {
        self.inner.name()
    }
}

/// The bad ranges of `s` inside `[start, end)`, including anything past its
/// end.
pub fn bad_in(s: &dyn Source, start: u64, end: u64) -> Vec<ByteRange> {
    let mut v = s.bad().intersect(start, end.min(s.size()));
    if end > s.size() {
        v.push(ByteRange::new(start.max(s.size()), end));
    }
    v
}

/// A `Read + Seek` view of a source (for the file system readers).
pub struct Reader {
    src: Shared,
    pos: u64,
}

impl Reader {
    /// A reader at byte 0.
    pub fn new(src: Shared) -> Reader {
        Reader { src, pos: 0 }
    }
}

impl io::Read for Reader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let size = self.src.size();
        if self.pos >= size || buf.is_empty() {
            return Ok(0);
        }
        let n = (size - self.pos).min(buf.len() as u64).min(4 << 20) as usize;
        self.src.read_at(self.pos, &mut buf[..n])?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl io::Seek for Reader {
    fn seek(&mut self, to: io::SeekFrom) -> io::Result<u64> {
        let size = self.src.size() as i128;
        let p = match to {
            io::SeekFrom::Start(o) => o as i128,
            io::SeekFrom::End(o) => size + o as i128,
            io::SeekFrom::Current(o) => self.pos as i128 + o as i128,
        };
        if p < 0 || p > u64::MAX as i128 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek before the start of the volume",
            ));
        }
        self.pos = p as u64;
        Ok(self.pos)
    }
}
