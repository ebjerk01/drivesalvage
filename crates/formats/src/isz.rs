// SPDX-License-Identifier: GPL-3.0-or-later
//! UltraISO compressed ISO (`.isz`), decode only, as far as the published
//! specification goes.
//!
//! The file is a header, an optional segment table, an optional chunk table and
//! the chunk data. Header fields in order: signature `IsZ!`, header size, version,
//! volume serial number, sector size, total sectors, password flag, segment size,
//! number of chunks, chunk size, chunk pointer length, segment number, chunk
//! pointer offset, segment table offset, data offset, reserved. The specification
//! gives C types but no packing or byte order; this reader takes them packed and
//! little-endian (48 bytes, which the header size field must confirm).
//!
//! Each chunk table entry is `ptr_len` bytes holding a chunk type (`0x00` all
//! zeros, `0x40` stored, `0x80` zlib, `0xC0` bzip2) and the chunk's stored length.
//! The specification does not say how the two are packed; this reader takes the
//! type from the top two bits of the little-endian `ptr_len`-byte integer and the
//! length from the rest, and accepts the table only when the lengths add up to the
//! file size exactly. A table that does not (newer files may obfuscate it in a way
//! no public document describes) is reported as not supported.
//!
//! Not supported, reported as such: password-protected images ("encrypted, not
//! supported": the AES key derivation is not publicly documented) and images split
//! into segment files (`.i01`, ...): the published description of a chunk that
//! continues in the next segment is not precise enough to implement safely.
//!
//! Provenance: EZB Systems, "ISZ File Format Specification", version 1.00 (2006),
//! <http://www.ezbsystems.com/isz/iszspec.txt>. Original code. No ISZ writer was
//! available as an oracle: the reader is tested on files built from the
//! specification only. CDEmu/libMirage (run as a black box) refuses or aborts on
//! such files, so real UltraISO files most likely differ from the published
//! description; the length check above then refuses them rather than decode
//! them wrongly.

use std::fs::File;
use std::io;

use crate::container::{
    bad, le16, le32, le64, pread, pread_vec, read_exactly, ContainerInfo, ContainerKind, Decoder,
    MAX_CHUNK, MAX_TABLE,
};

/// Signature.
pub const MAGIC: &[u8; 4] = b"IsZ!";
/// Header size with the fields packed.
pub const HEADER_LEN: usize = 48;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Zero,
    Data,
    Zlib,
    Bzip2,
}

#[derive(Debug, Clone, Copy)]
struct Chunk {
    kind: Kind,
    at: u64,
    clen: u64,
}

/// An opened ISZ image.
pub struct Isz {
    f: File,
    size: u64,
    block: u64,
    chunks: Vec<Chunk>,
    cache: Option<(usize, Vec<u8>)>,
    fields: Vec<(String, String)>,
}

fn unsupported(m: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, m.to_string())
}

impl Isz {
    /// Opens an ISZ image of `len` bytes.
    pub fn open(f: File, len: u64) -> io::Result<Isz> {
        if len < HEADER_LEN as u64 {
            return Err(bad("shorter than an ISZ header"));
        }
        let mut h = [0u8; HEADER_LEN];
        pread(&f, 0, &mut h)?;
        if &h[..4] != MAGIC {
            return Err(bad("no ISZ signature"));
        }
        if usize::from(h[4]) != HEADER_LEN {
            return Err(unsupported(&format!(
                "ISZ header size {} (only the {HEADER_LEN}-byte header of specification 1.00 is \
                 read)",
                h[4]
            )));
        }
        let ver = h[5];
        let vsn = le32(&h, 6);
        let sect = u64::from(le16(&h, 10));
        let total = u64::from(le32(&h, 12));
        let password = h[16];
        let nblocks = u64::from(le32(&h, 25));
        let block = u64::from(le32(&h, 29));
        let ptr_len = usize::from(h[33]);
        let seg_no = h[34];
        let ptr_offs = u64::from(le32(&h, 35));
        let seg_offs = u64::from(le32(&h, 39));
        let data_offs = u64::from(le32(&h, 43));
        let _segment_size = le64(&h, 17);
        if password != 0 {
            let how = match password {
                1 => "password",
                2 => "AES-128",
                3 => "AES-192",
                4 => "AES-256",
                _ => "unknown method",
            };
            return Err(unsupported(&format!(
                "the ISZ image is protected ({how}): encrypted, not supported"
            )));
        }
        if seg_offs != 0 || seg_no != 0 {
            return Err(unsupported(
                "a segmented ISZ image (.isz with .i01, ...): not supported; join the segments \
                 with the tool that made them",
            ));
        }
        if sect == 0 || block == 0 || block % sect != 0 || block > MAX_CHUNK {
            return Err(bad(format!(
                "chunk size {block} with sector size {sect} (the chunk size must be a \
                 multiple of the sector size, at most {MAX_CHUNK})"
            )));
        }
        let size = total * sect;
        if nblocks != size.div_ceil(block) {
            return Err(bad(format!(
                "{nblocks} chunks of {block} bytes for {total} sectors of {sect} bytes"
            )));
        }
        if data_offs > len {
            return Err(bad("the data offset is beyond the end of the file"));
        }
        let mut chunks = Vec::with_capacity(nblocks.min(1 << 20) as usize);
        if ptr_offs == 0 {
            // No chunk table: the data is stored as is.
            if data_offs + size > len {
                return Err(bad("the stored data is cut short"));
            }
            for i in 0..nblocks {
                chunks.push(Chunk {
                    kind: Kind::Data,
                    at: data_offs + i * block,
                    clen: block.min(size - i * block),
                });
            }
        } else {
            if !(1..=8).contains(&ptr_len) {
                return Err(bad(format!("chunk pointer length {ptr_len}")));
            }
            let tlen = nblocks * ptr_len as u64;
            if ptr_offs.checked_add(tlen).is_none_or(|e| e > len) {
                return Err(bad("the chunk table lies outside the file"));
            }
            let t = pread_vec(&f, ptr_offs, tlen, MAX_TABLE, "chunk table")?;
            let bits = 8 * ptr_len as u32;
            let mut at = data_offs;
            for (i, e) in t.chunks_exact(ptr_len).enumerate() {
                let mut v = 0u64;
                for (k, &b) in e.iter().enumerate() {
                    v |= u64::from(b) << (8 * k);
                }
                let ty = (v >> (bits - 2)) & 3;
                let clen = v & ((1u64 << (bits - 2)) - 1);
                let kind = match ty {
                    0 => Kind::Zero,
                    1 => Kind::Data,
                    2 => Kind::Zlib,
                    _ => Kind::Bzip2,
                };
                if clen > block * 2 + 1024 {
                    return Err(undocumented(format!(
                        "chunk {i} declares {clen} stored bytes for a {block}-byte chunk"
                    )));
                }
                let stored = if kind == Kind::Zero { 0 } else { clen };
                chunks.push(Chunk { kind, at, clen });
                at += stored;
            }
            if at != len {
                return Err(undocumented(format!(
                    "the chunk lengths add up to {at} bytes, the file has {len}"
                )));
            }
        }
        let count = |k: Kind| chunks.iter().filter(|c| c.kind == k).count();
        let fields = vec![
            ("version".into(), ver.to_string()),
            ("volume serial".into(), format!("{vsn:08x}")),
            ("sector size".into(), sect.to_string()),
            ("sectors".into(), total.to_string()),
            ("chunk size".into(), block.to_string()),
            (
                "chunks (zero/stored/zlib/bzip2)".into(),
                format!(
                    "{}/{}/{}/{}",
                    count(Kind::Zero),
                    count(Kind::Data),
                    count(Kind::Zlib),
                    count(Kind::Bzip2)
                ),
            ),
        ];
        Ok(Isz {
            f,
            size,
            block,
            chunks,
            cache: None,
            fields,
        })
    }

    /// The description for `inspect`.
    pub fn info(&self) -> ContainerInfo {
        ContainerInfo {
            kind: ContainerKind::Isz,
            path: String::new(),
            file_bytes: 0,
            size: self.size,
            variant: "compressed ISO".into(),
            fields: self.fields.clone(),
            parents: Vec::new(),
            notes: Vec::new(),
        }
    }

    fn decode(&self, i: usize) -> io::Result<Vec<u8>> {
        let c = self.chunks[i];
        let want = self.block.min(self.size - i as u64 * self.block) as usize;
        let what = format!("chunk {i}");
        match c.kind {
            Kind::Zero => Ok(vec![0u8; want]),
            Kind::Data => {
                if c.clen != want as u64 {
                    return Err(bad(format!(
                        "{what}: stored {} bytes, {want} expected",
                        c.clen
                    )));
                }
                pread_vec(&self.f, c.at, c.clen, MAX_CHUNK, &what)
            }
            Kind::Zlib => {
                let src = pread_vec(&self.f, c.at, c.clen, MAX_CHUNK * 2, &what)?;
                read_exactly(flate2::read::ZlibDecoder::new(&src[..]), want, &what)
            }
            Kind::Bzip2 => {
                let src = pread_vec(&self.f, c.at, c.clen, MAX_CHUNK * 2, &what)?;
                read_exactly(bzip2::read::BzDecoder::new(&src[..]), want, &what).map_err(|e| {
                    bad(format!(
                        "{e} (bzip2 chunks are read as standard streams; the specification \
                         does not say whether their header is changed)"
                    ))
                })
            }
        }
    }
}

fn undocumented(m: String) -> io::Error {
    unsupported(&format!(
        "{m}: the chunk table is not laid out as the published ISZ specification 1.00 \
         describes (it may be encoded in a way no public document covers)"
    ))
}

impl Decoder for Isz {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        let want = self.size.saturating_sub(off).min(buf.len() as u64);
        if want == 0 {
            return Ok(0);
        }
        let i = (off / self.block) as usize;
        let rel = (off % self.block) as usize;
        if self.cache.as_ref().is_none_or(|(k, _)| *k != i) {
            let d = self.decode(i)?;
            self.cache = Some((i, d));
        }
        let d = self.cache.as_ref().map_or(&[][..], |(_, d)| d.as_slice());
        let n = (d.len().saturating_sub(rel)).min(want as usize);
        buf[..n].copy_from_slice(&d[rel..rel + n]);
        Ok(n)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::container::open;
    use crate::container::testutil::mutations;
    use crate::dmg::tests::{compress, sample};
    use crate::vhd::tests::tmp;
    use std::io::Read;

    /// An ISZ image from the specification: 3-byte chunk pointers.
    pub fn build(data: &[u8], block: usize, kinds: &[u64]) -> Vec<u8> {
        let sect = 2048usize;
        let n = data.len().div_ceil(block);
        let mut h = vec![0u8; HEADER_LEN];
        h[..4].copy_from_slice(MAGIC);
        h[4] = HEADER_LEN as u8;
        h[5] = 1;
        h[6..10].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        h[10..12].copy_from_slice(&(sect as u16).to_le_bytes());
        h[12..16].copy_from_slice(&((data.len() / sect) as u32).to_le_bytes());
        h[25..29].copy_from_slice(&(n as u32).to_le_bytes());
        h[29..33].copy_from_slice(&(block as u32).to_le_bytes());
        h[33] = 3;
        h[35..39].copy_from_slice(&(HEADER_LEN as u32).to_le_bytes());
        let data_offs = HEADER_LEN + 3 * n;
        h[43..47].copy_from_slice(&(data_offs as u32).to_le_bytes());
        let mut table = Vec::new();
        let mut body = Vec::new();
        for (i, c) in data.chunks(block).enumerate() {
            let mut k = kinds[i % kinds.len()];
            if c.iter().all(|&b| b == 0) {
                k = 0;
            }
            let stored = match k {
                0 => Vec::new(),
                1 => c.to_vec(),
                2 => compress(0x8000_0005, c),
                _ => compress(0x8000_0006, c),
            };
            let len = if k == 0 { 0 } else { stored.len() as u64 };
            let v = (k << 22) | len;
            table.extend_from_slice(&v.to_le_bytes()[..3]);
            body.extend_from_slice(&stored);
        }
        h.extend_from_slice(&table);
        h.extend_from_slice(&body);
        h
    }

    #[test]
    fn decodes_every_chunk_kind() {
        let d = tmp("isz1");
        let data = sample(2048 * 40);
        let img = build(&data, 2048 * 4, &[1, 2, 3]);
        let p = d.join("a.isz");
        std::fs::write(&p, &img).unwrap();
        let (info, mut r) = open(&p).unwrap().unwrap();
        assert_eq!(info.kind, ContainerKind::Isz);
        let mut got = Vec::new();
        r.read_to_end(&mut got).unwrap();
        assert_eq!(got, data);
    }

    #[test]
    fn encrypted_and_inconsistent_tables_are_refused() {
        let d = tmp("isz2");
        let data = sample(2048 * 8);
        let mut img = build(&data, 2048 * 4, &[2]);
        img[16] = 4;
        std::fs::write(d.join("e.isz"), &img).unwrap();
        let e = open(&d.join("e.isz")).err().unwrap().to_string();
        assert!(e.contains("encrypted, not supported"), "{e}");
        let mut img = build(&data, 2048 * 4, &[2]);
        img.push(0);
        std::fs::write(d.join("x.isz"), &img).unwrap();
        let e = open(&d.join("x.isz")).err().unwrap().to_string();
        assert!(e.contains("not laid out"), "{e}");
    }

    #[test]
    fn hostile_inputs_do_not_panic() {
        let d = tmp("isz3");
        let good = build(&sample(2048 * 16), 2048 * 2, &[1, 2, 3]);
        for (i, m) in mutations(&good, 9, 400).into_iter().enumerate() {
            let p = d.join(format!("m{i}.isz"));
            std::fs::write(&p, &m).unwrap();
            if let Ok(Some((_, r))) = open(&p) {
                let mut v = Vec::new();
                let _ = r.take(4 << 20).read_to_end(&mut v);
            }
            let _ = std::fs::remove_file(&p);
        }
    }
}
