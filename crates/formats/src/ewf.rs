// SPDX-License-Identifier: GPL-3.0-or-later
//! Expert Witness Compression Format (EWF, EnCase `.E01` and the SMART/EWF-S01
//! variant), read only, over one or more segment files.
//!
//! Layout (little-endian):
//! - each segment file starts with a 13-byte header: the signature
//!   `EVF 09 0D 0A FF 00`, a byte 1, the segment number (16 bits) and two zero
//!   bytes; segments are named `.E01` ... `.E99`, then `.EAA` ... `.EZZ`,
//!   `.FAA` ...;
//! - then a chain of sections, each with a 76-byte descriptor: the type (16
//!   bytes, NUL padded), the offset of the next section in the file, the
//!   section size (descriptor included), padding, and an Adler-32 of the first
//!   72 bytes;
//! - `header` / `header2`: zlib-compressed case information (`header2` in
//!   UTF-16LE): a count line, `main`, a line of tab-separated keys (c case
//!   number, n evidence number, a description, e examiner, t notes, av / ov
//!   software and OS, m / u acquisition and system date) and a line of values;
//! - `volume` / `disk` (`data` repeats it): chunk count, sectors per chunk,
//!   bytes per sector, sector count;
//! - `sectors`: the chunk data; `table` (and its copy `table2`): entry count,
//!   base offset, an Adler-32 of the table header, 32-bit entries (bit 31:
//!   compressed; bits 0-30: offset from the base), an Adler-32 of the entries.
//!   A compressed chunk is a zlib stream; an uncompressed chunk is followed by
//!   its Adler-32. A chunk's stored size runs to the next entry (the last one to
//!   the end of its `sectors` section);
//! - `hash` (MD5) and `digest` (MD5, SHA-1) of the media, checked by
//!   `container::check`; `error2` lists the sectors the acquisition could not
//!   read (reported as notes: they hold no real data);
//! - `next` continues in the next segment, `done` ends the image.
//!
//! A damaged table falls back to its `table2` copy. A chunk that does not
//! decompress or whose checksum does not match is a read error naming it.
//! EWF2 (`.Ex01`) and logical evidence files (`.L01`, `.Lx01`) are refused.
//!
//! Provenance: Joachim Metz, "Expert Witness Compression Format (EWF)" and
//! "EWF specification" documents of the libewf project (documentation only,
//! no code), and RFC 1950 (zlib, Adler-32). Original code; validated against
//! `ewfacquire` / `ewfexport` from ewf-tools (black box).

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::container::{
    adler32, bad, hex, le16, le32, le64, pread, pread_vec, ChecksumCheck, ContainerInfo,
    ContainerKind, Decoder, Progress, Reader, MAX_CHUNK, MAX_TABLE,
};
use crate::error::FormatError;

/// EWF (E01/S01) segment signature.
pub const SIGNATURE: &[u8; 8] = b"EVF\x09\x0d\x0a\xff\x00";
const EVF2: &[u8; 8] = b"EVF2\x0d\x0a\x81\x00";
const LVF: &[u8; 8] = b"LVF\x09\x0d\x0a\xff\x00";
const LEF2: &[u8; 8] = b"LEF2\x0d\x0a\x81\x00";
/// Most segment files followed.
const MAX_SEGMENTS: u32 = 14_000;
/// Most sections read in one segment.
const MAX_SECTIONS: usize = 1 << 20;

/// Whether `head` starts an EWF family file (including the refused ones).
pub fn is_ewf(head: &[u8]) -> bool {
    [SIGNATURE, EVF2, LVF, LEF2]
        .iter()
        .any(|s| head.starts_with(&s[..]))
}

fn unsupported(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, msg.into())
}

/// One table of chunk offsets.
struct Table {
    seg: usize,
    /// File offset of the first entry (and of the `table2` copy's).
    entries: u64,
    alt: Option<(u64, u64)>,
    count: u64,
    base: u64,
    /// Where the last chunk's data ends.
    last_end: u64,
    first_chunk: u64,
    /// Whether the header checksum matched.
    header_ok: bool,
}

/// An opened EWF image.
pub struct Ewf {
    segs: Vec<(PathBuf, File, u64)>,
    tables: Vec<Table>,
    chunk: u64,
    size: u64,
    chunks: u64,
    cache_table: Option<(usize, Vec<u32>)>,
    cache_chunk: Option<(u64, Vec<u8>)>,
    md5: Option<[u8; 16]>,
    sha1: Option<[u8; 20]>,
    variant: String,
    fields: Vec<(String, String)>,
    notes: Vec<String>,
}

/// The name of segment `n` (1-based) beside `first`.
pub fn segment_path(first: &Path, n: u32) -> PathBuf {
    let ext = first
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_else(|| "E01".into());
    let lower = ext.chars().next().is_some_and(|c| c.is_ascii_lowercase());
    let lead = ext.chars().next().unwrap_or('E').to_ascii_uppercase() as u8;
    let s = if n <= 99 {
        format!("{}{n:02}", lead as char)
    } else {
        let k = n - 100;
        let c0 = lead + (k / 676) as u8;
        let c1 = b'A' + ((k / 26) % 26) as u8;
        let c2 = b'A' + (k % 26) as u8;
        String::from_utf8_lossy(&[c0, c1, c2]).into_owned()
    };
    first.with_extension(if lower { s.to_ascii_lowercase() } else { s })
}

fn section_type(d: &[u8]) -> String {
    let end = d[..16].iter().position(|&c| c == 0).unwrap_or(16);
    String::from_utf8_lossy(&d[..end]).into_owned()
}

fn inflate(data: &[u8], cap: usize) -> io::Result<Vec<u8>> {
    let mut d = flate2::read::ZlibDecoder::new(data);
    let mut out = Vec::new();
    d.by_ref().take(cap as u64 + 1).read_to_end(&mut out)?;
    if out.len() > cap {
        return Err(bad("a compressed section is larger than accepted"));
    }
    Ok(out)
}

fn case_info(raw: &[u8], fields: &mut Vec<(String, String)>) {
    let text = if raw.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = raw[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(raw).into_owned()
    };
    let lines: Vec<&str> = text.lines().map(|l| l.trim_end_matches('\r')).collect();
    let Some(i) = lines.iter().position(|l| *l == "main") else {
        return;
    };
    let (Some(keys), Some(vals)) = (lines.get(i + 1), lines.get(i + 2)) else {
        return;
    };
    for (k, v) in keys.split('\t').zip(vals.split('\t')) {
        let name = match k {
            "c" => "case number",
            "n" => "evidence number",
            "a" => "description",
            "e" => "examiner",
            "t" => "notes",
            "av" => "acquisition software",
            "ov" => "acquisition OS",
            "m" => "acquired",
            "md" => "model",
            "sn" => "serial number",
            _ => continue,
        };
        if !v.trim().is_empty() {
            fields.push((name.to_string(), v.trim().to_string()));
        }
    }
}

impl Ewf {
    /// Opens the image whose first segment is `path`.
    pub fn open(path: &Path) -> io::Result<Ewf> {
        let mut e = Ewf {
            segs: Vec::new(),
            tables: Vec::new(),
            chunk: 0,
            size: 0,
            chunks: 0,
            cache_table: None,
            cache_chunk: None,
            md5: None,
            sha1: None,
            variant: "EWF-E01".into(),
            fields: Vec::new(),
            notes: Vec::new(),
        };
        let mut have_case = false;
        let mut volume: Option<(u64, u64, u64, u64)> = None; // chunks, spc, bps, sectors
        let mut errors: Vec<(u64, u64)> = Vec::new();
        let mut done = false;
        let mut n = 1u32;
        let mut p = path.to_path_buf();
        while !done {
            let m = std::fs::metadata(&p).map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!("segment {} ({}): {err}", n, p.display()),
                )
            })?;
            if !m.is_file() {
                return Err(bad(format!(
                    "segment {} is not a regular file",
                    p.display()
                )));
            }
            let f = File::open(&p)?;
            let len = m.len();
            let mut fh = [0u8; 13];
            if len < 13 + 76 {
                return Err(bad(format!("segment {} is too short", p.display())));
            }
            pread(&f, 0, &mut fh)?;
            if fh.starts_with(EVF2) {
                return Err(unsupported(
                    "EWF2 (.Ex01) images are not supported; export to E01 or raw with ewfexport",
                ));
            }
            if fh.starts_with(LVF) || fh.starts_with(LEF2) {
                return Err(unsupported(
                    "a logical evidence file (.L01/.Lx01) holds files, not a disk image",
                ));
            }
            if !fh.starts_with(SIGNATURE) {
                return Err(bad(format!("segment {} has no EWF signature", p.display())));
            }
            let segno = u32::from(le16(&fh, 9));
            if segno != n {
                return Err(bad(if n == 1 {
                    format!(
                        "{} is segment {segno}; open the first segment (.E01)",
                        p.display()
                    )
                } else {
                    format!("{} says it is segment {segno}, expected {n}", p.display())
                }));
            }
            let seg = e.segs.len();
            let mut sectors_ranges: Vec<(u64, u64)> = Vec::new();
            let mut seg_tables: Vec<usize> = Vec::new();
            let mut at = 13u64;
            let mut next_seg = false;
            for _ in 0..MAX_SECTIONS {
                if at + 76 > len {
                    e.notes.push(format!(
                        "segment {n} ends inside its section chain (truncated?)"
                    ));
                    done = true;
                    break;
                }
                let mut d = [0u8; 76];
                pread(&f, at, &mut d)?;
                let t = section_type(&d);
                let next = le64(&d, 16);
                let size = le64(&d, 24);
                if adler32(&d[..72]) != le32(&d, 72) {
                    e.notes.push(format!(
                        "segment {n}: the {t:?} section descriptor at {at} has a bad checksum"
                    ));
                }
                let data = at + 76;
                let data_len = size.saturating_sub(76).min(len.saturating_sub(data));
                match t.as_str() {
                    "header" | "header2" if !have_case || t == "header2" => {
                        if let Ok(c) = pread_vec(&f, data, data_len, 1 << 20, "header") {
                            if let Ok(raw) = inflate(&c, 1 << 20) {
                                let mut fl = Vec::new();
                                case_info(&raw, &mut fl);
                                if !fl.is_empty() && !have_case {
                                    e.fields.extend(fl);
                                    have_case = true;
                                }
                            }
                        }
                    }
                    "volume" | "disk" | "data" if volume.is_none() => {
                        let v = pread_vec(&f, data, data_len.min(1052), 1052, "volume")?;
                        if v.len() >= 20 {
                            let sectors = if v.len() >= 24 && data_len >= 1052 {
                                le64(&v, 16)
                            } else {
                                u64::from(le32(&v, 16))
                            };
                            volume = Some((
                                u64::from(le32(&v, 4)),
                                u64::from(le32(&v, 8)),
                                u64::from(le32(&v, 12)),
                                sectors,
                            ));
                            if data_len < 1052 {
                                e.variant = "EWF-S01 (SMART)".into();
                            }
                            if v.len() >= 53 && data_len >= 1052 {
                                e.fields
                                    .push(("compression level".into(), v[52].to_string()));
                            }
                        }
                    }
                    "sectors" => sectors_ranges.push((data, data + data_len)),
                    "table" | "table2" => {
                        let h = pread_vec(&f, data, 24.min(data_len), 24, "table header")?;
                        if h.len() < 24 {
                            e.notes
                                .push(format!("segment {n}: a {t} section is cut short"));
                        } else {
                            let count = u64::from(le32(&h, 0));
                            let header_ok = adler32(&h[..20]) == le32(&h, 20);
                            let base = le64(&h, 8);
                            let entries = data + 24;
                            let fits = entries + count * 4 <= len && count * 4 <= MAX_TABLE;
                            if t == "table2" {
                                if let Some(&last) = seg_tables.last() {
                                    let tb: &mut Table = &mut e.tables[last];
                                    if tb.alt.is_none() && tb.count == count && fits {
                                        tb.alt = Some((entries, base));
                                    }
                                }
                            } else if !fits {
                                e.notes.push(format!(
                                    "segment {n}: a table of {count} entries lies outside the file"
                                ));
                            } else {
                                seg_tables.push(e.tables.len());
                                e.tables.push(Table {
                                    seg,
                                    entries,
                                    alt: None,
                                    count,
                                    base,
                                    last_end: data + data_len,
                                    first_chunk: 0,
                                    header_ok,
                                });
                            }
                        }
                    }
                    "hash" if data_len >= 16 => {
                        let v = pread_vec(&f, data, 16, 16, "hash")?;
                        let mut h = [0u8; 16];
                        h.copy_from_slice(&v);
                        e.md5 = Some(h);
                    }
                    "digest" if data_len >= 36 => {
                        let v = pread_vec(&f, data, 36, 36, "digest")?;
                        let mut h = [0u8; 16];
                        h.copy_from_slice(&v[..16]);
                        e.md5 = Some(h);
                        let mut s = [0u8; 20];
                        s.copy_from_slice(&v[16..36]);
                        e.sha1 = Some(s);
                    }
                    "error2" if data_len >= 520 => {
                        let v = pread_vec(&f, data, data_len.min(1 << 20), 1 << 20, "error2")?;
                        let count = le32(&v, 0) as usize;
                        for k in 0..count.min((v.len() - 520) / 8) {
                            let s = u64::from(le32(&v, 520 + 8 * k));
                            let c = u64::from(le32(&v, 524 + 8 * k));
                            errors.push((s, c));
                        }
                    }
                    "next" => {
                        next_seg = true;
                        break;
                    }
                    "done" => {
                        done = true;
                        break;
                    }
                    _ => {}
                }
                if next <= at || next >= len {
                    if next >= len {
                        e.notes.push(format!(
                            "segment {n}: the section chain points past the end (truncated?)"
                        ));
                    }
                    done = true;
                    break;
                }
                at = next;
            }
            // Where each table's last chunk ends: its sectors section.
            for &ti in &seg_tables {
                let tb = &mut e.tables[ti];
                let mut last_off = None;
                if tb.count > 0 {
                    let mut b = [0u8; 4];
                    if pread(&f, tb.entries + (tb.count - 1) * 4, &mut b).is_ok() {
                        last_off = Some(tb.base + u64::from(le32(&b, 0) & 0x7fff_ffff));
                    }
                }
                if let Some(o) = last_off {
                    tb.last_end = sectors_ranges
                        .iter()
                        .find(|(s, x)| o >= *s && o < *x)
                        .map(|&(_, x)| x)
                        .unwrap_or_else(|| {
                            if o < tb.entries {
                                tb.entries - 24 - 76
                            } else if o < tb.last_end {
                                tb.last_end
                            } else {
                                len
                            }
                        });
                }
            }
            e.segs.push((p.clone(), f, len));
            if next_seg {
                n += 1;
                if n > MAX_SEGMENTS {
                    return Err(bad("too many segment files"));
                }
                p = segment_path(path, n);
            } else {
                done = true;
            }
        }
        let (chunk_count, spc, bps, sectors) =
            volume.ok_or_else(|| bad("no volume (disk) section: not a readable EWF image"))?;
        if bps == 0
            || spc == 0
            || spc.saturating_mul(bps) > MAX_CHUNK
            || (bps % 512 != 0 && bps != 2048)
        {
            return Err(bad(format!(
                "chunk of {spc} sectors of {bps} bytes is not valid"
            )));
        }
        e.chunk = spc * bps;
        e.size = sectors.saturating_mul(bps);
        let mut first = 0u64;
        for t in &mut e.tables {
            t.first_chunk = first;
            first += t.count;
        }
        e.chunks = first;
        let need = e.size.div_ceil(e.chunk);
        if first < need {
            e.notes.push(format!(
                "the tables list {first} chunks, the media needs {need}: the rest reads as an error"
            ));
        }
        if chunk_count != 0 && chunk_count != need {
            e.notes.push(format!(
                "the volume section counts {chunk_count} chunks, the size needs {need}"
            ));
        }
        if e.tables.iter().any(|t| !t.header_ok) {
            e.notes
                .push("a table header checksum does not match (its table2 copy is used)".into());
        }
        e.fields
            .insert(0, ("media size".into(), e.size.to_string()));
        e.fields
            .insert(1, ("bytes per sector".into(), bps.to_string()));
        e.fields
            .insert(2, ("chunk size".into(), e.chunk.to_string()));
        e.fields.push(("segments".into(), e.segs.len().to_string()));
        if let Some(m) = e.md5 {
            e.fields.push(("stored MD5".into(), hex(&m)));
        }
        if let Some(s) = e.sha1 {
            e.fields.push(("stored SHA-1".into(), hex(&s)));
        }
        if !errors.is_empty() {
            let total: u64 = errors.iter().map(|x| x.1).sum();
            let list: Vec<String> = errors
                .iter()
                .take(20)
                .map(|(s, c)| format!("{s}-{}", s + c.saturating_sub(1)))
                .collect();
            e.notes.push(format!(
                "the acquisition could not read {total} sector(s) ({} range(s): {}{}); those \
                 sectors hold no real data",
                errors.len(),
                list.join(", "),
                if errors.len() > 20 { ", ..." } else { "" }
            ));
        }
        Ok(e)
    }

    /// The description for `inspect`.
    pub fn info(&self) -> ContainerInfo {
        ContainerInfo {
            kind: ContainerKind::Ewf,
            path: String::new(),
            file_bytes: 0,
            size: self.size,
            variant: self.variant.clone(),
            fields: self.fields.clone(),
            parents: Vec::new(),
            notes: self.notes.clone(),
        }
    }

    /// The segment files.
    pub fn segments(&self) -> Vec<PathBuf> {
        self.segs.iter().map(|s| s.0.clone()).collect()
    }

    fn table_entries(&mut self, ti: usize) -> io::Result<&[u32]> {
        if self.cache_table.as_ref().is_none_or(|(k, _)| *k != ti) {
            let t = &self.tables[ti];
            let f = &self.segs[t.seg].1;
            let read = |at: u64| -> io::Result<(Vec<u32>, bool)> {
                let raw = pread_vec(f, at, t.count * 4 + 4, MAX_TABLE + 4, "table")?;
                let n = (t.count * 4) as usize;
                let ok = adler32(&raw[..n]) == le32(&raw, n);
                Ok((
                    raw[..n]
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|c| le32(c, 0))
                        .collect(),
                    ok,
                ))
            };
            let (mut v, ok) = read(t.entries).unwrap_or((Vec::new(), false));
            if !ok || !t.header_ok {
                if let Some((alt, _)) = t.alt {
                    if let Ok((w, true)) = read(alt) {
                        v = w;
                    }
                }
            }
            if v.len() as u64 != t.count {
                return Err(bad(format!("chunk table {ti} cannot be read")));
            }
            self.cache_table = Some((ti, v));
        }
        Ok(self
            .cache_table
            .as_ref()
            .map_or(&[][..], |(_, v)| v.as_slice()))
    }

    fn chunk_data(&mut self, ci: u64) -> io::Result<&[u8]> {
        if self.cache_chunk.as_ref().is_none_or(|(k, _)| *k != ci) {
            let ti = self
                .tables
                .partition_point(|t| t.first_chunk + t.count <= ci);
            if ti >= self.tables.len() {
                return Err(bad(format!("chunk {ci} is in no table (missing segment?)")));
            }
            let j = (ci - self.tables[ti].first_chunk) as usize;
            let (e, next) = {
                let ent = self.table_entries(ti)?;
                (ent[j], ent.get(j + 1).copied())
            };
            let t = &self.tables[ti];
            let (path, f, flen) = &self.segs[t.seg];
            let base = t.alt.filter(|_| !t.header_ok).map_or(t.base, |a| a.1);
            let off = base + u64::from(e & 0x7fff_ffff);
            let end = match next {
                Some(x) => base + u64::from(x & 0x7fff_ffff),
                None => t.last_end,
            }
            .min(*flen);
            let want = self.chunk.min(self.size - ci * self.chunk) as usize;
            if end <= off || end - off > self.chunk + 4096 {
                return Err(bad(format!(
                    "chunk {ci} (bytes {}..) has an implausible stored size in {}",
                    ci * self.chunk,
                    path.display()
                )));
            }
            let stored = pread_vec(f, off, end - off, MAX_CHUNK, "chunk")?;
            let data = if e & 0x8000_0000 != 0 {
                let v = inflate(&stored, self.chunk as usize).map_err(|err| {
                    bad(format!(
                        "chunk {ci} (bytes {}..{}) does not decompress: {err}",
                        ci * self.chunk,
                        ci * self.chunk + want as u64
                    ))
                })?;
                if v.len() < want {
                    return Err(bad(format!(
                        "chunk {ci} decompresses to {} bytes, {want} expected",
                        v.len()
                    )));
                }
                v
            } else {
                if stored.len() < want {
                    return Err(bad(format!("chunk {ci} is cut short")));
                }
                if stored.len() >= want + 4 && adler32(&stored[..want]) != le32(&stored, want) {
                    return Err(bad(format!(
                        "chunk {ci} (bytes {}..{}): its Adler-32 does not match (damaged)",
                        ci * self.chunk,
                        ci * self.chunk + want as u64
                    )));
                }
                stored[..want].to_vec()
            };
            self.cache_chunk = Some((ci, data));
        }
        Ok(self
            .cache_chunk
            .as_ref()
            .map_or(&[][..], |(_, v)| v.as_slice()))
    }

    /// Decodes everything through `r` and checks the stored MD5 and SHA-1.
    pub fn check(
        &self,
        r: &mut Reader,
        size: u64,
        checks: &mut Vec<ChecksumCheck>,
        progress: Progress,
    ) -> Result<u64, FormatError> {
        use md5::{Digest, Md5};
        use sha1::Sha1;
        let mut m = Md5::new();
        let mut s = Sha1::new();
        let mut buf = vec![0u8; 1 << 20];
        let mut done = 0u64;
        while done < size {
            let want = (size - done).min(buf.len() as u64) as usize;
            match r.read(&mut buf[..want]) {
                Ok(0) => break,
                Ok(n) => {
                    m.update(&buf[..n]);
                    s.update(&buf[..n]);
                    done += n as u64;
                }
                Err(err) => {
                    checks.push(ChecksumCheck {
                        what: "chunks".into(),
                        algorithm: "decode".into(),
                        stored: format!("{size} bytes"),
                        computed: err.to_string(),
                        ok: false,
                    });
                    return Ok(done);
                }
            }
            if !progress(done, size) {
                return Err(FormatError::Refused(format!(
                    "cancelled at byte {done} of {size}"
                )));
            }
        }
        let md = m.finalize();
        let sd = s.finalize();
        if let Some(x) = self.md5 {
            checks.push(ChecksumCheck {
                what: "media".into(),
                algorithm: "MD5".into(),
                stored: hex(&x),
                computed: hex(&md),
                ok: x[..] == md[..],
            });
        }
        if let Some(x) = self.sha1 {
            checks.push(ChecksumCheck {
                what: "media".into(),
                algorithm: "SHA-1".into(),
                stored: hex(&x),
                computed: hex(&sd),
                ok: x[..] == sd[..],
            });
        }
        if done < size {
            checks.push(ChecksumCheck {
                what: "media".into(),
                algorithm: "length".into(),
                stored: size.to_string(),
                computed: done.to_string(),
                ok: false,
            });
        }
        Ok(done)
    }
}

impl Decoder for Ewf {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        let want = self.size.saturating_sub(off).min(buf.len() as u64) as usize;
        if want == 0 {
            return Ok(0);
        }
        let ci = off / self.chunk;
        let inner = (off % self.chunk) as usize;
        let d = self.chunk_data(ci)?;
        let n = d.len().saturating_sub(inner).min(want);
        if n == 0 {
            return Err(bad(format!("chunk {ci} holds no data at byte {off}")));
        }
        buf[..n].copy_from_slice(&d[inner..inner + n]);
        Ok(n)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::container::open;
    use crate::container::testutil::mutations;
    use crate::vhd::tests::tmp;

    fn section(out: &mut Vec<u8>, t: &str, data: &[u8], last: bool) {
        let at = out.len() as u64;
        let size = 76 + data.len() as u64;
        let mut d = [0u8; 76];
        d[..t.len()].copy_from_slice(t.as_bytes());
        let next = if last { at } else { at + size };
        d[16..24].copy_from_slice(&next.to_le_bytes());
        d[24..32].copy_from_slice(&size.to_le_bytes());
        let c = adler32(&d[..72]);
        d[72..76].copy_from_slice(&c.to_le_bytes());
        out.extend_from_slice(&d);
        out.extend_from_slice(data);
    }

    fn zlib(d: &[u8]) -> Vec<u8> {
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut z, d).unwrap();
        z.finish().unwrap()
    }

    /// A one-segment E01 of `media` with 1 KiB chunks (2 sectors); even chunks
    /// compressed. `segments` > 1 splits the chunks over that many files.
    pub fn e01(media: &[u8], segments: usize) -> Vec<Vec<u8>> {
        let chunk = 1024usize;
        let chunks: Vec<&[u8]> = media.chunks(chunk).collect();
        let per = chunks.len().div_ceil(segments);
        let mut files = Vec::new();
        for (si, part) in chunks.chunks(per).enumerate() {
            let mut out = SIGNATURE.to_vec();
            out.push(1);
            out.extend_from_slice(&((si + 1) as u16).to_le_bytes());
            out.extend_from_slice(&[0, 0]);
            if si == 0 {
                let h = "1\nmain\nc\tn\ta\te\tt\tav\tov\tm\tu\tp\nCASE-7\tEV1\tdesc\tdstest\tnote\t1\tLinux\t2026\t2026\t0\n\n";
                section(&mut out, "header", &zlib(h.as_bytes()), false);
                let mut v = vec![0u8; 1052];
                v[0] = 1;
                v[4..8].copy_from_slice(&(chunks.len() as u32).to_le_bytes());
                v[8..12].copy_from_slice(&2u32.to_le_bytes());
                v[12..16].copy_from_slice(&512u32.to_le_bytes());
                v[16..24].copy_from_slice(&((media.len() / 512) as u64).to_le_bytes());
                section(&mut out, "volume", &v, false);
            }
            let sec_start = out.len() + 76;
            let mut data = Vec::new();
            let mut entries = Vec::new();
            for (k, c) in part.iter().enumerate() {
                let off = (sec_start + data.len()) as u32;
                if k % 2 == 0 {
                    entries.push(off | 0x8000_0000);
                    data.extend_from_slice(&zlib(c));
                } else {
                    entries.push(off);
                    data.extend_from_slice(c);
                    data.extend_from_slice(&adler32(c).to_le_bytes());
                }
            }
            section(&mut out, "sectors", &data, false);
            let mut t = vec![0u8; 24];
            t[..4].copy_from_slice(&(entries.len() as u32).to_le_bytes());
            let c = adler32(&t[..20]);
            t[20..24].copy_from_slice(&c.to_le_bytes());
            let mut raw = Vec::new();
            for e in &entries {
                raw.extend_from_slice(&e.to_le_bytes());
            }
            t.extend_from_slice(&raw);
            t.extend_from_slice(&adler32(&raw).to_le_bytes());
            section(&mut out, "table", &t, false);
            section(&mut out, "table2", &t, false);
            if si + 1 == segments {
                use md5::{Digest, Md5};
                let mut d = Md5::digest(media).to_vec();
                d.extend_from_slice(&sha1::Sha1::digest(media));
                d.resize(80, 0);
                section(&mut out, "digest", &d, false);
                section(&mut out, "done", &[], true);
            } else {
                section(&mut out, "next", &[], true);
            }
            files.push(out);
        }
        files
    }

    fn media(n: usize) -> Vec<u8> {
        (0..n).map(|i| ((i * 7) ^ (i >> 9)) as u8).collect()
    }

    #[test]
    fn one_and_three_segments() {
        let d = tmp("ewf1");
        let m = media(20 * 1024);
        for segs in [1usize, 3] {
            let files = e01(&m, segs);
            for (i, f) in files.iter().enumerate() {
                std::fs::write(segment_path(&d.join("x.E01"), i as u32 + 1), f).unwrap();
            }
            let (info, mut r) = open(&d.join("x.E01")).unwrap().unwrap();
            assert_eq!(info.kind, ContainerKind::Ewf);
            assert!(info
                .fields
                .iter()
                .any(|(k, v)| k == "case number" && v == "CASE-7"));
            let mut v = Vec::new();
            r.read_to_end(&mut v).unwrap();
            assert_eq!(v, m);
            let rep = crate::container::check(&d.join("x.E01"), &mut |_, _| true).unwrap();
            assert!(rep.ok, "{rep:?}");
            assert_eq!(rep.checks.len(), 2);
        }
        assert_eq!(
            segment_path(Path::new("a.E01"), 100).extension().unwrap(),
            "EAA"
        );
        assert_eq!(
            segment_path(Path::new("a.e01"), 101).extension().unwrap(),
            "eab"
        );
    }

    #[test]
    fn damaged_chunk_is_an_error_and_table2_rescues() {
        let d = tmp("ewf2");
        let m = media(8 * 1024);
        let mut f = e01(&m, 1).remove(0);
        // Break the first table's entries checksum: table2 is used.
        let t = f.windows(5).position(|w| w == b"table").unwrap();
        let entries = t + 76 + 24;
        f[entries + 32] ^= 0xFF; // the entries' Adler-32
        std::fs::write(d.join("y.E01"), &f).unwrap();
        let (_, mut r) = open(&d.join("y.E01")).unwrap().unwrap();
        let mut v = Vec::new();
        r.read_to_end(&mut v).unwrap();
        assert_eq!(v, m);
        // Damage an uncompressed chunk's data: reading it fails, naming it.
        let mut f = e01(&m, 1).remove(0);
        let s = f.windows(7).position(|w| w == b"sectors").unwrap() + 76;
        let z = zlib(&m[..1024]).len();
        f[s + z + 10] ^= 1;
        std::fs::write(d.join("z.E01"), &f).unwrap();
        let (_, mut r) = open(&d.join("z.E01")).unwrap().unwrap();
        let mut v = Vec::new();
        let e = r.read_to_end(&mut v).unwrap_err().to_string();
        assert!(e.contains("chunk 1"), "{e}");
    }

    #[test]
    fn hostile_inputs_do_not_panic() {
        let d = tmp("ewf3");
        let good = e01(&media(6 * 1024), 1).remove(0);
        for (i, m) in mutations(&good, 51, 400).into_iter().enumerate() {
            let p = d.join(format!("m{i}.E01"));
            std::fs::write(&p, &m).unwrap();
            if let Ok(Some((info, mut r))) = open(&p) {
                let mut buf = vec![0u8; 1 << 16];
                let mut left = info.size.min(1 << 20);
                while left > 0 {
                    match r.read(&mut buf[..left.min(1 << 16) as usize]) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => left -= n as u64,
                    }
                }
            }
            let _ = std::fs::remove_file(&p);
        }
    }
}
