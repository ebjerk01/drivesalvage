// SPDX-License-Identifier: GPL-3.0-or-later
//! Copy files out of a disc image.
//!
//! Provenance: original code. File creation semantics from `open(2)`
//! (`O_CREAT | O_EXCL` refuses any existing path, symlinks included).
//!
//! Intact files are copied. With [`ExtractOptions::include_damaged`], damaged
//! files are written too, with every unrescued byte set to zero, next to a
//! `<name>.damage.json` sidecar listing the holes. Files whose metadata is
//! unreadable, symlinks and special files are skipped. Existing files are never
//! replaced unless [`ExtractOptions::force`] is set, and even then only regular
//! files are. Names are sanitised so nothing is written outside the output
//! directory.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::image::{ByteRange, DiscImage};
use crate::report::{Entry, EntryKind, ExtentKind, Status};
use crate::DiscReport;

const CHUNK: u64 = 1 << 20;

/// What to extract and how.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExtractOptions {
    /// Also write damaged files (holes zero-filled, plus a sidecar).
    pub include_damaged: bool,
    /// Replace existing regular files.
    pub force: bool,
}

/// One file written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Written {
    /// Path on the disc.
    pub path: String,
    /// Where it was written.
    pub output: String,
    /// Bytes written.
    pub bytes: u64,
    /// Whether the file is damaged (holes zero-filled).
    pub damaged: bool,
    /// Zero-filled bytes.
    pub hole_bytes: u64,
}

/// A file not written, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NotWritten {
    /// Path on the disc.
    pub path: String,
    /// Why.
    pub reason: String,
}

/// Outcome of an extraction.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ExtractReport {
    /// Files written.
    pub written: Vec<Written>,
    /// Directories created or already present.
    pub directories: u64,
    /// Entries deliberately not written.
    pub skipped: Vec<NotWritten>,
    /// Entries that failed.
    pub errors: Vec<NotWritten>,
    /// Total bytes written (sidecars not counted).
    pub bytes_written: u64,
}

/// A path component safe to create inside a directory.
pub fn sanitize(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| if c == '/' || c == '\0' { '_' } else { c })
        .collect();
    if s.is_empty() || s == "." || s == ".." {
        s.insert(0, '_');
    }
    // NAME_MAX is 255 bytes on Linux; keep room for ".damage.json" and "~N".
    if s.len() > 230 {
        let mut cut = 230;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
    }
    s
}

/// Writes a file the generic copy cannot (one in CD-ROM XA Form 2 sectors,
/// from the raw image); returns the bytes written.
pub type SpecialWriter<'a, R> =
    &'a mut dyn FnMut(&mut DiscImage<R>, &Entry, &mut dyn Write) -> Result<u64, String>;

struct Ctx<'a, R> {
    img: &'a mut DiscImage<R>,
    special: Option<SpecialWriter<'a, R>>,
    out: &'a Path,
    opts: ExtractOptions,
    used: HashSet<PathBuf>,
    rep: ExtractReport,
}

/// Extract the files of `report` (made from `img`) into the directory `out`,
/// which is created if missing.
pub fn extract<R: Read + Seek>(
    img: &mut DiscImage<R>,
    report: &DiscReport,
    out: &Path,
    opts: ExtractOptions,
) -> io::Result<ExtractReport> {
    extract_with(img, report, out, opts, None)
}

/// [`extract`], with `special` writing the files whose [`Entry::xa`] is set
/// (without it they are reported as errors).
pub fn extract_with<'a, R: Read + Seek>(
    img: &'a mut DiscImage<R>,
    report: &DiscReport,
    out: &'a Path,
    opts: ExtractOptions,
    special: Option<SpecialWriter<'a, R>>,
) -> io::Result<ExtractReport> {
    extract_entries(img, &report.entries, out, opts, special)
}

/// [`extract_with`] for any list of entries (for example the files only an
/// older session holds, with their paths placed under a folder per session).
pub fn extract_entries<'a, R: Read + Seek>(
    img: &'a mut DiscImage<R>,
    entries: &[Entry],
    out: &'a Path,
    opts: ExtractOptions,
    special: Option<SpecialWriter<'a, R>>,
) -> io::Result<ExtractReport> {
    fs::create_dir_all(out)?;
    let mut c = Ctx {
        img,
        special,
        out,
        opts,
        used: HashSet::new(),
        rep: ExtractReport::default(),
    };
    for e in entries {
        c.entry(e);
    }
    Ok(c.rep)
}

fn note(path: &str, reason: impl Into<String>) -> NotWritten {
    NotWritten {
        path: path.to_string(),
        reason: reason.into(),
    }
}

impl<R: Read + Seek> Ctx<'_, R> {
    fn target(&self, comps: &[String]) -> PathBuf {
        let mut p = self.out.to_path_buf();
        for c in comps {
            p.push(sanitize(c));
        }
        p
    }

    fn entry(&mut self, e: &Entry) {
        match e.kind {
            EntryKind::Lost => {}
            EntryKind::Directory => {
                let p = self.target(&e.components);
                match fs::create_dir_all(&p) {
                    Ok(()) => self.rep.directories += 1,
                    Err(err) => self.rep.errors.push(note(&e.path, err.to_string())),
                }
            }
            EntryKind::Symlink | EntryKind::Other => {
                self.rep.skipped.push(note(&e.path, "not a regular file"))
            }
            EntryKind::File => match &e.status {
                Status::Unknown { reason } => self
                    .rep
                    .skipped
                    .push(note(&e.path, format!("metadata unreadable: {reason}"))),
                Status::Damaged { .. } if !self.opts.include_damaged => {
                    self.rep.skipped.push(note(
                        &e.path,
                        "damaged (use --include-damaged to write it with zero-filled holes)",
                    ))
                }
                status => {
                    let holes = match status {
                        Status::Damaged {
                            bad_byte_ranges, ..
                        } => bad_byte_ranges.clone(),
                        _ => Vec::new(),
                    };
                    if let Err(err) = self.file(e, &holes) {
                        self.rep.errors.push(note(&e.path, err));
                    }
                }
            },
        }
    }

    /// A free output path for `comps` (adds `~N` on a clash within this run).
    fn claim(&mut self, comps: &[String]) -> PathBuf {
        let base = self.target(comps);
        let mut p = base.clone();
        let mut n = 1;
        while self.used.contains(&p) {
            let mut s = base.clone().into_os_string();
            s.push(format!("~{n}"));
            p = PathBuf::from(s);
            n += 1;
        }
        self.used.insert(p.clone());
        p
    }

    fn create(&self, p: &Path) -> Result<File, String> {
        if self.opts.force {
            if let Ok(m) = fs::symlink_metadata(p) {
                if !m.is_file() {
                    return Err(format!(
                        "refusing to replace {}: it exists and is not a regular file",
                        p.display()
                    ));
                }
            }
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(p)
        } else {
            OpenOptions::new().write(true).create_new(true).open(p)
        }
        .map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                format!("{} already exists (use --force to replace it)", p.display())
            } else {
                format!("cannot create {}: {e}", p.display())
            }
        })
    }

    fn file(&mut self, e: &Entry, holes: &[ByteRange]) -> Result<(), String> {
        let p = self.claim(&e.components);
        if let Some(dir) = p.parent() {
            fs::create_dir_all(dir)
                .map_err(|err| format!("cannot create {}: {err}", dir.display()))?;
        }
        let size = e.size.unwrap_or(0);
        let f = self.create(&p)?;
        let mut w = BufWriter::with_capacity(CHUNK as usize, f);
        let res = self.copy(e, size, &mut w).and_then(|()| {
            w.flush()
                .and_then(|()| w.get_ref().sync_all())
                .map_err(|err| format!("cannot write {}: {err}", p.display()))
        });
        if let Err(err) = res {
            drop(w);
            let _ = fs::remove_file(&p);
            return Err(err);
        }
        let hole_bytes: u64 = holes.iter().map(ByteRange::len).sum();
        if !holes.is_empty() {
            let mut side = p.clone().into_os_string();
            side.push(".damage.json");
            let side = PathBuf::from(side);
            #[derive(Serialize)]
            struct Sidecar<'a> {
                path: &'a str,
                size: u64,
                hole_bytes: u64,
                holes: &'a [ByteRange],
                note: &'static str,
            }
            let text = serde_json::to_string_pretty(&Sidecar {
                path: &e.path,
                size,
                hole_bytes,
                holes,
                note: "byte ranges [start, end) of the file that were not rescued; they are \
                       zero-filled in the extracted copy",
            })
            .map_err(|err| err.to_string())?;
            let mut f = self.create(&side)?;
            f.write_all(text.as_bytes())
                .and_then(|()| f.write_all(b"\n"))
                .map_err(|err| format!("cannot write {}: {err}", side.display()))?;
        }
        self.rep.bytes_written += size;
        self.rep.written.push(Written {
            path: e.path.clone(),
            output: p.display().to_string(),
            bytes: size,
            damaged: !holes.is_empty(),
            hole_bytes,
        });
        Ok(())
    }

    fn copy(&mut self, e: &Entry, size: u64, w: &mut impl Write) -> Result<(), String> {
        if e.xa.is_some() {
            let f = self.special.as_mut().ok_or(
                "stored in CD-ROM XA Form 2 sectors: extract it from the raw image (BIN/CUE)",
            )?;
            let n = f(self.img, e, w)?;
            if n != size {
                return Err(format!("wrote {n} bytes of {size}"));
            }
            return Ok(());
        }
        copy_data(self.img, e, size, w)
    }
}

/// Write the `e.size` bytes of file `e` to `w`: rescued bytes as read from the
/// image, unrescued bytes and sparse runs as zeros, synthetic runs (an
/// AppleDouble header, for example) from [`Entry::synthetic`].
pub fn write_entry_data<R: Read + Seek>(
    img: &mut DiscImage<R>,
    e: &Entry,
    w: &mut impl Write,
) -> Result<(), String> {
    copy_data(img, e, e.size.unwrap_or(0), w)
}

/// The bytes of file `e` in memory (see [`write_entry_data`]). Refuses files
/// larger than `max` bytes.
pub fn read_entry_data<R: Read + Seek>(
    img: &mut DiscImage<R>,
    e: &Entry,
    max: u64,
) -> Result<Vec<u8>, String> {
    let size = e.size.unwrap_or(0);
    if size > max {
        return Err(format!(
            "{}: {size} bytes is more than the {max}-byte limit",
            e.path
        ));
    }
    let mut v = Vec::with_capacity(size as usize);
    copy_data(img, e, size, &mut v)?;
    Ok(v)
}

fn copy_data<R: Read + Seek>(
    img: &mut DiscImage<R>,
    e: &Entry,
    size: u64,
    w: &mut impl Write,
) -> Result<(), String> {
    let werr = |err: io::Error| format!("write failed: {err}");
    let mut x: Vec<_> = e.extents.iter().collect();
    x.sort_by_key(|x| x.file_offset);
    let mut done = 0u64;
    let mut buf = vec![0u8; CHUNK.min(size.max(1)) as usize];
    for x in x {
        if x.file_offset < done || x.file_offset >= size {
            continue;
        }
        zeros(w, x.file_offset - done).map_err(werr)?;
        done = x.file_offset;
        let len = x.length.min(size - done);
        match (x.kind, x.disc_offset) {
            (ExtentKind::Synthetic, _) => {
                let s = e.synthetic.get(done as usize..).unwrap_or(&[]);
                let n = (len as usize).min(s.len());
                w.write_all(&s[..n]).map_err(werr)?;
                zeros(w, len - n as u64).map_err(werr)?;
            }
            (ExtentKind::Sparse, _) | (_, None) => zeros(w, len).map_err(werr)?,
            (_, Some(d)) => {
                let mut off = 0;
                while off < len {
                    let n = (buf.len() as u64).min(len - off);
                    let chunk = &mut buf[..n as usize];
                    chunk.fill(0);
                    let p = d + off;
                    // Read only the rescued parts; the rest stays zero.
                    let mut q = p;
                    for b in img
                        .bad_in(p, p + n)
                        .into_iter()
                        .chain([ByteRange::new(p + n, p + n)])
                    {
                        if b.start > q {
                            let s = (q - p) as usize;
                            let t = (b.start - p) as usize;
                            img.read_raw(q, &mut chunk[s..t])
                                .map_err(|err| format!("read failed at disc byte {q}: {err}"))?;
                        }
                        q = q.max(b.end);
                    }
                    w.write_all(chunk).map_err(werr)?;
                    off += n;
                }
            }
        }
        done += len;
    }
    zeros(w, size - done).map_err(werr)
}

fn zeros(w: &mut impl Write, mut n: u64) -> io::Result<()> {
    const Z: [u8; 8192] = [0; 8192];
    while n > 0 {
        let k = n.min(Z.len() as u64) as usize;
        w.write_all(&Z[..k])?;
        n -= k as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitized_names_stay_inside() {
        assert_eq!(sanitize(".."), "_..");
        assert_eq!(sanitize("."), "_.");
        assert_eq!(sanitize(""), "_");
        assert_eq!(sanitize("a/../b"), "a_.._b");
        assert_eq!(sanitize("nul\0x"), "nul_x");
        assert_eq!(sanitize(&"é".repeat(200)).len(), 230);
        assert_eq!(sanitize("ok name.txt"), "ok name.txt");
    }
}
