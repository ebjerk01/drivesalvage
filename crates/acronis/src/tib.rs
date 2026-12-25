// SPDX-License-Identifier: GPL-3.0-or-later
//! `.tib` file-level backups (True Image 2015 and later on Windows).
//!
//! From the tibreader notes (`Format-Windows.md`, `Files.md`), checked and
//! extended on our samples (a full backup, a full + incremental chain):
//!
//! - Files `NAME_<kind>_b<N>_s<M>_v<V>.tib`: backup N, slice (version) M,
//!   volume V. Every file starts with a 32-byte header (`CE 24 B9 A2`, u16
//!   header length `0x20`, u16 version 0, 12 id bytes, u32 sequence, u32
//!   checksum, u32 block size 32) and the last one of a slice ends with a
//!   48-byte footer whose last 32 bytes are the header reversed and whose
//!   8 bytes before them are the slice size (little-endian).
//! - Archive offsets: the slices' data concatenated in slice order (ours:
//!   checked with the incremental sample, whose listing points into the
//!   full slice for unchanged files).
//! - A slice's data ends with `[u64][u64 metadata offset][2C 8A E1 94]`; at
//!   the metadata offset: a config record, the listing, an end record.
//! - Records: a type byte, then zlib (types 108 index, 109 data, 110 end of
//!   data) or raw deflate followed by the CRC-32 of the decoded bytes,
//!   little-endian (the others; the CRC is ours). An entry's
//!   metadata is records 102, 1 (attributes), 2 or 108, 5 (times).
//! - The listing (type 103) of a slice lists every entry of that version
//!   (ours): unchanged ones point back into earlier slices.
//! - The index (108): `01 02`, u16 kind, u32, u64 file size, u32 handle
//!   count, handles `{u64 file offset, u64 archive offset of the data
//!   record, MD5 of the decoded block}`; a block's slot ends where the next
//!   starts, bytes past its decoded data are zeros.
//!
//! Encrypted slices (the config's `encryption` is not `none`) are recognised
//! and refused: their framing could not be confirmed from any write-up or
//! from our sample yet (docs/ACRONIS.md).
//!
//! Provenance: the tibreader `doc/` notes (`Format-Windows.md`, `Files.md`; prose only, no source code read) and our own samples, as detailed above and in docs/ACRONIS.md.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use md5::{Digest, Md5};
use serde::Serialize;

use crate::util::{le, ms_to_rfc3339};
use crate::{Error, ErrorKind};

/// The header magic.
pub const MAGIC: [u8; 4] = [0xCE, 0x24, 0xB9, 0xA2];
/// Slice trailer of a file-level backup.
pub const FILES_TRAILER: [u8; 4] = [0x2C, 0x8A, 0xE1, 0x94];
/// Slice trailer of a sector-by-sector (disk image) backup.
pub const SECTORS_TRAILER: [u8; 4] = [0x2B, 0x8A, 0xE1, 0x94];

/// Largest decoded record accepted (a data block is 256 KiB).
const MAX_RECORD: usize = 64 << 20;
/// Largest listing entry count accepted.
const MAX_ENTRIES: u64 = 50_000_000;

/// Whether `h` (32 bytes) is a `.tib` volume header of the 2015+ format.
pub fn is_header(h: &[u8]) -> bool {
    h.len() >= 32 && h[0..4] == MAGIC && le(h, 4, 2) == Some(0x20) && le(h, 28, 4) == Some(0x20)
}

/// The parts of a `.tib` name: `(base, kind, backup, slice, volume)`.
pub fn split_name(path: &Path) -> Option<(String, String, u32, u32, u32)> {
    let name = path.file_name()?.to_str()?;
    let stem = name.get(..name.to_ascii_lowercase().strip_suffix(".tib")?.len())?;
    let parts: Vec<&str> = stem.rsplitn(5, '_').collect();
    if parts.len() != 5 {
        return None;
    }
    let num = |s: &str, p: char| s.strip_prefix(p)?.parse::<u32>().ok();
    let v = num(parts[0], 'v')?;
    let s = num(parts[1], 's')?;
    let b = num(parts[2], 'b')?;
    Some((parts[4].to_string(), parts[3].to_string(), b, s, v))
}

/// What an entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    /// A drive root (`N:`).
    Root,
    /// A folder.
    Dir,
    /// A file.
    File,
    /// A junction (folder link).
    Junction,
    /// A symbolic link.
    Symlink,
    /// A kind not seen before.
    Other(u32),
}

impl EntryKind {
    fn from(k: u32) -> EntryKind {
        match k {
            0 => EntryKind::File,
            0x80 => EntryKind::Dir,
            0x83 => EntryKind::Root,
            0x96 => EntryKind::Junction,
            5 => EntryKind::Symlink,
            k => EntryKind::Other(k),
        }
    }
}

/// One listing entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Entry {
    /// Full path as recorded (`N:/folder/file`).
    pub path: String,
    /// Kind.
    pub kind: EntryKind,
    /// Bytes.
    pub size: u64,
    /// Modified, ms since 1970 (0 unknown).
    pub mtime_ms: u64,
    /// Archive offset of its metadata.
    pub meta: u64,
    /// New or changed in this version (not carried over).
    pub changed: bool,
    /// Link target (junctions).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

/// One file of the backup.
#[derive(Debug)]
struct Vol {
    number: u32,
    path: PathBuf,
    file: Option<File>,
    /// Data bytes (after the header, before any footer).
    len: u64,
}

/// A slice (backup version).
#[derive(Debug, Clone, Serialize)]
pub struct Slice {
    /// Slice number (`_sM`).
    pub number: u32,
    /// Kind from the file name (`full`, `inc`, `diff`).
    pub kind: String,
    /// Its files.
    pub files: Vec<String>,
    /// Missing files (volumes before the last one found).
    pub missing: Vec<String>,
    /// Archive offset of its data, when known.
    pub start: Option<u64>,
    /// Data bytes, when known.
    pub size: Option<u64>,
    /// Created (RFC 3339).
    pub created: Option<String>,
    /// Encryption from its settings (`none`, `aes256`, ...).
    pub encryption: Option<String>,
    /// Compression from its settings.
    pub compression: Option<String>,
    /// Product from its settings.
    pub product: Option<String>,
    /// Entries in its listing (None: unreadable).
    pub entries: Option<u64>,
    /// Why it cannot be listed, when it cannot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    #[serde(skip)]
    meta: Option<u64>,
    #[serde(skip)]
    vols: Vec<usize>,
}

/// An opened `.tib` backup.
#[derive(Debug)]
pub struct Archive {
    vols: Vec<Vol>,
    /// Slices, by number.
    pub slices: Vec<Slice>,
    /// Notes.
    pub notes: Vec<String>,
    /// Path opened.
    pub path: String,
}

/// Where [`Archive::read_file`] puts file bytes: `(file offset, bytes)`.
pub type Sink<'a> = dyn FnMut(u64, &[u8]) -> Result<(), String> + 'a;

/// What [`Archive::read_file`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct FileRead {
    /// File byte ranges that could not be recovered.
    pub damaged: Vec<(u64, u64)>,
    /// Every block's MD5 matched.
    pub verified: bool,
    /// Notes.
    pub notes: Vec<String>,
}

impl Archive {
    /// Open the backup `path` belongs to (its other slices and volumes are
    /// found next to it by name).
    pub fn open(path: &Path) -> Result<Archive, Error> {
        let mut notes = Vec::new();
        let mut found: Vec<(u32, u32, String, PathBuf)> = Vec::new();
        match split_name(path) {
            Some((base, _, b, _, _)) => {
                let dir = path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new("."));
                let rd = std::fs::read_dir(dir).map_err(|e| Error::io(dir, e))?;
                for ent in rd.flatten() {
                    let p = ent.path();
                    if let Some((b2, kind, bn, s, v)) = split_name(&p) {
                        if b2 == base && bn == b && p.is_file() {
                            found.push((s, v, kind, p));
                        }
                    }
                }
                if found.is_empty() {
                    let (_, kind, _, s, v) = split_name(path).unwrap_or_default();
                    found.push((s, v, kind, path.to_path_buf()));
                }
            }
            None => found.push((1, 1, "full".into(), path.to_path_buf())),
        }
        found.sort_by_key(|x| (x.0, x.1));
        let mut vols = Vec::new();
        let mut slices: Vec<Slice> = Vec::new();
        let mut id: Option<[u8; 8]> = None;
        for (s, v, kind, p) in found {
            let f = File::open(&p).map_err(|e| Error::io(&p, e))?;
            let len = f.metadata().map_err(|e| Error::io(&p, e))?.len();
            let mut h = [0u8; 32];
            if len < 32 || f.read_exact_at(&mut h, 0).is_err() || !is_header(&h) {
                if h[0..4] == MAGIC {
                    return Err(Error::new(
                        ErrorKind::Unsupported,
                        format!(
                            "{}: a .tib of an older True Image (before 2015), not supported",
                            p.display()
                        ),
                    ));
                }
                notes.push(format!("{}: no valid .tib header; skipped", p.display()));
                continue;
            }
            let mut hid = [0u8; 8];
            hid.copy_from_slice(&h[8..16]);
            match id {
                None => id = Some(hid),
                Some(x) if x != hid => {
                    notes.push(format!(
                        "{}: belongs to another backup (different id); skipped",
                        p.display()
                    ));
                    continue;
                }
                _ => {}
            }
            // A footer: the last 32 bytes are the header reversed.
            let mut tail = [0u8; 48];
            let has_footer = len >= 32 + 48
                && f.read_exact_at(&mut tail, len - 48).is_ok()
                && tail[16..].iter().rev().eq(h.iter());
            let data_len = if has_footer { len - 32 - 48 } else { len - 32 };
            let slice_size = has_footer.then(|| le(&tail, 8, 8).unwrap_or(0));
            let vi = vols.len();
            vols.push(Vol {
                number: v,
                path: p.clone(),
                file: Some(f),
                len: data_len,
            });
            let sl = match slices.iter_mut().find(|x| x.number == s) {
                Some(x) => x,
                None => {
                    slices.push(Slice {
                        number: s,
                        kind,
                        files: Vec::new(),
                        missing: Vec::new(),
                        start: None,
                        size: None,
                        created: None,
                        encryption: None,
                        compression: None,
                        product: None,
                        entries: None,
                        problem: None,
                        meta: None,
                        vols: Vec::new(),
                    });
                    slices.last_mut().expect("pushed")
                }
            };
            sl.files.push(p.display().to_string());
            sl.vols.push(vi);
            if let Some(sz) = slice_size {
                sl.size = Some(sz);
            }
        }
        if vols.is_empty() {
            return Err(Error::new(
                ErrorKind::NotAcronis,
                format!("{}: not a .tib backup", path.display()),
            ));
        }
        // Volumes 1..last must all be there.
        for sl in &mut slices {
            let nums: Vec<u32> = sl.vols.iter().map(|&i| vols[i].number).collect();
            let max = nums.iter().copied().max().unwrap_or(1);
            for n in 1..=max {
                if !nums.contains(&n) {
                    sl.missing
                        .push(format!("volume {n} of slice {}", sl.number));
                }
            }
            if sl.size.is_none() {
                sl.problem = Some("its last volume (with the slice footer) is missing".into());
            }
        }
        // Placement: slices in order, each after the one before.
        let mut at = Some(0u64);
        let max_s = slices.iter().map(|s| s.number).max().unwrap_or(1);
        for n in 1..=max_s {
            match slices.iter_mut().find(|s| s.number == n) {
                Some(sl) => {
                    sl.start = at;
                    at = match (at, sl.size) {
                        (Some(a), Some(z)) => Some(a + z),
                        _ => None,
                    };
                    if sl.start.is_none() && sl.problem.is_none() {
                        sl.problem = Some("an earlier slice is missing or incomplete, so its data cannot be placed".into());
                    }
                }
                None => {
                    notes.push(format!("slice {n} is missing"));
                    at = None;
                }
            }
        }
        let mut a = Archive {
            vols,
            slices,
            notes,
            path: path.display().to_string(),
        };
        for i in 0..a.slices.len() {
            if a.slices[i].problem.is_some() {
                continue;
            }
            if let Err(e) = a.load_slice(i) {
                a.slices[i].problem = Some(e.msg.clone());
                if e.kind == ErrorKind::Unsupported && a.slices.len() == 1 {
                    return Err(e);
                }
            }
        }
        Ok(a)
    }

    /// Read `buf` at archive offset `off`; `Ok(n)` with `n` short only at the
    /// end of the data.
    fn read_at(&self, off: u64, buf: &mut [u8]) -> Result<usize, String> {
        let mut done = 0usize;
        while done < buf.len() {
            let p = off + done as u64;
            let Some(sl) = self
                .slices
                .iter()
                .find(|s| matches!((s.start, s.size), (Some(a), Some(z)) if p >= a && p < a + z))
            else {
                if done == 0 {
                    return Err(format!("archive offset {p} is in no slice that is present"));
                }
                break;
            };
            let (a, z) = (sl.start.unwrap_or(0), sl.size.unwrap_or(0));
            let mut rel = p - a;
            let mut hit = None;
            // Volumes in number order; a missing one breaks the chain.
            let mut vs: Vec<&Vol> = sl.vols.iter().map(|&i| &self.vols[i]).collect();
            vs.sort_by_key(|v| v.number);
            for (v, expect) in vs.into_iter().zip(1..) {
                if v.number != expect {
                    return Err(format!("archive offset {p} lies past a missing volume"));
                }
                if rel < v.len {
                    hit = Some(v);
                    break;
                }
                rel -= v.len;
            }
            let v = hit.ok_or_else(|| format!("archive offset {p} is past the slice's files"))?;
            let n = ((v.len - rel).min(a + z - p) as usize).min(buf.len() - done);
            let f = v.file.as_ref().ok_or("volume missing")?;
            f.read_exact_at(&mut buf[done..done + n], 32 + rel)
                .map_err(|e| format!("{}: {e}", v.path.display()))?;
            done += n;
        }
        Ok(done)
    }

    /// One record at `off`: (type, decoded payload, offset after it).
    pub fn record(&self, off: u64) -> Result<(u8, Vec<u8>, u64), String> {
        let mut t = [0u8; 1];
        if self.read_at(off, &mut t)? != 1 {
            return Err("record past the end".into());
        }
        let ty = t[0];
        if ty == 104 {
            return Ok((ty, Vec::new(), off + 1));
        }
        let zlib = matches!(ty, 108..=110);
        let mut window = 1usize << 16;
        loop {
            let mut buf = vec![0u8; window];
            let n = self.read_at(off + 1, &mut buf)?;
            buf.truncate(n);
            let mut d = flate2::Decompress::new(zlib);
            let mut out = Vec::with_capacity(window.min(1 << 20));
            let res = loop {
                if out.len() == out.capacity() {
                    if out.len() >= MAX_RECORD {
                        break Err("record decodes to more than the limit".to_string());
                    }
                    out.reserve(out.len().max(1 << 16));
                }
                let before_in = d.total_in();
                let before_out = d.total_out();
                let st = d.decompress_vec(
                    &buf[d.total_in() as usize..],
                    &mut out,
                    flate2::FlushDecompress::None,
                );
                match st {
                    Ok(flate2::Status::StreamEnd) => break Ok(()),
                    Ok(_) if d.total_in() == before_in && d.total_out() == before_out => {
                        break Err("incomplete".to_string());
                    }
                    Ok(_) => continue,
                    Err(e) => break Err(format!("bad compressed data: {e}")),
                }
            };
            match res {
                Ok(()) => {
                    let used = d.total_in();
                    if zlib {
                        return Ok((ty, out, off + 1 + used));
                    }
                    // Raw deflate records end with the CRC-32 of the
                    // decoded bytes (ours: every record of our samples).
                    let mut c = [0u8; 4];
                    if self.read_at(off + 1 + used, &mut c)? != 4 {
                        return Err(format!(
                            "record type {ty} at archive offset {off}: cut short"
                        ));
                    }
                    let mut crc = flate2::Crc::new();
                    crc.update(&out);
                    if crc.sum() != u32::from_le_bytes(c) {
                        return Err(format!(
                            "record type {ty} at archive offset {off}: checksum mismatch"
                        ));
                    }
                    return Ok((ty, out, off + 1 + used + 4));
                }
                Err(e) if e == "incomplete" && n == window && window < 16 << 20 => {
                    window *= 4;
                }
                Err(e) => {
                    return Err(format!("record type {ty} at archive offset {off}: {e}"));
                }
            }
        }
    }

    fn slice_trailer(&self, i: usize) -> Result<(u64, u64), Error> {
        let sl = &self.slices[i];
        let (a, z) = (sl.start.unwrap_or(0), sl.size.unwrap_or(0));
        if z < 20 {
            return Err(Error::damaged("slice too small"));
        }
        let mut t = [0u8; 20];
        self.read_at(a + z - 20, &mut t).map_err(Error::damaged)?;
        if t[16..] == SECTORS_TRAILER {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "a sector-by-sector (disk image) .tib: not supported yet (no sample from \
                 a True Image that still writes them)",
            ));
        }
        if t[16..] != FILES_TRAILER {
            return Err(Error::damaged(
                "no slice trailer (the slice end is damaged)",
            ));
        }
        Ok((le(&t, 0, 8).unwrap_or(0), le(&t, 8, 8).unwrap_or(0)))
    }

    fn load_slice(&mut self, i: usize) -> Result<(), Error> {
        let (_count, meta) = self.slice_trailer(i)?;
        let (ty, cfg, next) = self.record(meta).map_err(Error::damaged)?;
        if ty != 101 {
            return Err(Error::damaged(format!(
                "no settings record at the metadata offset {meta}"
            )));
        }
        let mut c = parse_config(&cfg);
        // Any further settings records (incremental slices have two): an
        // encryption named in any of them counts.
        let mut at = next;
        for _ in 0..16 {
            match self.record(at) {
                Ok((101, more, n)) => {
                    let m = parse_config(&more);
                    if m.encryption.as_deref().is_some_and(|e| e != "none") {
                        c.encryption = m.encryption;
                    }
                    at = n;
                }
                _ => break,
            }
        }
        let sl = &mut self.slices[i];
        sl.meta = Some(next);
        sl.created = c.created_ms.and_then(ms_to_rfc3339);
        sl.encryption = c.encryption.clone();
        sl.compression = c.compression;
        sl.product = c.product;
        if let Some(e) = c.encryption.filter(|e| e != "none") {
            return Err(Error::new(
                ErrorKind::Unsupported,
                format!(
                    "slice {} is encrypted ({e}): encrypted .tib file backups are not supported \
                     yet (their layout could not be confirmed); .tibx backups are",
                    sl.number
                ),
            ));
        }
        Ok(())
    }

    /// The slice of a version: `None` the newest.
    fn slice_index(&self, version: Option<u32>) -> Result<usize, Error> {
        match version {
            Some(v) => self
                .slices
                .iter()
                .position(|s| s.number == v)
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Usage,
                        format!(
                            "no backup version {v} (versions: {})",
                            self.slices
                                .iter()
                                .map(|s| s.number.to_string())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                    )
                }),
            None => Ok(self.slices.len() - 1),
        }
    }

    /// The entries of a version (`None`: the newest). When the listing is
    /// damaged, the entries found by scanning the slice are returned without
    /// names (`_unnamed/at-<offset>`), and the second value says so.
    pub fn entries(&self, version: Option<u32>) -> Result<(Vec<Entry>, Vec<String>), Error> {
        let i = self.slice_index(version)?;
        let sl = &self.slices[i];
        if let Some(p) = &sl.problem {
            return Err(Error::new(
                if p.contains("encrypted") {
                    ErrorKind::Unsupported
                } else {
                    ErrorKind::Damaged
                },
                format!("version {}: {p}", sl.number),
            ));
        }
        let mut notes = Vec::new();
        let mut start = sl.meta.ok_or_else(|| Error::damaged("no metadata"))?;
        // An incremental slice carries more than one settings record (ours).
        for _ in 0..16 {
            match self.record(start) {
                Ok((101, _, next)) => start = next,
                _ => break,
            }
        }
        match self.record(start) {
            Ok((103, d, _)) => match parse_listing(&d) {
                Ok(e) => return Ok((e, notes)),
                Err(e) => notes.push(format!("the listing is damaged ({e})")),
            },
            Ok((t, _, _)) => notes.push(format!("record type {t} where the listing should be")),
            Err(e) => notes.push(format!("the listing is unreadable ({e})")),
        }
        notes.push("files found by scanning the slice, without names".into());
        Ok((self.scan_entries(i), notes))
    }

    /// Entries found by scanning slice `i` for entry metadata: a type-102
    /// record of 5 bytes whose CRC matches, followed by a type-1 record.
    fn scan_entries(&self, i: usize) -> Vec<Entry> {
        let sl = &self.slices[i];
        let (a, z) = (sl.start.unwrap_or(0), sl.size.unwrap_or(0));
        let mut out = Vec::new();
        let mut buf = vec![0u8; 1 << 20];
        const OVERLAP: usize = 64;
        let mut p = a;
        while p < a + z {
            let n = match self.read_at(p, &mut buf) {
                Ok(n) if n > 0 => n,
                _ => {
                    p += (buf.len() - OVERLAP) as u64;
                    continue;
                }
            };
            let last = n < buf.len();
            let lim = if last { n } else { n - OVERLAP };
            for k in 0..lim {
                if buf[k] == 102 && quick_entry_start(&buf[k..n]) {
                    let off = p + k as u64;
                    if let Ok(m) = self.entry_meta(off) {
                        if let Some(size) = m.size {
                            out.push(Entry {
                                path: format!("_unnamed/at-{off}"),
                                kind: EntryKind::File,
                                size,
                                mtime_ms: m.mtime_ms,
                                meta: off,
                                changed: true,
                                link: None,
                            });
                        }
                    }
                }
            }
            if last {
                break;
            }
            p += lim as u64;
        }
        out
    }

    fn entry_meta(&self, off: u64) -> Result<Meta, String> {
        let mut m = Meta::default();
        let mut p = off;
        for k in 0..6 {
            let (ty, d, next) = self.record(p)?;
            match (k, ty) {
                (0, 102) => {}
                (0, t) => return Err(format!("entry metadata starts with record type {t}")),
                (_, 1) => {}
                (_, 108) => {
                    m.size = le(&d, 8, 8);
                    m.index = Some(d);
                }
                (_, 5) => {
                    m.mtime_ms = le(&d, 0, 8).unwrap_or(0);
                    return Ok(m);
                }
                (_, 2) => {}
                (_, t) => return Err(format!("unexpected record type {t} in entry metadata")),
            }
            p = next;
        }
        Ok(m)
    }

    /// Read the data of `e`, giving `(offset, bytes)` pieces to `out` in
    /// order (zero tails and missing blocks are not given). Damage is
    /// returned, never invented.
    pub fn read_file(&self, e: &Entry, out: &mut Sink<'_>) -> Result<FileRead, String> {
        let mut r = FileRead {
            verified: true,
            ..FileRead::default()
        };
        if e.kind != EntryKind::File {
            return Ok(r);
        }
        let m = match self.entry_meta(e.meta) {
            Ok(m) => m,
            Err(err) => {
                r.verified = false;
                r.notes.push(format!("its metadata is unreadable: {err}"));
                if e.size > 0 {
                    r.damaged.push((0, e.size));
                }
                return Ok(r);
            }
        };
        let Some(idx) = m.index else {
            if e.size > 0 {
                r.notes.push("stored without data: read as zeros".into());
            }
            return Ok(r);
        };
        let total = le(&idx, 8, 8).ok_or("index too short")?;
        let n = le(&idx, 16, 4).ok_or("index too short")? as usize;
        if n > (idx.len().saturating_sub(20)) / 32 {
            r.verified = false;
            r.notes.push("the block index is damaged".into());
            r.damaged.push((0, e.size.max(total)));
            return Ok(r);
        }
        let size = e.size.max(total);
        let handles: Vec<(u64, u64, [u8; 16])> = (0..n)
            .map(|i| {
                let o = 20 + 32 * i;
                let mut md5 = [0u8; 16];
                md5.copy_from_slice(&idx[o + 16..o + 32]);
                (
                    le(&idx, o, 8).unwrap_or(0),
                    le(&idx, o + 8, 8).unwrap_or(0),
                    md5,
                )
            })
            .collect();
        for (i, &(fo, ao, md5)) in handles.iter().enumerate() {
            let end = handles.get(i + 1).map(|h| h.0).unwrap_or(size).min(size);
            if fo >= end {
                continue;
            }
            let res = self.record(ao).and_then(|(ty, d, _)| {
                if ty != 109 {
                    return Err(format!("record type {ty} where a data block should be"));
                }
                let h: [u8; 16] = Md5::digest(&d).into();
                if h != md5 {
                    return Err("block checksum (MD5) mismatch".into());
                }
                Ok(d)
            });
            match res {
                Ok(d) => {
                    let take = ((end - fo) as usize).min(d.len());
                    out(fo, &d[..take])?;
                }
                Err(err) => {
                    r.verified = false;
                    if r.notes.len() < 8 {
                        r.notes.push(format!("bytes {fo}..{end}: {err}"));
                    }
                    r.damaged.push((fo, end));
                }
            }
        }
        Ok(r)
    }

    /// Read a whole file into memory (tests and small files).
    pub fn read_to_vec(&self, e: &Entry) -> Result<(Vec<u8>, FileRead), String> {
        let mut v = vec![0u8; e.size.min(1 << 30) as usize];
        let r = self.read_file(e, &mut |off, d| {
            let o = off as usize;
            if o + d.len() > v.len() {
                return Err("block past the file size".into());
            }
            v[o..o + d.len()].copy_from_slice(d);
            Ok(())
        })?;
        Ok((v, r))
    }
}

/// Whether `b` starts with an entry's first record (type 102, 5 bytes,
/// CRC-32 matching) followed by a type-1 record.
fn quick_entry_start(b: &[u8]) -> bool {
    let mut d = flate2::Decompress::new(false);
    let mut out = Vec::with_capacity(16);
    let src = &b[1..b.len().min(40)];
    match d.decompress_vec(src, &mut out, flate2::FlushDecompress::Finish) {
        Ok(flate2::Status::StreamEnd) => {}
        _ => return false,
    }
    let used = d.total_in() as usize;
    if out.len() != 5 || src.len() < used + 5 {
        return false;
    }
    let mut crc = flate2::Crc::new();
    crc.update(&out);
    crc.sum().to_le_bytes() == src[used..used + 4] && src[used + 4] == 1
}

#[derive(Debug, Default)]
struct Meta {
    size: Option<u64>,
    index: Option<Vec<u8>>,
    mtime_ms: u64,
}

#[derive(Debug, Default)]
struct Config {
    created_ms: Option<u64>,
    encryption: Option<String>,
    compression: Option<String>,
    product: Option<String>,
}

fn xml_attr(xml: &str, elem: &str, attr: &str) -> Option<String> {
    let i = xml.find(&format!("<{elem}"))?;
    let rest = &xml[i..];
    let end = rest.find('>')?;
    let tag = &rest[..end];
    let j = tag.find(&format!("{attr}=\""))? + attr.len() + 2;
    let k = tag[j..].find('"')?;
    Some(tag[j..j + k].to_string())
}

fn parse_config(d: &[u8]) -> Config {
    let mut c = Config {
        created_ms: le(d, 68, 8).filter(|&x| x > 0),
        ..Config::default()
    };
    // The settings XML: UTF-16 text somewhere after the fixed part.
    let u: Vec<u16> = d
        .get(1..)
        .unwrap_or_default()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|x| u16::from_le_bytes(*x))
        .collect();
    let u2: Vec<u16> = d
        .as_chunks::<2>()
        .0
        .iter()
        .map(|x| u16::from_le_bytes(*x))
        .collect();
    for text in [String::from_utf16_lossy(&u2), String::from_utf16_lossy(&u)] {
        if let Some(i) = text.find("<metainfo") {
            let x = &text[i..];
            c.encryption = xml_attr(x, "encryption", "value");
            c.compression = xml_attr(x, "compression", "value");
            let name = xml_attr(x, "productinfo", "name");
            let maj = xml_attr(x, "version", "major");
            let min = xml_attr(x, "version", "minor");
            let build = xml_attr(x, "build", "number");
            c.product = name.map(|n| match (maj, min, build) {
                (Some(a), Some(b), Some(bn)) => format!("{n} {a}.{b}.{bn}"),
                _ => n,
            });
            break;
        }
    }
    c
}

fn u16s(d: &[u8], o: usize, n: usize) -> Option<String> {
    let b = d.get(o..o.checked_add(n.checked_mul(2)?)?)?;
    let u: Vec<u16> = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|x| u16::from_le_bytes(*x))
        .collect();
    Some(
        String::from_utf16_lossy(&u)
            .trim_end_matches('\0')
            .to_string(),
    )
}

/// Parse a listing record.
pub fn parse_listing(d: &[u8]) -> Result<Vec<Entry>, String> {
    let n = le(d, 0, 4).ok_or("listing too short")?;
    if n > MAX_ENTRIES || n > d.len() as u64 / 8 {
        return Err(format!("listing of {n} entries is implausible"));
    }
    let mut out = Vec::with_capacity(n as usize);
    let mut o = 4usize;
    let bad = || "listing entry runs past the record".to_string();
    for _ in 0..n {
        let pl = le(d, o, 4).ok_or_else(bad)? as usize;
        let path = u16s(d, o + 4, pl).ok_or_else(bad)?;
        o += 4 + 2 * pl;
        let rest = le(d, o, 4).ok_or_else(bad)? as usize;
        let rs = o + 4;
        let next = rs
            .checked_add(rest.checked_mul(2).ok_or_else(bad)?)
            .ok_or_else(bad)?;
        if next > d.len() {
            return Err(bad());
        }
        let mut q = rs;
        let nl = le(d, q, 4).ok_or_else(bad)? as usize;
        q += 4 + 2 * nl;
        let bl = le(d, q, 4).ok_or_else(bad)? as usize;
        q += 4 + 2 * bl;
        let mt = le(d, q, 8).ok_or_else(bad)?;
        let size = le(d, q + 12, 8).ok_or_else(bad)?;
        let meta = le(d, q + 28, 8).ok_or_else(bad)?;
        let kind = le(d, q + 36, 4).ok_or_else(bad)? as u32;
        let changed = le(d, q + 48, 4).ok_or_else(bad)? == 1;
        let mut link = None;
        if kind == 0x96 {
            // The junction target: u32 length then UTF-16 at the end.
            let tail = q + 56;
            if let Some(k) = d.get(tail..next).and_then(|t| {
                (0..t.len().saturating_sub(4)).find(|&i| {
                    let l = le(t, i, 4).unwrap_or(0) as usize;
                    l > 0 && i + 4 + 2 * l == t.len()
                })
            }) {
                let l = le(d, tail + k, 4).unwrap_or(0) as usize;
                link = u16s(d, tail + k + 4, l);
            }
        }
        out.push(Entry {
            path,
            kind: EntryKind::from(kind),
            size,
            mtime_ms: mt,
            meta,
            changed,
            link,
        });
        o = next;
    }
    Ok(out)
}

/// A short summary for people.
pub fn describe(a: &Archive) -> String {
    let mut s = String::new();
    for sl in &a.slices {
        s.push_str(&format!(
            "version {} ({}){}{}\n",
            sl.number,
            sl.kind,
            sl.created
                .as_deref()
                .map(|c| format!(", {c}"))
                .unwrap_or_default(),
            sl.problem
                .as_deref()
                .map(|p| format!(": {p}"))
                .unwrap_or_default()
        ));
    }
    s
}
