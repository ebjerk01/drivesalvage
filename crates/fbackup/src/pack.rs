// SPDX-License-Identifier: GPL-3.0-or-later
//! Pack files: many blobs (file chunks and folder listings) in one file,
//! each with its own self-describing header, followed by a table of
//! contents. A pack is named by the SHA-256 of all its bytes and never
//! changes after it is written. See docs/FBACKUP-FORMAT.md, "Packs".
//!
//! Provenance: original code; our own format. LZ4 block format via
//! lz4_flex; raw deflate (RFC 1951) via flate2 with miniz_oxide.

use std::fs::File;
use std::io::{Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::format::{Le, KNOWN_FLAGS, MAX_BLOB, VERSION};
use crate::{io_err, Error, Id, Result};

pub const PACK_MAGIC: &[u8; 8] = b"DSFBPACK";
pub const BLOB_MAGIC: &[u8; 4] = b"DSFB";
pub const END_MAGIC: &[u8; 8] = b"DSFBEND\0";
pub const PACK_HEADER: u64 = 16;
pub const BLOB_HEADER: usize = 48;
pub const TABLE_ENTRY: usize = 56;
pub const FOOTER: usize = 56;
/// Packs larger than this are refused by readers (hostile input).
pub const MAX_PACK: u64 = 4 << 30;

/// What a blob holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// A chunk of file content.
    Data,
    /// A folder listing ([`crate::tree::Tree`]).
    Tree,
}

impl Kind {
    pub fn code(self) -> u8 {
        match self {
            Kind::Data => 0,
            Kind::Tree => 1,
        }
    }

    pub fn from_code(c: u8) -> Option<Kind> {
        match c {
            0 => Some(Kind::Data),
            1 => Some(Kind::Tree),
            _ => None,
        }
    }
}

/// How a blob is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Compression {
    None,
    #[default]
    Lz4,
    Deflate,
}

impl Compression {
    pub fn code(self) -> u8 {
        match self {
            Compression::None => 0,
            Compression::Lz4 => 1,
            Compression::Deflate => 2,
        }
    }

    pub fn from_code(c: u8) -> Option<Compression> {
        match c {
            0 => Some(Compression::None),
            1 => Some(Compression::Lz4),
            2 => Some(Compression::Deflate),
            _ => None,
        }
    }

    pub fn parse(s: &str) -> Option<Compression> {
        match s {
            "none" | "off" => Some(Compression::None),
            "lz4" | "fast" => Some(Compression::Lz4),
            "deflate" | "max" => Some(Compression::Deflate),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Compression::None => "none",
            Compression::Lz4 => "lz4",
            Compression::Deflate => "deflate",
        }
    }
}

/// Compresses `data` with `mode`; keeps it as it is when that does not save
/// at least 1/32.
pub fn compress(data: &[u8], mode: Compression) -> (Compression, Vec<u8>) {
    let out = match mode {
        Compression::None => None,
        Compression::Lz4 => Some(lz4_flex::block::compress(data)),
        Compression::Deflate => {
            let mut e = flate2::write::DeflateEncoder::new(
                Vec::with_capacity(data.len() / 2),
                flate2::Compression::new(6),
            );
            e.write_all(data).ok().and_then(|_| e.finish().ok())
        }
    };
    match out {
        Some(o) if o.len() + data.len() / 32 < data.len() => (mode, o),
        _ => (Compression::None, data.to_vec()),
    }
}

/// Undoes [`compress`]; the result must be exactly `raw_len` bytes.
pub fn decompress(comp: Compression, stored: &[u8], raw_len: u32) -> Result<Vec<u8>> {
    if raw_len > MAX_BLOB {
        return Err(Error::Corrupt(format!("blob of {raw_len} bytes")));
    }
    // Neither format can expand data beyond these ratios: reject before
    // allocating for a hostile header.
    let limit = match comp {
        Compression::None => stored.len() as u64,
        Compression::Lz4 => stored.len() as u64 * 256 + 64,
        Compression::Deflate => stored.len() as u64 * 1100 + 64,
    };
    if u64::from(raw_len) > limit {
        return Err(Error::Corrupt(format!(
            "{} bytes cannot hold a {raw_len}-byte blob",
            stored.len()
        )));
    }
    let n = raw_len as usize;
    let out = match comp {
        Compression::None => stored.to_vec(),
        Compression::Lz4 => lz4_flex::block::decompress(stored, n)
            .map_err(|e| Error::Corrupt(format!("lz4: {e}")))?,
        Compression::Deflate => {
            let mut out = Vec::with_capacity(n);
            flate2::read::DeflateDecoder::new(stored)
                .take(u64::from(raw_len) + 1)
                .read_to_end(&mut out)
                .map_err(|e| Error::Corrupt(format!("deflate: {e}")))?;
            out
        }
    };
    if out.len() != n {
        return Err(Error::Corrupt(format!(
            "blob decompressed to {} bytes, expected {n}",
            out.len()
        )));
    }
    Ok(out)
}

/// One blob in a pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub id: Id,
    pub kind: Kind,
    pub comp: Compression,
    pub raw_len: u32,
    pub stored_len: u32,
    /// Offset of the blob header in the pack.
    pub offset: u64,
}

impl Entry {
    /// Offset just past the blob.
    pub fn end(&self) -> u64 {
        self.offset + BLOB_HEADER as u64 + u64::from(self.stored_len)
    }

    fn header(&self) -> [u8; BLOB_HEADER] {
        let mut h = [0u8; BLOB_HEADER];
        h[..4].copy_from_slice(BLOB_MAGIC);
        h[4] = self.kind.code();
        h[5] = self.comp.code();
        // h[6..8]: flags, 0.
        h[8..12].copy_from_slice(&self.raw_len.to_le_bytes());
        h[12..16].copy_from_slice(&self.stored_len.to_le_bytes());
        h[16..48].copy_from_slice(&self.id.0);
        h
    }

    /// Parses a blob header (`offset` is where it was found).
    fn parse_header(b: &[u8], offset: u64) -> Option<Entry> {
        let mut r = Le::new(b);
        if r.take(4)? != BLOB_MAGIC {
            return None;
        }
        let kind = Kind::from_code(r.u8()?)?;
        let comp = Compression::from_code(r.u8()?)?;
        if r.u16()? & !KNOWN_FLAGS != 0 {
            return None;
        }
        let raw_len = r.u32()?;
        let stored_len = r.u32()?;
        if raw_len > MAX_BLOB || stored_len > MAX_BLOB {
            return None;
        }
        Some(Entry {
            id: r.id()?,
            kind,
            comp,
            raw_len,
            stored_len,
            offset,
        })
    }
}

/// Where pack `id` lives in a repository.
pub fn pack_path(root: &Path, id: &Id) -> PathBuf {
    let h = id.hex();
    root.join("packs").join(&h[..2]).join(format!("{h}.pack"))
}

/// Its parity sidecar.
pub fn parity_path(root: &Path, id: &Id) -> PathBuf {
    pack_path(root, id).with_extension("ecc")
}

/// Writes one pack into a temporary file; [`PackWriter::finish`] gives its
/// id once all bytes are written and synced.
pub struct PackWriter {
    file: std::io::BufWriter<File>,
    pub tmp: PathBuf,
    hasher: Sha256,
    pos: u64,
    entries: Vec<Entry>,
}

impl PackWriter {
    pub fn create(tmp: PathBuf) -> Result<PackWriter> {
        let f = File::options()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| io_err(tmp.display(), e))?;
        let mut w = PackWriter {
            file: std::io::BufWriter::with_capacity(1 << 20, f),
            tmp,
            hasher: Sha256::new(),
            pos: 0,
            entries: Vec::new(),
        };
        let mut h = [0u8; PACK_HEADER as usize];
        h[..8].copy_from_slice(PACK_MAGIC);
        h[8..10].copy_from_slice(&VERSION.to_le_bytes());
        w.write(&h)?;
        Ok(w)
    }

    fn write(&mut self, b: &[u8]) -> Result<()> {
        self.file
            .write_all(b)
            .map_err(|e| io_err(self.tmp.display(), e))?;
        self.hasher.update(b);
        self.pos += b.len() as u64;
        Ok(())
    }

    /// Bytes written so far.
    pub fn len(&self) -> u64 {
        self.pos
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Adds a blob already compressed as `comp`.
    pub fn add(
        &mut self,
        id: Id,
        kind: Kind,
        comp: Compression,
        raw_len: u32,
        stored: &[u8],
    ) -> Result<Entry> {
        let stored_len = u32::try_from(stored.len())
            .ok()
            .filter(|n| *n <= MAX_BLOB)
            .ok_or_else(|| Error::Invalid("a blob over 256 MiB".into()))?;
        let e = Entry {
            id,
            kind,
            comp,
            raw_len,
            stored_len,
            offset: self.pos,
        };
        self.write(&e.header())?;
        self.write(stored)?;
        self.entries.push(e);
        Ok(e)
    }

    /// Writes the table and footer and syncs the file. Returns the pack id
    /// (the SHA-256 of the whole file), its entries and size; the file is
    /// still at `tmp`.
    pub fn finish(mut self) -> Result<(Id, Vec<Entry>, u64)> {
        let table_off = self.pos;
        let mut table = Vec::with_capacity(self.entries.len() * TABLE_ENTRY);
        for e in &self.entries {
            table.extend_from_slice(&e.header());
            table.extend_from_slice(&e.offset.to_le_bytes());
        }
        let mut footer = Vec::with_capacity(FOOTER);
        footer.extend_from_slice(&table_off.to_le_bytes());
        footer.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        footer.extend_from_slice(&0u32.to_le_bytes());
        footer.extend_from_slice(&Id::of(&table).0);
        footer.extend_from_slice(END_MAGIC);
        self.write(&table)?;
        self.write(&footer)?;
        let f = self
            .file
            .into_inner()
            .map_err(|e| io_err(self.tmp.display(), e.into_error()))?;
        f.sync_all().map_err(|e| io_err(self.tmp.display(), e))?;
        Ok((Id(self.hasher.finalize().into()), self.entries, self.pos))
    }
}

/// Opens a pack for reading, refusing absurd sizes.
pub fn open(path: &Path) -> Result<(File, u64)> {
    let f = File::open(path).map_err(|e| io_err(path.display(), e))?;
    let len = f.metadata().map_err(|e| io_err(path.display(), e))?.len();
    if len > MAX_PACK {
        return Err(Error::Corrupt(format!(
            "{}: {len} bytes is too large for a pack",
            path.display()
        )));
    }
    Ok((f, len))
}

/// Reads the table of contents of a pack (`len`: the file size).
pub fn read_table(f: &File, len: u64) -> Result<Vec<Entry>> {
    let bad = |m: &str| Error::Corrupt(format!("pack table: {m}"));
    if len < PACK_HEADER + FOOTER as u64 {
        return Err(bad("file too short"));
    }
    let mut head = [0u8; PACK_HEADER as usize];
    f.read_exact_at(&mut head, 0)
        .map_err(|e| Error::Io(e.to_string()))?;
    check_pack_header(&head)?;
    let mut foot = [0u8; FOOTER];
    f.read_exact_at(&mut foot, len - FOOTER as u64)
        .map_err(|e| Error::Io(e.to_string()))?;
    let mut r = Le::new(&foot);
    let table_off = r.u64().ok_or_else(|| bad("footer"))?;
    let count = u64::from(r.u32().ok_or_else(|| bad("footer"))?);
    r.u32();
    let hash = r.id().ok_or_else(|| bad("footer"))?;
    if r.take(8) != Some(END_MAGIC.as_slice()) {
        return Err(bad("no end marker"));
    }
    let table_len = count * TABLE_ENTRY as u64;
    if table_off < PACK_HEADER || table_off.checked_add(table_len) != Some(len - FOOTER as u64) {
        return Err(bad("inconsistent table position"));
    }
    let mut table = vec![0u8; table_len as usize];
    f.read_exact_at(&mut table, table_off)
        .map_err(|e| Error::Io(e.to_string()))?;
    if Id::of(&table) != hash {
        return Err(bad("checksum mismatch"));
    }
    let mut out = Vec::with_capacity(count as usize);
    for t in table.as_chunks::<TABLE_ENTRY>().0 {
        let off = u64::from_le_bytes(t[BLOB_HEADER..].try_into().unwrap_or_default());
        let e = Entry::parse_header(&t[..BLOB_HEADER], off).ok_or_else(|| bad("bad entry"))?;
        if off < PACK_HEADER || e.end() > table_off {
            return Err(bad("entry outside the pack"));
        }
        out.push(e);
    }
    Ok(out)
}

fn check_pack_header(head: &[u8]) -> Result<()> {
    let mut r = Le::new(head);
    if r.take(8) != Some(PACK_MAGIC.as_slice()) {
        return Err(Error::Corrupt("not a pack file".into()));
    }
    let v = r.u16().unwrap_or(0);
    let flags = r.u16().unwrap_or(0);
    if v != VERSION {
        return Err(Error::Unsupported(format!("pack format version {v}")));
    }
    if flags & !KNOWN_FLAGS != 0 {
        return Err(Error::Unsupported(format!(
            "pack flags {flags:#06x} (an encrypted or newer repository)"
        )));
    }
    Ok(())
}

/// Reads blob `e` from an open pack and checks it: header, decompression
/// and SHA-256. Returns the plain bytes.
pub fn read_blob(f: &File, e: &Entry) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; BLOB_HEADER + e.stored_len as usize];
    f.read_exact_at(&mut buf, e.offset)
        .map_err(|err| Error::Io(format!("blob {}: {err}", e.id.short())))?;
    let h = Entry::parse_header(&buf[..BLOB_HEADER], e.offset)
        .ok_or_else(|| Error::Corrupt(format!("blob {}: bad header", e.id.short())))?;
    if h != *e {
        return Err(Error::Corrupt(format!(
            "blob {}: header does not match the index",
            e.id.short()
        )));
    }
    let data = decompress(e.comp, &buf[BLOB_HEADER..], e.raw_len)
        .map_err(|err| Error::Corrupt(format!("blob {}: {err}", e.id.short())))?;
    if Id::of(&data) != e.id {
        return Err(Error::Corrupt(format!(
            "blob {}: content does not match its id",
            e.id.short()
        )));
    }
    Ok(data)
}

/// Checks blob `e` inside a pack held in memory; returns the plain bytes.
pub fn blob_in(bytes: &[u8], e: &Entry) -> Result<Vec<u8>> {
    let start = usize::try_from(e.offset).unwrap_or(usize::MAX);
    let end = usize::try_from(e.end()).unwrap_or(usize::MAX);
    let b = bytes
        .get(start..end)
        .ok_or_else(|| Error::Corrupt(format!("blob {}: outside the pack", e.id.short())))?;
    match Entry::parse_header(&b[..BLOB_HEADER], e.offset) {
        Some(h) if h == *e => {}
        _ => return Err(Error::Corrupt(format!("blob {}: bad header", e.id.short()))),
    }
    let data = decompress(e.comp, &b[BLOB_HEADER..], e.raw_len)?;
    if Id::of(&data) != e.id {
        return Err(Error::Corrupt(format!(
            "blob {}: content does not match its id",
            e.id.short()
        )));
    }
    Ok(data)
}

/// Parses the table of a pack held in memory.
pub fn table_in(bytes: &[u8]) -> Result<Vec<Entry>> {
    struct Mem<'a>(&'a [u8]);
    impl Mem<'_> {
        fn at(&self, off: u64, n: usize) -> Result<&[u8]> {
            let s = usize::try_from(off).unwrap_or(usize::MAX);
            self.0
                .get(s..s.saturating_add(n))
                .ok_or_else(|| Error::Corrupt("pack table: outside the file".into()))
        }
    }
    let m = Mem(bytes);
    let len = bytes.len() as u64;
    let bad = |s: &str| Error::Corrupt(format!("pack table: {s}"));
    if len < PACK_HEADER + FOOTER as u64 {
        return Err(bad("file too short"));
    }
    check_pack_header(m.at(0, PACK_HEADER as usize)?)?;
    let mut r = Le::new(m.at(len - FOOTER as u64, FOOTER)?);
    let table_off = r.u64().ok_or_else(|| bad("footer"))?;
    let count = u64::from(r.u32().ok_or_else(|| bad("footer"))?);
    r.u32();
    let hash = r.id().ok_or_else(|| bad("footer"))?;
    if r.take(8) != Some(END_MAGIC.as_slice()) {
        return Err(bad("no end marker"));
    }
    let table_len = count * TABLE_ENTRY as u64;
    if table_off < PACK_HEADER || table_off.checked_add(table_len) != Some(len - FOOTER as u64) {
        return Err(bad("inconsistent table position"));
    }
    let table = m.at(table_off, table_len as usize)?;
    if Id::of(table) != hash {
        return Err(bad("checksum mismatch"));
    }
    let mut out = Vec::with_capacity(count as usize);
    for t in table.as_chunks::<TABLE_ENTRY>().0 {
        let off = u64::from_le_bytes(t[BLOB_HEADER..].try_into().unwrap_or_default());
        let e = Entry::parse_header(&t[..BLOB_HEADER], off).ok_or_else(|| bad("bad entry"))?;
        if off < PACK_HEADER || e.end() > table_off {
            return Err(bad("entry outside the pack"));
        }
        out.push(e);
    }
    Ok(out)
}

/// Reads the stored (still compressed) bytes of blob `e`, header checked.
pub fn read_stored(f: &File, e: &Entry) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; BLOB_HEADER + e.stored_len as usize];
    f.read_exact_at(&mut buf, e.offset)
        .map_err(|err| Error::Io(format!("blob {}: {err}", e.id.short())))?;
    match Entry::parse_header(&buf[..BLOB_HEADER], e.offset) {
        Some(h) if h == *e => Ok(buf.split_off(BLOB_HEADER)),
        _ => Err(Error::Corrupt(format!("blob {}: bad header", e.id.short()))),
    }
}

/// Finds every intact blob in a pack by scanning for blob headers, for a
/// pack whose table is damaged. Blobs whose content does not match their
/// id are left out.
pub fn scan(bytes: &[u8]) -> Vec<Entry> {
    let mut out = Vec::new();
    let mut pos = PACK_HEADER as usize;
    // The table holds copies of the blob headers: stop where it starts when
    // the footer still says so.
    let mut limit = bytes.len();
    if bytes.len() >= FOOTER && bytes.ends_with(END_MAGIC) {
        let f = &bytes[bytes.len() - FOOTER..];
        let off = u64::from_le_bytes(f[..8].try_into().unwrap_or_default());
        if off >= PACK_HEADER && off < (bytes.len() - FOOTER) as u64 {
            limit = off as usize;
        }
    }
    let bytes = &bytes[..limit];
    while pos + BLOB_HEADER <= bytes.len() {
        if &bytes[pos..pos + 4] != BLOB_MAGIC {
            pos += 1;
            continue;
        }
        if let Some(e) = Entry::parse_header(&bytes[pos..pos + BLOB_HEADER], pos as u64) {
            let end = pos + BLOB_HEADER + e.stored_len as usize;
            if end <= bytes.len() {
                let ok = decompress(e.comp, &bytes[pos + BLOB_HEADER..end], e.raw_len)
                    .is_ok_and(|d| Id::of(&d) == e.id);
                if ok {
                    out.push(e);
                    pos = end;
                    continue;
                }
            }
        }
        pos += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{noise, TempDir};

    fn sample(dir: &TempDir) -> (PathBuf, Id, Vec<Entry>, Vec<Vec<u8>>) {
        let mut w = PackWriter::create(dir.join("p.tmp")).unwrap();
        let blobs = vec![
            noise(1, 5000),
            vec![7u8; 9000],
            b"{\"tree\":1}".to_vec(),
            Vec::new(),
        ];
        for (i, b) in blobs.iter().enumerate() {
            let mode = [
                Compression::Lz4,
                Compression::Lz4,
                Compression::Deflate,
                Compression::None,
            ][i];
            let (c, s) = compress(b, mode);
            let kind = if i == 2 { Kind::Tree } else { Kind::Data };
            w.add(Id::of(b), kind, c, b.len() as u32, &s).unwrap();
        }
        let (id, entries, size) = w.finish().unwrap();
        let p = dir.join("p.tmp");
        assert_eq!(std::fs::metadata(&p).unwrap().len(), size);
        assert_eq!(Id::of(&std::fs::read(&p).unwrap()), id);
        (p, id, entries, blobs)
    }

    #[test]
    fn write_read_scan() {
        let d = TempDir::new("pack");
        let (p, _, entries, blobs) = sample(&d);
        // Incompressible noise is kept as it is; zeros compress.
        assert_eq!(entries[0].comp, Compression::None);
        assert_eq!(entries[1].comp, Compression::Lz4);
        assert!(entries[1].stored_len < 200);
        let (f, len) = open(&p).unwrap();
        let t = read_table(&f, len).unwrap();
        assert_eq!(t, entries);
        for (e, b) in t.iter().zip(&blobs) {
            assert_eq!(&read_blob(&f, e).unwrap(), b);
        }
        let bytes = std::fs::read(&p).unwrap();
        assert_eq!(scan(&bytes), entries);
    }

    #[test]
    fn damage_is_detected_never_panics() {
        let d = TempDir::new("packfuzz");
        let (p, _, entries, _) = sample(&d);
        let good = std::fs::read(&p).unwrap();
        let q = d.join("bad");
        let mut seed = 99u64;
        for round in 0..400 {
            let mut b = good.clone();
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            match round % 3 {
                0 => {
                    let i = (seed >> 20) as usize % b.len();
                    b[i] ^= 1 << (seed % 8);
                }
                1 => b.truncate((seed >> 20) as usize % b.len()),
                _ => {
                    let i = (seed >> 20) as usize % b.len();
                    for x in &mut b[i..(i + 64).min(good.len())] {
                        *x = (seed >> 7) as u8;
                    }
                }
            }
            std::fs::write(&q, &b).unwrap();
            let (f, len) = open(&q).unwrap();
            if let Ok(t) = read_table(&f, len) {
                for e in &t {
                    let _ = read_blob(&f, e);
                }
            }
            for e in &entries {
                // A changed byte inside a blob is caught by its hash.
                if let Ok(data) = read_blob(&f, e) {
                    assert_eq!(Id::of(&data), e.id);
                }
            }
            for e in scan(&b) {
                assert!(entries.iter().any(|x| x.id == e.id));
            }
        }
        assert!(decompress(Compression::Lz4, &[0xff; 10], 100).is_err());
        assert!(decompress(Compression::Deflate, &[0xff; 10], 100).is_err());
        assert!(decompress(Compression::None, &[1, 2], 3).is_err());
        assert!(decompress(Compression::None, &[], MAX_BLOB + 1).is_err());
    }
}
