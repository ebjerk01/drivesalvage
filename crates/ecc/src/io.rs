// SPDX-License-Identifier: GPL-3.0-or-later
//! File access, block bitmaps, mapfile erasures, the chunked image digest,
//! progress and cancellation.
//!
//! Provenance: original code. Mapfile semantics from the public GNU ddrescue
//! manual 1.30, chapter 8 (through `drivesalvage-image`).

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use drivesalvage_image::{BlockStatus, Mapfile};
use sha2::{Digest, Sha256};

use crate::Error;

/// Bytes per digest chunk.
pub const DIGEST_CHUNK: u64 = 16 << 20;

/// Read as much of `buf` as the file holds at `off`; returns the bytes read
/// (less than `buf.len()` only at end of file). The rest of `buf` is zeroed.
pub fn read_full_at(f: &File, buf: &mut [u8], off: u64) -> io::Result<usize> {
    let mut done = 0;
    while done < buf.len() {
        match f.read_at(&mut buf[done..], off + done as u64) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    buf[done..].fill(0);
    Ok(done)
}

/// Write all of `buf` at `off`.
pub fn write_full_at(f: &File, buf: &[u8], off: u64) -> io::Result<()> {
    f.write_all_at(buf, off)
}

/// A fixed-size bit set over block indices.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Bitmap {
    words: Vec<u64>,
    len: u64,
}

impl Bitmap {
    /// All clear, `len` bits.
    pub fn new(len: u64) -> Bitmap {
        Bitmap {
            words: vec![0; len.div_ceil(64) as usize],
            len,
        }
    }

    /// Number of bits.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether there are no bits.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Bit `i` (false beyond the end).
    pub fn get(&self, i: u64) -> bool {
        i < self.len && self.words[(i / 64) as usize] >> (i % 64) & 1 == 1
    }

    /// Set bit `i` (ignored beyond the end).
    pub fn set(&mut self, i: u64) {
        if i < self.len {
            self.words[(i / 64) as usize] |= 1 << (i % 64);
        }
    }

    /// Clear bit `i`.
    pub fn clear(&mut self, i: u64) {
        if i < self.len {
            self.words[(i / 64) as usize] &= !(1 << (i % 64));
        }
    }

    /// Set bits `[a, b)`.
    pub fn set_range(&mut self, a: u64, b: u64) {
        for i in a..b.min(self.len) {
            self.set(i);
        }
    }

    /// Bits set.
    pub fn count(&self) -> u64 {
        self.words.iter().map(|w| u64::from(w.count_ones())).sum()
    }

    /// Set bits in ascending order.
    pub fn iter(&self) -> impl Iterator<Item = u64> + '_ {
        self.words.iter().enumerate().flat_map(|(wi, &w)| {
            let mut w = w;
            std::iter::from_fn(move || {
                if w == 0 {
                    return None;
                }
                let t = u64::from(w.trailing_zeros());
                w &= w - 1;
                Some(wi as u64 * 64 + t)
            })
        })
    }

    /// OR another bitmap of the same length into this one.
    pub fn or(&mut self, o: &Bitmap) {
        for (a, b) in self.words.iter_mut().zip(&o.words) {
            *a |= b;
        }
    }

    /// Set bits as `[first, end)` ranges.
    pub fn ranges(&self) -> Vec<(u64, u64)> {
        let mut out: Vec<(u64, u64)> = Vec::new();
        for i in self.iter() {
            match out.last_mut() {
                Some(r) if r.1 == i => r.1 = i + 1,
                _ => out.push((i, i + 1)),
            }
        }
        out
    }
}

/// Blocks of an image file that a GNU ddrescue mapfile does not mark finished
/// (`+`), plus blocks outside the mapfile's domain. Block `i` occupies file bytes
/// `[(i - first_block) * b, ...)`, clipped to `data_bytes` for the last block;
/// blocks before `first_block` are erased.
pub fn erasures_from_mapfile(
    map: &Mapfile,
    block_size: u64,
    blocks: u64,
    data_bytes: u64,
    first_block: i64,
) -> Bitmap {
    let mut bad = Bitmap::new(blocks);
    // Blocks whose bytes are all inside finished blocks are good.
    let byte_range = |i: u64| -> Option<(u64, u64)> {
        let fb = i as i64 - first_block;
        if fb < 0 {
            return None;
        }
        let start = i * block_size;
        let end = ((i + 1) * block_size).min(data_bytes);
        let off = fb as u64 * block_size;
        Some((off, off + (end - start)))
    };
    let mut bi = 0usize;
    for i in 0..blocks {
        let Some((a, b)) = byte_range(i) else {
            bad.set(i);
            continue;
        };
        while bi < map.blocks.len() && map.blocks[bi].end() <= a {
            bi += 1;
        }
        let mut covered = a;
        let mut j = bi;
        let mut ok = true;
        while j < map.blocks.len() && map.blocks[j].pos < b {
            let blk = &map.blocks[j];
            if blk.pos > covered || blk.status != BlockStatus::Finished {
                ok = false;
                break;
            }
            covered = blk.end();
            j += 1;
        }
        if !ok || covered < b {
            bad.set(i);
        }
    }
    bad
}

/// Progress of a long operation.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Progress {
    /// Phase name: `digest`, `encode`, `scan`, `repair`, `copy`, `write`.
    pub phase: &'static str,
    /// Units done.
    pub done: u64,
    /// Units in the phase.
    pub total: u64,
    /// What a unit is: `bytes` or `rows`.
    pub unit: &'static str,
}

/// Progress reporting and cancellation for long operations.
#[derive(Clone, Copy, Default)]
pub struct Control<'a> {
    /// Set to stop; the operation returns [`Error::Cancelled`] and removes
    /// partial outputs.
    pub cancel: Option<&'a AtomicBool>,
    /// Called from worker threads now and then.
    pub progress: Option<&'a (dyn Fn(&Progress) + Sync)>,
    /// Worker threads; 0 = one per CPU.
    pub threads: usize,
}

impl Control<'_> {
    /// Error if cancelled.
    pub fn check(&self) -> Result<(), Error> {
        match self.cancel {
            Some(c) if c.load(Ordering::Relaxed) => Err(Error::Cancelled),
            _ => Ok(()),
        }
    }

    /// Worker threads to use.
    pub fn workers(&self) -> usize {
        if self.threads > 0 {
            return self.threads.min(256);
        }
        std::thread::available_parallelism().map_or(4, |n| n.get())
    }

    /// Report progress.
    pub fn report(&self, phase: &'static str, done: u64, total: u64, unit: &'static str) {
        if let Some(p) = self.progress {
            p(&Progress {
                phase,
                done,
                total,
                unit,
            });
        }
    }
}

/// A progress counter shared by workers; reports at most every `step` units.
pub struct Counter<'a> {
    ctl: Control<'a>,
    phase: &'static str,
    unit: &'static str,
    total: u64,
    done: AtomicU64,
    next: AtomicU64,
    step: u64,
}

impl<'a> Counter<'a> {
    /// A counter for `total` units.
    pub fn new(ctl: Control<'a>, phase: &'static str, unit: &'static str, total: u64) -> Self {
        let step = (total / 200).max(1);
        ctl.report(phase, 0, total, unit);
        Counter {
            ctl,
            phase,
            unit,
            total,
            done: AtomicU64::new(0),
            next: AtomicU64::new(step),
            step,
        }
    }

    /// Add `n` units.
    pub fn add(&self, n: u64) {
        let d = self.done.fetch_add(n, Ordering::Relaxed) + n;
        let next = self.next.load(Ordering::Relaxed);
        // The final value is reported once, by `finish`.
        if d >= next
            && d < self.total
            && self
                .next
                .compare_exchange(next, d + self.step, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            self.ctl
                .report(self.phase, d.min(self.total), self.total, self.unit);
        }
    }

    /// Final report.
    pub fn finish(&self) {
        self.ctl.report(
            self.phase,
            self.done.load(Ordering::Relaxed),
            self.total,
            self.unit,
        );
    }
}

/// Combine per-chunk SHA-256 digests into the image digest.
pub fn combine_digest(chunks: &[[u8; 32]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for c in chunks {
        h.update(c);
    }
    h.finalize().into()
}

/// SHA-256 of a byte slice.
pub fn sha256(b: &[u8]) -> [u8; 32] {
    Sha256::digest(b).into()
}

/// The image digest of a file region of `len` bytes starting at file offset `off`,
/// computed in parallel; with `copy_to`, the bytes are also written there at the
/// same offset. `None` if the file is shorter.
pub fn file_digest(
    f: &File,
    off: u64,
    len: u64,
    copy_to: Option<&File>,
    ctl: &Control,
) -> Result<Option<[u8; 32]>, Error> {
    let chunks = len.div_ceil(DIGEST_CHUNK);
    let mut out = vec![[0u8; 32]; chunks as usize];
    let next = AtomicU64::new(0);
    let short = AtomicBool::new(false);
    let phase = if copy_to.is_some() { "copy" } else { "digest" };
    let counter = Counter::new(*ctl, phase, "bytes", len);
    let workers = ctl.workers().min(chunks.max(1) as usize);
    type Chunks = Vec<(u64, [u8; 32])>;
    let results: Vec<Result<Chunks, Error>> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..workers)
            .map(|_| {
                s.spawn(|| -> Result<Chunks, Error> {
                    let mut buf = vec![0u8; DIGEST_CHUNK as usize];
                    let mut mine = Vec::new();
                    loop {
                        ctl.check()?;
                        let c = next.fetch_add(1, Ordering::Relaxed);
                        if c >= chunks || short.load(Ordering::Relaxed) {
                            return Ok(mine);
                        }
                        let a = c * DIGEST_CHUNK;
                        let n = (len - a).min(DIGEST_CHUNK) as usize;
                        let got = read_full_at(f, &mut buf[..n], off + a)
                            .map_err(|e| Error::Io(format!("read: {e}")))?;
                        if got < n {
                            short.store(true, Ordering::Relaxed);
                            return Ok(mine);
                        }
                        if let Some(dst) = copy_to {
                            write_full_at(dst, &buf[..n], off + a)
                                .map_err(|e| Error::Io(format!("write: {e}")))?;
                        }
                        mine.push((c, sha256(&buf[..n])));
                        counter.add(n as u64);
                    }
                })
            })
            .collect();
        hs.into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(Error::Io("worker panicked".into())))
            })
            .collect()
    });
    for r in results {
        for (c, d) in r? {
            out[c as usize] = d;
        }
    }
    counter.finish();
    if short.load(Ordering::Relaxed) {
        return Ok(None);
    }
    Ok(Some(combine_digest(&out)))
}

/// `stat` an input and require a regular file.
pub fn regular_input(what: &str, path: &Path) -> Result<fs::Metadata, Error> {
    let m = fs::metadata(path)
        .map_err(|e| Error::Io(format!("cannot open {what} {}: {e}", path.display())))?;
    if !m.is_file() {
        return Err(Error::Invalid(format!(
            "{what} {} is not a regular file (devices are not accepted; read the disc to an image first)",
            path.display()
        )));
    }
    Ok(m)
}

/// Open an input read-only after checking it is a regular file.
pub fn open_input(what: &str, path: &Path) -> Result<(File, u64), Error> {
    let m = regular_input(what, path)?;
    let f = File::open(path)
        .map_err(|e| Error::Io(format!("cannot open {what} {}: {e}", path.display())))?;
    Ok((f, m.len()))
}

/// An output written to a temporary file next to its final path and moved into
/// place by [`NewFile::commit`]; dropped uncommitted, the temporary is removed.
pub struct NewFile {
    /// The open temporary file.
    pub file: File,
    tmp: PathBuf,
    path: PathBuf,
    overwrite: bool,
    done: bool,
}

impl NewFile {
    /// Create the temporary for `path`. Fails at once if `path` exists and
    /// `overwrite` is false, or if `path` exists and is not a regular file.
    pub fn create(path: &Path, overwrite: bool) -> Result<NewFile, Error> {
        match fs::symlink_metadata(path) {
            Ok(m) if !overwrite => {
                let _ = m;
                return Err(Error::Exists(path.display().to_string()));
            }
            Ok(m) if !m.is_file() => {
                return Err(Error::Invalid(format!(
                    "{} exists and is not a regular file; refusing to replace it",
                    path.display()
                )))
            }
            _ => {}
        }
        let name = path
            .file_name()
            .ok_or_else(|| Error::Invalid(format!("{} does not name a file", path.display())))?;
        let tmp = path.with_file_name(format!(
            ".{}.tmp-{}",
            name.to_string_lossy(),
            std::process::id()
        ));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| Error::Io(format!("cannot create {}: {e}", tmp.display())))?;
        Ok(NewFile {
            file,
            tmp,
            path: path.to_path_buf(),
            overwrite,
            done: false,
        })
    }

    /// Sync and move into place (never replacing an existing file unless
    /// `overwrite`).
    pub fn commit(mut self) -> Result<(), Error> {
        self.file
            .sync_all()
            .map_err(|e| Error::Io(format!("cannot sync {}: {e}", self.tmp.display())))?;
        if self.overwrite {
            fs::rename(&self.tmp, &self.path)
        } else {
            fs::hard_link(&self.tmp, &self.path).and_then(|()| fs::remove_file(&self.tmp))
        }
        .map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                Error::Exists(self.path.display().to_string())
            } else {
                Error::Io(format!("cannot create {}: {e}", self.path.display()))
            }
        })?;
        self.done = true;
        if let Some(dir) = self.path.parent() {
            let dir = if dir.as_os_str().is_empty() {
                Path::new(".")
            } else {
                dir
            };
            if let Ok(d) = File::open(dir) {
                let _ = d.sync_all();
            }
        }
        Ok(())
    }
}

impl Drop for NewFile {
    fn drop(&mut self) {
        if !self.done {
            let _ = fs::remove_file(&self.tmp);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivesalvage_image::Mapfile;

    #[test]
    fn bitmap_ops() {
        let mut b = Bitmap::new(130);
        b.set(0);
        b.set_range(63, 66);
        b.set(129);
        b.set(500);
        assert_eq!(b.count(), 5);
        assert_eq!(b.iter().collect::<Vec<_>>(), vec![0, 63, 64, 65, 129]);
        assert_eq!(b.ranges(), vec![(0, 1), (63, 66), (129, 130)]);
        b.clear(64);
        assert!(!b.get(64) && b.get(65) && !b.get(1000));
    }

    #[test]
    fn mapfile_erasures() {
        let text = "0x0 + 1\n0x0 0x1000 +\n0x1000 0x800 -\n0x1800 0x1000 +\n0x2800 0x400 ?\n";
        let map = Mapfile::parse(text).unwrap();
        // 2048-byte blocks: 0,1 good; 2 bad; 3,4 good; 5 half untried; 6.. outside.
        let bad = erasures_from_mapfile(&map, 2048, 8, 8 * 2048, 0);
        assert_eq!(bad.iter().collect::<Vec<_>>(), vec![2, 5, 6, 7]);
        // With the image starting at block 1, block 0 is not in the file.
        let bad = erasures_from_mapfile(&map, 2048, 4, 4 * 2048, 1);
        assert_eq!(bad.iter().collect::<Vec<_>>(), vec![0, 3]);
        // A short last block only needs its own bytes.
        let bad = erasures_from_mapfile(&map, 2048, 2, 2048 + 100, 0);
        assert_eq!(bad.count(), 0);
    }
}
