// SPDX-License-Identifier: GPL-3.0-or-later
//! The input: a file (or bytes) plus what is known to be missing from it.
//!
//! Two kinds of damage are modelled, both as holes in a virtual byte space:
//!
//! - ranges of the file a GNU ddrescue mapfile marks as not rescued: the
//!   bytes are in the file (zeros, usually) but are not valid data;
//! - blocks a tape read could not read: they are absent from the file, so a
//!   hole of the block's (assumed) length is inserted where they were.
//!
//! Provenance: original code. Mapfile semantics from the public GNU ddrescue
//! manual (via `drivesalvage-image` and `drivesalvage-discfs::BadRanges`).

use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::Arc;

use drivesalvage_discfs::BadRanges;

#[derive(Debug, Clone)]
enum Store {
    File(Arc<File>),
    Mem(Arc<Vec<u8>>),
}

impl Store {
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Store::Mem(v) => {
                let start = usize::try_from(off).unwrap_or(usize::MAX).min(v.len());
                let n = buf.len().min(v.len() - start);
                buf[..n].copy_from_slice(&v[start..start + n]);
                Ok(n)
            }
            Store::File(f) => file_read_at(f, off, buf),
        }
    }
}

#[cfg(unix)]
fn file_read_at(f: &File, off: u64, buf: &mut [u8]) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    loop {
        match f.read_at(buf, off) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            r => return r,
        }
    }
}

#[cfg(windows)]
fn file_read_at(f: &File, off: u64, buf: &mut [u8]) -> io::Result<usize> {
    use std::os::windows::fs::FileExt;
    loop {
        match f.seek_read(buf, off) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            r => return r,
        }
    }
}

/// One stretch of the virtual input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Seg {
    /// Virtual start.
    start: u64,
    len: u64,
    /// File offset of the data; `None` for a hole.
    file: Option<u64>,
    /// A hole whose length is known (mapfile holes; tape blocks of a
    /// fixed size).
    exact: bool,
}

/// What is at a position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Run {
    /// Good bytes from here to the next hole or the end.
    Data(u64),
    /// A hole of `len` bytes from here (`exact`: the length is certain).
    Hole {
        /// Bytes to its end.
        len: u64,
        /// The length is certain.
        exact: bool,
    },
    /// The end.
    End,
}

/// A missing stretch inserted into the file (a tape block that could not be
/// read): at file offset `at`, `len` bytes long.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gap {
    /// File offset where the absent bytes were.
    pub at: u64,
    /// Their (assumed) length.
    pub len: u64,
    /// The length is certain.
    pub exact: bool,
}

/// A read-only input with holes. Cheap to clone (shared file handle).
#[derive(Debug, Clone)]
pub struct Input {
    store: Store,
    segs: Arc<Vec<Seg>>,
    len: u64,
    name: String,
}

impl Input {
    /// Open `path` read-only; `bad` are the unrescued ranges (from a
    /// mapfile, see [`BadRanges::from_mapfile`]).
    pub fn open(path: &Path, bad: &BadRanges) -> io::Result<Input> {
        Self::open_with_gaps(path, bad, &[])
    }

    /// Open `path` read-only with unrescued ranges and absent stretches.
    pub fn open_with_gaps(path: &Path, bad: &BadRanges, gaps: &[Gap]) -> io::Result<Input> {
        let f = File::open(path)?;
        let len = f.metadata()?.len();
        Ok(Self::build(
            Store::File(Arc::new(f)),
            len,
            bad,
            gaps,
            path.display().to_string(),
        ))
    }

    /// Bytes in memory (tests, small inputs).
    pub fn from_bytes(name: &str, data: Vec<u8>, bad: &BadRanges) -> Input {
        Self::from_bytes_with_gaps(name, data, bad, &[])
    }

    /// Bytes in memory with absent stretches.
    pub fn from_bytes_with_gaps(name: &str, data: Vec<u8>, bad: &BadRanges, gaps: &[Gap]) -> Input {
        let len = data.len() as u64;
        Self::build(Store::Mem(Arc::new(data)), len, bad, gaps, name.to_string())
    }

    fn build(store: Store, file_len: u64, bad: &BadRanges, gaps: &[Gap], name: String) -> Input {
        // File pieces: (start, end, good).
        let mut pieces: Vec<(u64, u64, bool)> = Vec::new();
        let mut at = 0u64;
        for r in bad.intersect(0, file_len) {
            if r.start > at {
                pieces.push((at, r.start, true));
            }
            pieces.push((r.start.max(at), r.end, false));
            at = r.end;
        }
        if at < file_len {
            pieces.push((at, file_len, true));
        }
        let mut gaps: Vec<Gap> = gaps.iter().copied().filter(|g| g.len > 0).collect();
        gaps.sort_by_key(|g| g.at);
        let mut gi = 0;
        let mut segs: Vec<Seg> = Vec::new();
        let mut v = 0u64;
        let push = |segs: &mut Vec<Seg>, v: &mut u64, len: u64, file: Option<u64>, exact: bool| {
            if len == 0 {
                return;
            }
            segs.push(Seg {
                start: *v,
                len,
                file,
                exact,
            });
            *v += len;
        };
        for (s, e, good) in pieces {
            let mut p = s;
            while p < e {
                // Gaps at or before p come first.
                while gi < gaps.len() && gaps[gi].at <= p {
                    push(&mut segs, &mut v, gaps[gi].len, None, gaps[gi].exact);
                    gi += 1;
                }
                let stop = if gi < gaps.len() && gaps[gi].at < e {
                    gaps[gi].at
                } else {
                    e
                };
                push(&mut segs, &mut v, stop - p, good.then_some(p), true);
                p = stop;
            }
        }
        for g in &gaps[gi..] {
            push(&mut segs, &mut v, g.len, None, g.exact);
        }
        // Merge neighbouring holes and contiguous data.
        let mut merged: Vec<Seg> = Vec::with_capacity(segs.len());
        for s in segs {
            if let Some(l) = merged.last_mut() {
                let join = match (l.file, s.file) {
                    (None, None) => true,
                    (Some(a), Some(b)) => a + l.len == b,
                    _ => false,
                };
                if join {
                    l.len += s.len;
                    l.exact &= s.exact;
                    continue;
                }
            }
            merged.push(s);
        }
        Input {
            store,
            segs: Arc::new(merged),
            len: v,
            name,
        }
    }

    /// The name given (path or test name).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Virtual length.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// No bytes.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn seg_at(&self, pos: u64) -> Option<&Seg> {
        let i = self.segs.partition_point(|s| s.start + s.len <= pos);
        self.segs.get(i).filter(|s| s.start <= pos)
    }

    /// What is at `pos`.
    pub fn run_at(&self, pos: u64) -> Run {
        match self.seg_at(pos) {
            None => Run::End,
            Some(s) => {
                let left = s.start + s.len - pos;
                match s.file {
                    Some(_) => Run::Data(left),
                    None => Run::Hole {
                        len: left,
                        exact: s.exact,
                    },
                }
            }
        }
    }

    /// Read good bytes at `pos` (not past the next hole). 0: a hole or the end.
    pub fn read_at(&self, pos: u64, buf: &mut [u8]) -> io::Result<usize> {
        let Some(s) = self.seg_at(pos) else {
            return Ok(0);
        };
        let Some(f) = s.file else {
            return Ok(0);
        };
        let left = s.start + s.len - pos;
        let n = (buf.len() as u64).min(left) as usize;
        let mut done = 0;
        while done < n {
            let k = self
                .store
                .read_at(f + (pos - s.start) + done as u64, &mut buf[done..n])?;
            if k == 0 {
                break;
            }
            done += k;
        }
        Ok(done)
    }

    /// `len` bytes at `pos` if every one of them is good.
    pub fn read_good(&self, pos: u64, len: usize) -> io::Result<Option<Vec<u8>>> {
        let mut v = vec![0u8; len];
        let mut done = 0;
        while done < len {
            let k = self.read_at(pos + done as u64, &mut v[done..])?;
            if k == 0 {
                return Ok(None);
            }
            done += k;
        }
        Ok(Some(v))
    }

    /// Up to `len` good bytes at `pos`, stopping at the first hole.
    pub fn read_prefix(&self, pos: u64, len: usize) -> io::Result<Vec<u8>> {
        let mut v = vec![0u8; len];
        let mut done = 0;
        while done < len {
            let k = self.read_at(pos + done as u64, &mut v[done..])?;
            if k == 0 {
                break;
            }
            done += k;
        }
        v.truncate(done);
        Ok(v)
    }

    /// Holes: `(start, end, exact)`.
    pub fn holes(&self) -> Vec<(u64, u64, bool)> {
        self.segs
            .iter()
            .filter(|s| s.file.is_none())
            .map(|s| (s.start, s.start + s.len, s.exact))
            .collect()
    }

    /// Holes overlapping `[start, end)`, clipped.
    pub fn holes_in(&self, start: u64, end: u64) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        let mut i = self.segs.partition_point(|s| s.start + s.len <= start);
        while let Some(s) = self.segs.get(i) {
            if s.start >= end {
                break;
            }
            if s.file.is_none() {
                out.push((s.start.max(start), (s.start + s.len).min(end)));
            }
            i += 1;
        }
        out
    }

    /// Bytes in holes.
    pub fn hole_bytes(&self) -> u64 {
        self.segs
            .iter()
            .filter(|s| s.file.is_none())
            .map(|s| s.len)
            .sum()
    }
}
