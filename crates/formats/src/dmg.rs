// SPDX-License-Identifier: GPL-3.0-or-later
//! Apple UDIF disk images (`.dmg`), read only.
//!
//! Layout (all fields big-endian):
//! - the last 512 bytes are the `koly` trailer: version 4, header size 512, flags,
//!   data fork offset/length, resource fork offset/length, segment number/count,
//!   the data fork checksum (type, bit count, 128 bytes), the XML property list
//!   offset/length, the master checksum, the image variant and the sector count;
//! - the XML property list's `resource-fork` dictionary holds a `blkx` array; each
//!   entry's `Data` (base64) is a `mish` block table: version, first sector, sector
//!   count, data offset, a checksum (type 2 = CRC32 of the decoded sectors), then
//!   40-byte chunk entries (type, comment, first sector and sector count relative
//!   to the table, compressed offset and length in the data fork);
//! - chunk types: `00000000` zeros, `00000001` stored, `00000002` free (zeros),
//!   `80000004` ADC, `80000005` zlib, `80000006` bzip2, `80000007` LZFSE,
//!   `80000008` LZMA (.xz), `7FFFFFFE` comment, `FFFFFFFF` end of table. A chunk
//!   expands to exactly its sector count × 512 bytes.
//!
//! ADC (Apple Data Compression) is a byte-oriented LZ77 code without header or
//! checksum: a byte `1xxxxxxx` copies the next x+1 literal bytes; `01xxxxxx` and
//! two bytes copy x+4 bytes from distance (big-endian 16-bit value)+1; `00xxxxyy`
//! and one byte copy x+3 bytes from distance (yy×256 + byte)+1. Copies may overlap
//! their source.
//!
//! Segmented images (`.dmgpart`), images with only a binary resource fork (no XML
//! property list) and encrypted images (`encrcdsa`/`cdsaencr`) are reported as not
//! supported.
//!
//! Provenance: public descriptions of the UDIF format: Jonathan Levin, "Demystifying
//! the DMG File Format" (newosxbook.com, 2013), and the "Apple disk image formats"
//! notes of the old-file-viewer documentation (the chunk types and the ADC command
//! table). Decompressors are dependencies: flate2/miniz_oxide (zlib), bzip2 with
//! libbz2-rs-sys, lzfse_rust, lzma-rs; ADC is original code from the description
//! above. No code of dmg2img, libdmg-hfsplus, 7-Zip or any other DMG tool was read.

use std::fs::File;
use std::io;

use crate::container::{
    bad, be32, be64, hex, pread, pread_vec, read_exactly, Bounded, ChecksumCheck, ContainerInfo,
    ContainerKind, Decoder, Progress, MAX_CHUNK, MAX_TABLE,
};

/// Trailer signature.
pub const KOLY: &[u8; 4] = b"koly";
/// Block table signature.
pub const MISH: &[u8; 4] = b"mish";
/// Largest decoded image accepted (1 PiB).
pub const MAX_SIZE: u64 = 1 << 50;

const SECTOR: u64 = 512;

/// Whether `b` (the last 512 bytes of a file) is a UDIF trailer.
pub fn is_trailer(b: &[u8]) -> bool {
    b.len() >= 512 && &b[..4] == KOLY && be32(b, 4) == 4 && be32(b, 8) == 512
}

/// A chunk type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Zero,
    Raw,
    Adc,
    Zlib,
    Bzip2,
    Lzfse,
    Lzma,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Zero => "zero",
            Kind::Raw => "raw",
            Kind::Adc => "ADC",
            Kind::Zlib => "zlib",
            Kind::Bzip2 => "bzip2",
            Kind::Lzfse => "LZFSE",
            Kind::Lzma => "LZMA",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Chunk {
    kind: Kind,
    /// First byte in the decoded image.
    start: u64,
    /// Decoded bytes.
    len: u64,
    /// Offset in the file.
    at: u64,
    /// Bytes in the file.
    clen: u64,
}

#[derive(Debug, Clone)]
struct Partition {
    name: String,
    start: u64,
    len: u64,
    /// (type, CRC32) when the table stores a CRC32.
    crc: Option<u32>,
}

/// An opened UDIF image.
pub struct Dmg {
    f: File,
    size: u64,
    chunks: Vec<Chunk>,
    parts: Vec<Partition>,
    data_fork: (u64, u64),
    data_fork_crc: Option<u32>,
    cache: Option<(usize, Vec<u8>)>,
    fields: Vec<(String, String)>,
    notes: Vec<String>,
    variant: String,
}

/// The base64 alphabet value of `c`.
fn b64v(c: u8) -> Option<u8> {
    match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Decodes base64, ignoring whitespace; stops at `=`.
pub(crate) fn base64(s: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let (mut acc, mut bits) = (0u32, 0u32);
    for &c in s {
        if c.is_ascii_whitespace() {
            continue;
        }
        if c == b'=' {
            break;
        }
        let v = b64v(c).ok_or_else(|| bad("invalid base64 in the property list"))?;
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Ok(out)
}

fn find(h: &[u8], n: &[u8], from: usize) -> Option<usize> {
    if from > h.len() || n.is_empty() {
        return None;
    }
    h[from..]
        .windows(n.len())
        .position(|w| w == n)
        .map(|p| p + from)
}

/// Text between `<tag>` and `</tag>` from `from`: (content, index after the end).
fn element<'a>(h: &'a [u8], tag: &str, from: usize) -> Option<(&'a [u8], usize)> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let s = find(h, open.as_bytes(), from)? + open.len();
    let e = find(h, close.as_bytes(), s)?;
    Some((&h[s..e], e + close.len()))
}

fn xml_text(b: &[u8]) -> String {
    String::from_utf8_lossy(b)
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// The (name, mish data) of every `blkx` entry of the property list.
fn blkx_entries(xml: &[u8]) -> io::Result<Vec<(String, Vec<u8>)>> {
    let k = find(xml, b"<key>blkx</key>", 0)
        .ok_or_else(|| bad("the property list has no blkx array"))?;
    let (arr, _) = element(xml, "array", k).ok_or_else(|| bad("the blkx array is not closed"))?;
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some((dict, next)) = element(arr, "dict", pos) {
        pos = next;
        let mut name = String::new();
        let mut data = None;
        let mut i = 0;
        while let Some((key, after)) = element(dict, "key", i) {
            i = after;
            match key {
                b"Data" => {
                    if let Some((d, a)) = element(dict, "data", after) {
                        data = Some(base64(d)?);
                        i = a;
                    }
                }
                b"Name" | b"CFName" if name.is_empty() => {
                    if let Some((s, a)) = element(dict, "string", after) {
                        name = xml_text(s);
                        i = a;
                    }
                }
                _ => {}
            }
        }
        if let Some(d) = data {
            out.push((name, d));
        }
    }
    Ok(out)
}

impl Dmg {
    /// Opens a UDIF image of `len` bytes.
    pub fn open(f: File, len: u64) -> io::Result<Dmg> {
        if len < 512 {
            return Err(bad("shorter than a UDIF trailer"));
        }
        let mut k = [0u8; 512];
        pread(&f, len - 512, &mut k)?;
        if !is_trailer(&k) {
            return Err(bad("no UDIF trailer (koly) at the end of the file"));
        }
        let mut head = [0u8; 8];
        pread(&f, 0, &mut head)?;
        if &head == b"encrcdsa" || &head[..4] == b"cdsa" {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "encrypted disk image: encrypted, not supported",
            ));
        }
        let df = (be64(&k, 24), be64(&k, 32));
        let (seg, segs) = (be32(&k, 56), be32(&k, 60));
        if segs > 1 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("segment {seg} of {segs} of a segmented image: not supported"),
            ));
        }
        let (xml_off, xml_len) = (be64(&k, 216), be64(&k, 224));
        if xml_len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "no XML property list (an old image with only a binary resource fork): not \
                 supported",
            ));
        }
        if xml_off.checked_add(xml_len).is_none_or(|e| e > len) {
            return Err(bad("the property list lies outside the file"));
        }
        if df.0.checked_add(df.1).is_none_or(|e| e > len) {
            return Err(bad("the data fork lies outside the file"));
        }
        let xml = pread_vec(&f, xml_off, xml_len, MAX_TABLE, "property list")?;
        let entries = blkx_entries(&xml)?;
        let mut chunks = Vec::new();
        let mut parts = Vec::new();
        let mut used = std::collections::BTreeSet::new();
        for (name, d) in entries {
            if d.len() < 204 || &d[..4] != MISH {
                return Err(bad(format!(
                    "blkx entry '{name}' is not a mish block table"
                )));
            }
            let first = be64(&d, 8);
            let count = be64(&d, 16);
            let data_off = be64(&d, 24);
            let crc = (be32(&d, 64) == 2 && be32(&d, 68) == 32).then(|| be32(&d, 72));
            let n = be32(&d, 200) as usize;
            if 204 + n.saturating_mul(40) > d.len() {
                return Err(bad(format!(
                    "blkx entry '{name}': {n} chunks do not fit its table"
                )));
            }
            let pstart = first
                .checked_mul(SECTOR)
                .filter(|&s| s <= MAX_SIZE)
                .ok_or_else(|| bad(format!("blkx entry '{name}' starts beyond 1 PiB")))?;
            for i in 0..n {
                let e = &d[204 + 40 * i..244 + 40 * i];
                let ty = be32(e, 0);
                let kind = match ty {
                    0x0000_0000 | 0x0000_0002 => Kind::Zero,
                    0x0000_0001 => Kind::Raw,
                    0x8000_0004 => Kind::Adc,
                    0x8000_0005 => Kind::Zlib,
                    0x8000_0006 => Kind::Bzip2,
                    0x8000_0007 => Kind::Lzfse,
                    0x8000_0008 => Kind::Lzma,
                    0x7FFF_FFFE => continue,
                    0xFFFF_FFFF => break,
                    t => {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            format!("blkx entry '{name}': chunk type {t:#010x} is not known"),
                        ))
                    }
                };
                let (s, c) = (be64(e, 8), be64(e, 16));
                let (o, l) = (be64(e, 24), be64(e, 32));
                let start = first
                    .checked_add(s)
                    .and_then(|x| x.checked_mul(SECTOR))
                    .filter(|&x| x <= MAX_SIZE);
                let dlen = c.checked_mul(SECTOR).filter(|&x| x <= MAX_SIZE);
                let (Some(start), Some(dlen)) = (start, dlen) else {
                    return Err(bad(format!(
                        "blkx entry '{name}': chunk {i} lies beyond 1 PiB"
                    )));
                };
                if dlen == 0 {
                    continue;
                }
                let at = df.0.checked_add(data_off).and_then(|x| x.checked_add(o));
                if kind != Kind::Zero {
                    if at.and_then(|a| a.checked_add(l)).is_none_or(|e| e > len) {
                        return Err(bad(format!(
                            "blkx entry '{name}': chunk {i} lies outside the file"
                        )));
                    }
                    if kind != Kind::Raw && dlen > MAX_CHUNK {
                        return Err(bad(format!(
                            "blkx entry '{name}': compressed chunk {i} expands to {dlen} \
                             bytes, more than the {MAX_CHUNK} accepted"
                        )));
                    }
                    if kind == Kind::Raw && l < dlen {
                        return Err(bad(format!(
                            "blkx entry '{name}': stored chunk {i} holds {l} of {dlen} bytes"
                        )));
                    }
                    used.insert(kind.name());
                }
                chunks.push(Chunk {
                    kind,
                    start,
                    len: dlen,
                    at: at.unwrap_or(0),
                    clen: l,
                });
            }
            parts.push(Partition {
                name,
                start: pstart,
                len: count.saturating_mul(SECTOR),
                crc,
            });
        }
        chunks.sort_by_key(|c| c.start);
        for w in chunks.windows(2) {
            let (a, b) = (&w[0], &w[1]);
            if a.start + a.len > b.start {
                return Err(bad(format!(
                    "chunks overlap at byte {} of the image",
                    b.start
                )));
            }
        }
        let end = chunks.iter().map(|c| c.start + c.len).max().unwrap_or(0);
        let declared = be64(&k, 492).checked_mul(SECTOR).filter(|&s| s <= MAX_SIZE);
        let mut notes = Vec::new();
        let size = match declared {
            Some(s) if s >= end => s,
            Some(s) => {
                notes.push(format!(
                    "the trailer declares {s} bytes but the chunks reach {end}; using {end}"
                ));
                end
            }
            None => end,
        };
        let variant = if used.contains("zlib") {
            "UDZO (zlib)"
        } else if used.contains("bzip2") {
            "UDBZ (bzip2)"
        } else if used.contains("LZFSE") {
            "ULFO (LZFSE)"
        } else if used.contains("LZMA") {
            "ULMO (LZMA)"
        } else if used.contains("ADC") {
            "UDCO (ADC)"
        } else {
            "UDRW/UDRO (uncompressed)"
        };
        let data_fork_crc = (be32(&k, 80) == 2 && be32(&k, 84) == 32).then(|| be32(&k, 88));
        let mut fields = vec![
            ("sectors".into(), (size / SECTOR).to_string()),
            ("partitions".into(), parts.len().to_string()),
            ("chunks".into(), chunks.len().to_string()),
            (
                "chunk types".into(),
                used.iter().copied().collect::<Vec<_>>().join(", "),
            ),
            ("segment id".into(), hex(&k[64..80])),
        ];
        for p in &parts {
            fields.push((
                format!("partition {}", p.name),
                format!(
                    "sectors {}..{}",
                    p.start / SECTOR,
                    (p.start + p.len) / SECTOR
                ),
            ));
        }
        Ok(Dmg {
            f,
            size,
            chunks,
            parts,
            data_fork: df,
            data_fork_crc,
            cache: None,
            fields,
            notes,
            variant: variant.into(),
        })
    }

    /// The description for `inspect`.
    pub fn info(&self) -> ContainerInfo {
        ContainerInfo {
            kind: ContainerKind::Dmg,
            path: String::new(),
            file_bytes: 0,
            size: self.size,
            variant: self.variant.clone(),
            fields: self.fields.clone(),
            parents: Vec::new(),
            notes: self.notes.clone(),
        }
    }

    fn decode(&self, c: &Chunk) -> io::Result<Vec<u8>> {
        let want = c.len as usize;
        let src = pread_vec(&self.f, c.at, c.clen, MAX_CHUNK * 2, "compressed chunk")?;
        let what = format!("{} chunk at image byte {}", c.kind.name(), c.start);
        match c.kind {
            Kind::Zlib => read_exactly(flate2::read::ZlibDecoder::new(&src[..]), want, &what),
            Kind::Bzip2 => read_exactly(bzip2::read::BzDecoder::new(&src[..]), want, &what),
            Kind::Adc => adc(&src, want).map_err(|e| bad(format!("{what}: {e}"))),
            Kind::Lzfse => {
                let mut out = Bounded::new(want);
                let mut dec = lzfse_rust::LzfseRingDecoder::default();
                dec.decode(&mut &src[..], &mut out)
                    .map_err(|e| bad(format!("{what}: {e}")))?;
                exact(out.buf, want, &what)
            }
            Kind::Lzma => {
                let mut out = Bounded::new(want);
                lzma_rs::xz_decompress(&mut &src[..], &mut out)
                    .map_err(|e| bad(format!("{what}: {e:?}")))?;
                exact(out.buf, want, &what)
            }
            Kind::Zero | Kind::Raw => Err(bad("not a compressed chunk")),
        }
    }

    /// Decodes every partition, checks its CRC32 and the data fork's.
    pub fn check(&mut self, out: &mut Vec<ChecksumCheck>, progress: Progress) -> io::Result<u64> {
        let total = self.size;
        let mut done = 0u64;
        let mut buf = vec![0u8; 1 << 20];
        let parts = self.parts.clone();
        for p in &parts {
            let mut h = crc32fast::Hasher::new();
            let mut off = p.start;
            let end = (p.start + p.len).min(self.size);
            while off < end {
                let n = (end - off).min(buf.len() as u64) as usize;
                let mut got = 0;
                while got < n {
                    let k = self.read_at(off + got as u64, &mut buf[got..n])?;
                    if k == 0 {
                        return Err(bad("the image ends early"));
                    }
                    got += k;
                }
                h.update(&buf[..n]);
                off += n as u64;
                done += n as u64;
                if !progress(done, total) {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
                }
            }
            if let Some(stored) = p.crc {
                let c = h.finalize();
                out.push(ChecksumCheck {
                    what: format!("partition {}", p.name),
                    algorithm: "crc32".into(),
                    stored: format!("{stored:08x}"),
                    computed: format!("{c:08x}"),
                    ok: stored == c,
                });
            }
        }
        if let Some(stored) = self.data_fork_crc {
            let mut h = crc32fast::Hasher::new();
            let (mut off, end) = (self.data_fork.0, self.data_fork.0 + self.data_fork.1);
            while off < end {
                let n = (end - off).min(buf.len() as u64) as usize;
                pread(&self.f, off, &mut buf[..n])?;
                h.update(&buf[..n]);
                off += n as u64;
            }
            let c = h.finalize();
            out.push(ChecksumCheck {
                what: "data fork".into(),
                algorithm: "crc32".into(),
                stored: format!("{stored:08x}"),
                computed: format!("{c:08x}"),
                ok: stored == c,
            });
        }
        Ok(done)
    }
}

fn exact(v: Vec<u8>, want: usize, what: &str) -> io::Result<Vec<u8>> {
    if v.len() != want {
        return Err(bad(format!(
            "{what}: decompressed to {} bytes, {want} expected",
            v.len()
        )));
    }
    Ok(v)
}

/// Decodes ADC data that must expand to exactly `want` bytes.
pub fn adc(src: &[u8], want: usize) -> Result<Vec<u8>, String> {
    let mut out: Vec<u8> = Vec::with_capacity(want);
    let mut i = 0;
    while i < src.len() && out.len() < want {
        let b = src[i];
        let (len, dist, adv) = if b & 0x80 != 0 {
            let n = usize::from(b & 0x7F) + 1;
            let lit = src
                .get(i + 1..i + 1 + n)
                .ok_or("ADC literal run cut short")?;
            if out.len() + n > want {
                return Err("ADC data expands beyond the chunk".into());
            }
            out.extend_from_slice(lit);
            i += 1 + n;
            continue;
        } else if b & 0x40 != 0 {
            let hi = *src.get(i + 1).ok_or("ADC copy cut short")?;
            let lo = *src.get(i + 2).ok_or("ADC copy cut short")?;
            (
                usize::from(b & 0x3F) + 4,
                usize::from(u16::from_be_bytes([hi, lo])) + 1,
                3,
            )
        } else {
            let lo = *src.get(i + 1).ok_or("ADC copy cut short")?;
            (
                usize::from((b >> 2) & 0x0F) + 3,
                (usize::from(b & 3) << 8 | usize::from(lo)) + 1,
                2,
            )
        };
        if dist > out.len() {
            return Err(format!(
                "ADC copy from {dist} bytes back, only {} decoded",
                out.len()
            ));
        }
        if out.len() + len > want {
            return Err("ADC data expands beyond the chunk".into());
        }
        for _ in 0..len {
            out.push(out[out.len() - dist]);
        }
        i += adv;
    }
    if out.len() != want {
        return Err(format!(
            "ADC data expands to {} bytes, {want} expected",
            out.len()
        ));
    }
    Ok(out)
}

impl Decoder for Dmg {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        let want = self.size.saturating_sub(off).min(buf.len() as u64);
        if want == 0 {
            return Ok(0);
        }
        // The chunk holding `off`, or the gap before the next one.
        let i = self.chunks.partition_point(|c| c.start + c.len <= off);
        let ci = self.chunks.get(i).filter(|c| c.start <= off).map(|_| i);
        let Some(ci) = ci else {
            let next = self.chunks.get(i).map_or(self.size, |c| c.start);
            let n = (next - off).min(want) as usize;
            buf[..n].fill(0);
            return Ok(n);
        };
        let c = self.chunks[ci];
        let rel = off - c.start;
        let n = (c.len - rel).min(want) as usize;
        match c.kind {
            Kind::Zero => buf[..n].fill(0),
            Kind::Raw => pread(&self.f, c.at + rel, &mut buf[..n])?,
            _ => {
                if self.cache.as_ref().is_none_or(|(k, _)| *k != ci) {
                    let d = self.decode(&c)?;
                    self.cache = Some((ci, d));
                }
                let d = &self.cache.as_ref().map_or(&[][..], |(_, d)| d.as_slice());
                buf[..n].copy_from_slice(&d[rel as usize..rel as usize + n]);
            }
        }
        Ok(n)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::container::open;
    use crate::container::testutil::mutations;
    use crate::vhd::tests::tmp;
    use std::io::{Read, Write};

    fn b64(d: &[u8]) -> String {
        const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut s = String::new();
        for c in d.chunks(3) {
            let v = (u32::from(c[0]) << 16)
                | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
                | u32::from(*c.get(2).unwrap_or(&0));
            for k in 0..4 {
                if k <= c.len() {
                    s.push(A[(v >> (18 - 6 * k) & 63) as usize] as char);
                } else {
                    s.push('=');
                }
            }
        }
        s
    }

    /// A greedy ADC encoder (test data only): both copy forms and literal runs.
    pub fn adc_encode(d: &[u8]) -> Vec<u8> {
        fn flush(o: &mut Vec<u8>, lit: &mut Vec<u8>) {
            for c in lit.chunks(128) {
                o.push(0x80 | (c.len() as u8 - 1));
                o.extend_from_slice(c);
            }
            lit.clear();
        }
        let (mut o, mut lit, mut i) = (Vec::new(), Vec::new(), 0usize);
        let dists = [
            1usize, 2, 3, 4, 7, 8, 16, 64, 255, 256, 1000, 1024, 1792, 4096, 30000, 65536,
        ];
        while i < d.len() {
            let mut best = (0usize, 0usize);
            for &dist in &dists {
                if dist > i {
                    continue;
                }
                let mut l = 0;
                while i + l < d.len() && l < 67 && d[i + l] == d[i + l - dist] {
                    l += 1;
                }
                if l > best.0 {
                    best = (l, dist);
                }
            }
            let (l, dist) = best;
            if (3..=18).contains(&l) && dist <= 1024 {
                flush(&mut o, &mut lit);
                o.push((((l - 3) << 2) | ((dist - 1) >> 8)) as u8);
                o.push(((dist - 1) & 0xFF) as u8);
                i += l;
            } else if l >= 4 {
                flush(&mut o, &mut lit);
                o.push(0x40 | (l - 4) as u8);
                o.extend_from_slice(&((dist - 1) as u16).to_be_bytes());
                i += l;
            } else {
                lit.push(d[i]);
                i += 1;
            }
        }
        flush(&mut o, &mut lit);
        o
    }

    /// Compresses `d` as chunk type `ty`.
    pub fn compress(ty: u32, d: &[u8]) -> Vec<u8> {
        match ty {
            1 => d.to_vec(),
            0x8000_0004 => adc_encode(d),
            0x8000_0005 => {
                let mut e =
                    flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
                e.write_all(d).unwrap();
                e.finish().unwrap()
            }
            0x8000_0006 => {
                let mut e = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
                e.write_all(d).unwrap();
                e.finish().unwrap()
            }
            0x8000_0007 => {
                let mut o = Vec::new();
                lzfse_rust::encode_bytes(d, &mut o).unwrap();
                o
            }
            0x8000_0008 => {
                let mut o = Vec::new();
                lzma_rs::xz_compress(&mut &d[..], &mut o).unwrap();
                o
            }
            _ => Vec::new(),
        }
    }

    /// A UDIF image of `data` (a multiple of 512 bytes) in one partition, cut into
    /// chunks of `chunk_sectors`, chunk `i` of type `types[i % len]`.
    pub fn build(data: &[u8], chunk_sectors: u64, types: &[u32]) -> Vec<u8> {
        let sectors = data.len() as u64 / 512;
        let mut fork = Vec::new();
        let mut entries = Vec::new();
        let mut s = 0u64;
        let mut i = 0;
        while s < sectors {
            let n = chunk_sectors.min(sectors - s);
            let part = &data[(s * 512) as usize..((s + n) * 512) as usize];
            let ty = if part.iter().all(|&b| b == 0) && types[i % types.len()] != 1 {
                0
            } else {
                types[i % types.len()]
            };
            let c = if ty == 0 {
                Vec::new()
            } else {
                compress(ty, part)
            };
            entries.push((ty, s, n, fork.len() as u64, c.len() as u64));
            fork.extend_from_slice(&c);
            s += n;
            i += 1;
        }
        let mut mish = vec![0u8; 204];
        mish[..4].copy_from_slice(MISH);
        mish[4..8].copy_from_slice(&1u32.to_be_bytes());
        mish[16..24].copy_from_slice(&sectors.to_be_bytes());
        mish[64..68].copy_from_slice(&2u32.to_be_bytes());
        mish[68..72].copy_from_slice(&32u32.to_be_bytes());
        mish[72..76].copy_from_slice(&crc32fast::hash(data).to_be_bytes());
        mish[200..204].copy_from_slice(&(entries.len() as u32 + 1).to_be_bytes());
        for (ty, s, n, o, l) in &entries {
            let mut e = [0u8; 40];
            e[..4].copy_from_slice(&ty.to_be_bytes());
            e[8..16].copy_from_slice(&s.to_be_bytes());
            e[16..24].copy_from_slice(&n.to_be_bytes());
            e[24..32].copy_from_slice(&o.to_be_bytes());
            e[32..40].copy_from_slice(&l.to_be_bytes());
            mish.extend_from_slice(&e);
        }
        let mut end = [0u8; 40];
        end[..4].copy_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
        end[8..16].copy_from_slice(&sectors.to_be_bytes());
        mish.extend_from_slice(&end);
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\n<dict>\n\
             <key>resource-fork</key>\n<dict>\n<key>blkx</key>\n<array>\n<dict>\n\
             <key>Attributes</key>\n<string>0x0050</string>\n<key>Data</key>\n<data>\n{}\n\
             </data>\n<key>ID</key>\n<string>0</string>\n<key>Name</key>\n\
             <string>whole disk (Apple_HFS : 0)</string>\n</dict>\n</array>\n</dict>\n\
             </dict>\n</plist>\n",
            b64(&mish)
        );
        let mut out = fork.clone();
        let xml_off = out.len() as u64;
        out.extend_from_slice(xml.as_bytes());
        let mut k = [0u8; 512];
        k[..4].copy_from_slice(KOLY);
        k[4..8].copy_from_slice(&4u32.to_be_bytes());
        k[8..12].copy_from_slice(&512u32.to_be_bytes());
        k[12..16].copy_from_slice(&1u32.to_be_bytes());
        k[32..40].copy_from_slice(&(fork.len() as u64).to_be_bytes());
        k[56..60].copy_from_slice(&1u32.to_be_bytes());
        k[60..64].copy_from_slice(&1u32.to_be_bytes());
        k[80..84].copy_from_slice(&2u32.to_be_bytes());
        k[84..88].copy_from_slice(&32u32.to_be_bytes());
        k[88..92].copy_from_slice(&crc32fast::hash(&fork).to_be_bytes());
        k[216..224].copy_from_slice(&xml_off.to_be_bytes());
        k[224..232].copy_from_slice(&(xml.len() as u64).to_be_bytes());
        k[488..492].copy_from_slice(&1u32.to_be_bytes());
        k[492..500].copy_from_slice(&sectors.to_be_bytes());
        out.extend_from_slice(&k);
        out
    }

    pub fn sample(n: usize) -> Vec<u8> {
        let mut d: Vec<u8> = (0..n)
            .map(|i| ((i / 7) as u8) ^ (i as u8).rotate_left(3))
            .collect();
        // A run of zeros so that zero chunks appear.
        let z = n / 3;
        d[z..z + 4096.min(n - z)].fill(0);
        // Runs and short repeats for the ADC copy forms.
        let h = n / 2;
        d[h..h + 3000.min(n - h)].fill(0x5A);
        d
    }

    #[test]
    fn every_chunk_type_decodes() {
        let d = tmp("dmg1");
        let data = sample(512 * 64);
        for ty in [
            1u32,
            0x8000_0004,
            0x8000_0005,
            0x8000_0006,
            0x8000_0007,
            0x8000_0008,
        ] {
            let img = build(&data, 8, &[ty, 1]);
            let p = d.join(format!("t{ty:x}.dmg"));
            std::fs::write(&p, &img).unwrap();
            let (info, mut r) = open(&p).unwrap().unwrap();
            assert_eq!(info.size, data.len() as u64);
            let mut got = Vec::new();
            r.read_to_end(&mut got).unwrap();
            assert_eq!(got, data, "type {ty:#x}");
            let mut checks = Vec::new();
            let mut dm = Dmg::open(File::open(&p).unwrap(), img.len() as u64).unwrap();
            dm.check(&mut checks, &mut |_, _| true).unwrap();
            assert_eq!(checks.len(), 2);
            assert!(checks.iter().all(|c| c.ok), "{checks:?}");
        }
    }

    #[test]
    fn adc_overlapping_copies() {
        // "ab" then copy 4 from distance 2 (00xxxxyy: x=1 -> 4 bytes, dist 1+1).
        let src = [0x81, b'a', b'b', 0b0000_0100, 1];
        assert_eq!(adc(&src, 6).unwrap(), b"ababab");
        // Three-byte form: 01xxxxxx, x=0 -> 4 bytes, distance 0x0001+1.
        let src = [0x81, b'x', b'y', 0x40, 0x00, 0x01];
        assert_eq!(adc(&src, 6).unwrap(), b"xyxyxy");
        assert!(adc(&[0x00, 0x00], 3).is_err());
        let data = sample(512 * 64);
        let enc = adc_encode(&data);
        assert!(
            enc.len() < data.len() * 9 / 10,
            "the test encoder finds matches"
        );
        assert_eq!(adc(&enc, data.len()).unwrap(), data);
        assert!(adc(&[0x85, 1], 6).is_err());
    }

    #[test]
    fn hostile_inputs_do_not_panic() {
        let d = tmp("dmg2");
        let good = build(&sample(512 * 32), 4, &[0x8000_0005, 1, 0x8000_0004]);
        for (i, m) in mutations(&good, 3, 400).into_iter().enumerate() {
            let p = d.join(format!("m{i}.dmg"));
            std::fs::write(&p, &m).unwrap();
            if let Ok(Some((info, mut r))) = open(&p) {
                let mut buf = vec![0u8; 1 << 16];
                let mut left = info.size.min(1 << 20);
                while left > 0 {
                    match r.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => left = left.saturating_sub(n as u64),
                    }
                }
            }
            let _ = std::fs::remove_file(&p);
        }
    }
}
