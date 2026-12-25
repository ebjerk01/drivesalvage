// SPDX-License-Identifier: GPL-3.0-or-later
//! The page store of a `.tibx` archive: every file of the archive (`NAME.tibx`,
//! `NAME-0001.tibx`, ...) holds a window of one global space of 4 KiB pages.
//!
//! Page envelope (observed on every page of our samples; matches the
//! tibreader notes): byte 0 `0x41`, byte 1 the page type (1 archive header,
//! 2 archive index, 3 tree leaf, 4 tree directory, 5 filter, `0xFF` data),
//! bytes 2-3 zero, bytes 4-7 the CRC-32C of the whole page with those four
//! bytes zeroed, stored big-endian. The body is the remaining 4088 bytes.
//!
//! File placement (worked out on our split and differential samples): the
//! files are numbered (the main file 0, then `-0001`, ...) and their pages
//! follow each other in that order. A file whose archive header carries a
//! first-page number (header body offset `0x210`, non-zero in differential
//! files) is placed there. A missing file's pages read as missing.
//!
//! Provenance: the tibreader note `Format-Tibx.md` (prose only) and our own samples, as detailed above.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::util::{be, crc32c};
use crate::{Error, ErrorKind};

/// Page size.
pub const PAGE: usize = 4096;
/// Body bytes of a page (after the 8-byte envelope).
pub const BODY: usize = PAGE - 8;

/// Page types.
pub const T_HEADER: u8 = 0x01;
/// Leaf page of a tree.
pub const T_LEAF: u8 = 0x03;
/// Directory page of a tree.
pub const T_DIR: u8 = 0x04;
/// Data page.
pub const T_DATA: u8 = 0xFF;

/// Whether `p` is a well-formed page (envelope and checksum).
pub fn is_page(p: &[u8]) -> bool {
    p.len() == PAGE
        && p[0] == 0x41
        && p[2] == 0
        && p[3] == 0
        && matches!(p[1], 1..=5 | 0xFF)
        && page_crc(p) == be(p, 4, 4).map(|x| x as u32)
}

/// The CRC-32C a page should carry.
pub fn page_crc(p: &[u8]) -> Option<u32> {
    if p.len() != PAGE {
        return None;
    }
    let mut c = p.to_vec();
    c[4..8].fill(0);
    Some(crc32c(&c))
}

/// Why a page could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageError {
    /// The file holding it is missing (or the page is past every file).
    Missing,
    /// The file ends before the page.
    Truncated,
    /// The envelope or checksum is wrong.
    Checksum,
    /// A read error.
    Io(String),
}

impl std::fmt::Display for PageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PageError::Missing => f.write_str("in a missing file of the backup"),
            PageError::Truncated => f.write_str("past the end of a truncated file"),
            PageError::Checksum => f.write_str("checksum mismatch"),
            PageError::Io(e) => write!(f, "read error: {e}"),
        }
    }
}

/// One file of the archive.
#[derive(Debug, Serialize)]
pub struct Part {
    /// Its number: 0 for `NAME.tibx`, N for `NAME-000N.tibx`.
    pub number: u32,
    /// Its path (the expected path when missing).
    pub path: PathBuf,
    /// Present.
    pub present: bool,
    /// First global page.
    pub first_page: u64,
    /// Whole pages in the file (0 when missing).
    pub pages: u64,
    /// Bytes in the file.
    pub bytes: u64,
    /// The first page number is an assumption (a file before it is missing).
    pub placement_assumed: bool,
    #[serde(skip)]
    file: Option<File>,
}

/// The page store.
#[derive(Debug)]
pub struct Store {
    /// The files, by number.
    pub parts: Vec<Part>,
    /// Notes on how the files were found and placed.
    pub notes: Vec<String>,
}

/// `NAME` and the file number of `NAME.tibx` / `NAME-000N.tibx`.
pub fn split_name(path: &Path) -> Option<(String, u32)> {
    let name = path.file_name()?.to_str()?;
    let lower = name.to_ascii_lowercase();
    let stem = name.get(..lower.strip_suffix(".tibx")?.len())?;
    if let Some((base, num)) = stem.rsplit_once('-') {
        if num.len() == 4 && num.bytes().all(|b| b.is_ascii_digit()) {
            let n: u32 = num.parse().ok()?;
            if n > 0 {
                return Some((base.to_string(), n));
            }
        }
    }
    Some((stem.to_string(), 0))
}

/// Largest file number looked for.
const MAX_PARTS: u32 = 9999;

impl Store {
    /// The files of the archive `path` belongs to (found next to it), plus
    /// `extra` files given by the user. A file not named like a `.tibx` is
    /// read on its own.
    pub fn open(path: &Path, extra: &[PathBuf]) -> Result<Store, Error> {
        let mut notes = Vec::new();
        let mut files: Vec<(u32, PathBuf)> = Vec::new();
        match split_name(path) {
            Some((base, _)) => {
                let dir = path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new("."));
                let rd = std::fs::read_dir(dir).map_err(|e| Error::io(dir, e))?;
                for ent in rd.flatten() {
                    let p = ent.path();
                    if let Some((b, n)) = split_name(&p) {
                        if b == base && p.is_file() {
                            files.push((n, p));
                        }
                    }
                }
                if !files.iter().any(|(_, p)| same_file(p, path)) {
                    files.push((split_name(path).map(|x| x.1).unwrap_or(0), path.into()));
                }
            }
            None => files.push((0, path.to_path_buf())),
        }
        let mut next = files.iter().map(|x| x.0).max().unwrap_or(0);
        for e in extra {
            next += 1;
            files.push((next, e.clone()));
            notes.push(format!("extra file {} read as file {next}", e.display()));
        }
        files.sort_by_key(|x| x.0);
        files.dedup_by_key(|x| x.0);
        let max = files.last().map(|x| x.0).unwrap_or(0).min(MAX_PARTS);
        let (base_dir, base_name) = match split_name(path) {
            Some((b, _)) => (path.parent().map(Path::to_path_buf), b),
            None => (None, String::new()),
        };
        let mut parts = Vec::new();
        let mut end: Option<u64> = Some(0);
        let mut part0_pages = None;
        for n in 0..=max {
            let found = files.iter().find(|x| x.0 == n).map(|x| x.1.clone());
            let Some(p) = found else {
                let expect = match &base_dir {
                    Some(d) if n == 0 => d.join(format!("{base_name}.tibx")),
                    Some(d) => d.join(format!("{base_name}-{n:04}.tibx")),
                    None => PathBuf::from(format!("file {n}")),
                };
                notes.push(format!("{} is missing", expect.display()));
                parts.push(Part {
                    number: n,
                    path: expect,
                    present: false,
                    first_page: 0,
                    pages: 0,
                    bytes: 0,
                    placement_assumed: false,
                    file: None,
                });
                end = None;
                continue;
            };
            let f = File::open(&p).map_err(|e| Error::io(&p, e))?;
            let bytes = f.metadata().map_err(|e| Error::io(&p, e))?.len();
            let pages = bytes / PAGE as u64;
            if bytes % PAGE as u64 != 0 {
                notes.push(format!(
                    "{} is not a whole number of 4 KiB pages ({} bytes past the last page are ignored)",
                    p.display(),
                    bytes % PAGE as u64
                ));
            }
            let declared = header_first_page(&f, pages);
            let (first, assumed) = match (declared, end) {
                (Some(d), _) if d > 0 => (d, false),
                (_, Some(e)) => (e, false),
                (_, None) => {
                    // A file before this one is missing and this one does not
                    // say where it starts: split volumes are all the size of
                    // the main file, so assume that.
                    let last = parts.iter().rev().find(|x: &&Part| x.present);
                    let guess = match (last, part0_pages) {
                        (Some(l), Some(s)) => {
                            l.first_page + l.pages + s * u64::from(n - l.number - 1)
                        }
                        _ => 0,
                    };
                    notes.push(format!(
                        "{}: placed at page {guess}, assuming the missing files before it \
                         are as large as the main file",
                        p.display()
                    ));
                    (guess, true)
                }
            };
            if n == 0 {
                part0_pages = Some(pages);
            }
            end = Some(first + pages);
            parts.push(Part {
                number: n,
                path: p,
                present: true,
                first_page: first,
                pages,
                bytes,
                placement_assumed: assumed,
                file: Some(f),
            });
        }
        if !parts.iter().any(|p| p.present) {
            return Err(Error::new(
                ErrorKind::MissingPart,
                "no file of the backup found",
            ));
        }
        Ok(Store { parts, notes })
    }

    /// One page by global number, envelope and checksum checked.
    pub fn page(&self, g: u64) -> Result<Vec<u8>, PageError> {
        let mut buf = vec![0u8; PAGE];
        self.page_into(g, &mut buf)?;
        Ok(buf)
    }

    /// One page into `buf` (PAGE bytes).
    pub fn page_into(&self, g: u64, buf: &mut [u8]) -> Result<(), PageError> {
        let part = self
            .parts
            .iter()
            .find(|p| p.present && g >= p.first_page && g < p.first_page + p.pages);
        let Some(part) = part else {
            // Inside a truncated file's range, or nowhere.
            let trunc = self.parts.iter().any(|p| {
                p.present && g >= p.first_page && p.pages > 0 && g == p.first_page + p.pages
            });
            return Err(if trunc {
                PageError::Truncated
            } else {
                PageError::Missing
            });
        };
        let f = part.file.as_ref().ok_or(PageError::Missing)?;
        let off = (g - part.first_page) * PAGE as u64;
        f.read_exact_at(&mut buf[..PAGE], off)
            .map_err(|e| PageError::Io(e.to_string()))?;
        if !is_page(&buf[..PAGE]) {
            return Err(PageError::Checksum);
        }
        Ok(())
    }

    /// Global page count (end of the last file).
    pub fn end_page(&self) -> u64 {
        self.parts
            .iter()
            .filter(|p| p.present)
            .map(|p| p.first_page + p.pages)
            .max()
            .unwrap_or(0)
    }

    /// The archive header candidates (first page of each), with their
    /// sequence numbers: the first 8 and the last 64 pages of every file.
    pub fn header_candidates(&self) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        for p in self.parts.iter().filter(|p| p.present) {
            let mut idx: Vec<u64> = (0..p.pages.min(8)).collect();
            idx.extend(p.pages.saturating_sub(64)..p.pages);
            idx.sort_unstable();
            idx.dedup();
            for i in idx {
                let g = p.first_page + i;
                if let Ok(pg) = self.page(g) {
                    if pg[1] == T_HEADER && &pg[8..12] == b"ARCH" {
                        if let Some(seq) = be(&pg, 8 + 0x188, 8) {
                            out.push((g, seq));
                        }
                    }
                }
            }
        }
        out.sort_by(|a, b| b.1.cmp(&a.1).then(b.0.cmp(&a.0)));
        out
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// The first-page number an archive header in `f` declares (body `0x210`).
fn header_first_page(f: &File, pages: u64) -> Option<u64> {
    let mut idx: Vec<u64> = (0..pages.min(8)).collect();
    idx.extend(pages.saturating_sub(64)..pages);
    let mut best: Option<(u64, u64)> = None;
    let mut buf = vec![0u8; PAGE];
    for i in idx {
        if f.read_exact_at(&mut buf, i * PAGE as u64).is_err() || !is_page(&buf) {
            continue;
        }
        if buf[1] == T_HEADER && &buf[8..12] == b"ARCH" {
            let seq = be(&buf, 8 + 0x188, 8)?;
            let first = be(&buf, 8 + 0x210, 8)?;
            if best.is_none_or(|b| seq > b.0) {
                best = Some((seq, first));
            }
        }
    }
    best.map(|b| b.1)
}
