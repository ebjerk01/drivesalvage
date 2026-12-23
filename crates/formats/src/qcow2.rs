// SPDX-License-Identifier: GPL-3.0-or-later
//! QEMU qcow2 (versions 2 and 3), read only.
//!
//! Layout (all fields big-endian):
//! - header: `QFI\xfb`, version, backing file name (offset, size), cluster bits,
//!   virtual size, encryption method, L1 table (entries, offset), refcount table,
//!   snapshot table (count, offset); version 3 adds feature bits, the refcount
//!   order, the header length and (when the header is long enough) the compression
//!   type; header extensions follow (backing format, feature names, external data
//!   file, encryption header, bitmaps);
//! - a two-level map: the L1 table points at L2 tables of one cluster each; an
//!   L2 entry gives the host cluster (bits 9-55), the "reads as zeros" flag (bit 0,
//!   version 3) and the compressed flag (bit 62). A compressed entry holds the
//!   host byte offset in its low `62 - (cluster_bits - 8)` bits and the number of
//!   additional 512-byte sectors above them; the data is raw deflate (compression
//!   type 0) or a Zstandard frame (type 1);
//! - extended L2 entries (incompatible feature bit 4): 128 bits per cluster, the
//!   second word a bitmap of 32 subclusters (bits 0-31 allocated, 32-63 reads as
//!   zeros);
//! - an unallocated cluster reads from the backing file, or as zeros.
//!
//! Encrypted images (AES or LUKS) are detected and refused (no decryption), so is
//! an external data file. A dirty or corrupt flag is reported.
//!
//! Provenance: the qcow2 specification text in the QEMU documentation
//! (`docs/interop/qcow2.txt`, "QCOW2 Image Format", as published on qemu.org);
//! documentation only. Original code; validated against `qemu-img` (black box).

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use crate::container::{
    bad, be16, be32, be64, pread, pread_lax, pread_vec, resolve_parent, Backing, ContainerInfo,
    ContainerKind, Decoder, MAX_CHUNK, MAX_TABLE,
};

/// File magic.
pub const MAGIC: &[u8; 4] = b"QFI\xfb";

const L2_CACHE: usize = 32;

/// An opened qcow2 image.
pub struct Qcow2 {
    f: File,
    len: u64,
    size: u64,
    cluster_bits: u32,
    l1: Vec<u64>,
    extended: bool,
    zstd: bool,
    l2_cache: Vec<(u64, Vec<u64>)>,
    comp_cache: Option<(u64, Vec<u8>)>,
    backing: Option<Backing>,
    version: u32,
    fields: Vec<(String, String)>,
    parents: Vec<String>,
    notes: Vec<String>,
}

fn unsupported(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, msg.into())
}

impl Qcow2 {
    /// Opens a qcow2 file; `depth` counts the backing levels above it.
    pub fn open(path: &Path, f: File, len: u64, depth: usize) -> io::Result<Qcow2> {
        if len < 72 {
            return Err(bad("shorter than a qcow2 header"));
        }
        let mut h = [0u8; 112];
        pread_lax(&f, 0, &mut h)?;
        if &h[..4] != MAGIC {
            return Err(bad("no qcow2 magic"));
        }
        let version = be32(&h, 4);
        if version != 2 && version != 3 {
            return Err(unsupported(format!(
                "qcow2 version {version} (versions 2 and 3 are read; version 1 is the old \
                 qcow format)"
            )));
        }
        let backing_off = be64(&h, 8);
        let backing_len = be32(&h, 16);
        let cluster_bits = be32(&h, 20);
        let size = be64(&h, 24);
        let crypt = be32(&h, 32);
        let l1_size = u64::from(be32(&h, 36));
        let l1_off = be64(&h, 40);
        let nb_snapshots = be32(&h, 60);
        let snapshots_off = be64(&h, 64);
        if !(9..=21).contains(&cluster_bits) {
            return Err(bad(format!(
                "cluster bits {cluster_bits} outside 9..21 (512 bytes to 2 MiB)"
            )));
        }
        if crypt != 0 {
            return Err(unsupported(format!(
                "the image is encrypted ({}): detected, not decrypted (drivesalvage never \
                 decrypts); decrypt it with its owner's key using qemu-img first",
                match crypt {
                    1 => "AES",
                    2 => "LUKS",
                    _ => "unknown method",
                }
            )));
        }
        let cluster = 1u64 << cluster_bits;
        let mut notes = Vec::new();
        let mut extended = false;
        let mut zstd = false;
        let mut header_len = 72u64;
        let mut fields = vec![
            ("version".to_string(), version.to_string()),
            ("virtual size".into(), size.to_string()),
            ("cluster size".into(), cluster.to_string()),
        ];
        if version == 3 {
            let incompat = be64(&h, 72);
            header_len = u64::from(be32(&h, 100)).max(104);
            if header_len > cluster {
                return Err(bad(format!(
                    "header length {header_len} is beyond the first cluster"
                )));
            }
            if incompat & 1 != 0 {
                notes.push(
                    "marked dirty (not closed cleanly): reference counts may be off; the data \
                     map is still read"
                        .into(),
                );
            }
            if incompat & 2 != 0 {
                notes.push("marked corrupt by QEMU: some data may be wrong".into());
            }
            if incompat & 4 != 0 {
                return Err(unsupported(
                    "the data lives in an external data file, which is not read",
                ));
            }
            if incompat & 8 != 0 {
                if header_len <= 104 {
                    return Err(bad(
                        "compression type bit set but no compression type field",
                    ));
                }
                match h[104] {
                    0 => {}
                    1 => zstd = true,
                    t => return Err(unsupported(format!("compression type {t}"))),
                }
            }
            if incompat & 16 != 0 {
                extended = true;
                if cluster_bits < 14 {
                    return Err(bad("extended L2 entries need clusters of 16 KiB or more"));
                }
            }
            let unknown = incompat & !0x1f;
            if unknown != 0 {
                return Err(unsupported(format!(
                    "unknown incompatible features {unknown:#x}"
                )));
            }
            fields.push((
                "refcount bits".into(),
                (1u64 << be32(&h, 96).min(6)).to_string(),
            ));
        }
        fields.push((
            "compression".into(),
            if zstd { "zstd" } else { "zlib (deflate)" }.into(),
        ));
        if extended {
            fields.push(("L2 entries".into(), "extended (32 subclusters)".into()));
        }
        // Header extensions.
        let mut backing_fmt = None;
        let mut at = header_len;
        let end = cluster.min(len);
        for _ in 0..256 {
            if at + 8 > end {
                break;
            }
            let mut e = [0u8; 8];
            pread(&f, at, &mut e)?;
            let (t, l) = (be32(&e, 0), u64::from(be32(&e, 4)));
            if t == 0 {
                break;
            }
            if at + 8 + l > end {
                notes.push("a header extension runs past the first cluster".into());
                break;
            }
            match t {
                0xE279_2ACA => {
                    let d = pread_vec(&f, at + 8, l, 4096, "backing format")?;
                    backing_fmt = Some(
                        String::from_utf8_lossy(&d)
                            .trim_end_matches('\0')
                            .to_string(),
                    );
                }
                0x4441_5441 => {
                    return Err(unsupported("the data lives in an external data file"));
                }
                0x0537_be77 => {
                    return Err(unsupported(
                        "the image carries an encryption header: detected, not decrypted",
                    ));
                }
                0x2385_2875 => fields.push(("dirty bitmaps".into(), "present".into())),
                _ => {}
            }
            at += 8 + l.div_ceil(8) * 8;
        }
        // The L1 table.
        let l2_entries = cluster / if extended { 16 } else { 8 };
        let need = size.div_ceil(cluster).div_ceil(l2_entries);
        if l1_size < need {
            return Err(bad(format!(
                "the L1 table has {l1_size} entries; {need} are needed for {size} bytes"
            )));
        }
        if size > (1u64 << 62) {
            return Err(bad(format!("virtual size {size} is implausible")));
        }
        let l1_len = need * 8;
        if l1_off.checked_add(l1_len).is_none_or(|e| e > len) {
            return Err(bad("the L1 table lies outside the file"));
        }
        let raw = pread_vec(&f, l1_off, l1_len, MAX_TABLE, "L1 table")?;
        let l1: Vec<u64> = raw.as_chunks::<8>().0.iter().map(|c| be64(c, 0)).collect();
        let used = l1
            .iter()
            .filter(|&&e| e & 0x00ff_ffff_ffff_fe00 != 0)
            .count();
        fields.push(("L2 tables".into(), format!("{used} of {}", l1.len())));
        // Snapshots.
        if nb_snapshots > 0 {
            fields.push(("snapshots".into(), nb_snapshots.to_string()));
            let names = snapshot_names(&f, len, snapshots_off, nb_snapshots.min(1024));
            if !names.is_empty() {
                fields.push(("snapshot names".into(), names.join(", ")));
            }
            notes.push(
                "internal snapshots are listed only; the current state of the disk is read".into(),
            );
        }
        let mut q = Qcow2 {
            f,
            len,
            size,
            cluster_bits,
            l1,
            extended,
            zstd,
            l2_cache: Vec::new(),
            comp_cache: None,
            backing: None,
            version,
            fields,
            parents: Vec::new(),
            notes,
        };
        // The backing file.
        if backing_off != 0 && backing_len != 0 {
            if backing_len > 1023 || backing_off + u64::from(backing_len) > len {
                return Err(bad("the backing file name lies outside the file"));
            }
            let d = pread_vec(
                &q.f,
                backing_off,
                u64::from(backing_len),
                1024,
                "backing name",
            )?;
            let name = String::from_utf8_lossy(&d).into_owned();
            q.fields.push(("backing file".into(), name.clone()));
            if let Some(fm) = &backing_fmt {
                q.fields.push(("backing format".into(), fm.clone()));
            }
            let Some(pp) = resolve_parent(path, &name) else {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("the backing file '{name}' is not found; put it beside the image"),
                ));
            };
            let b = Backing::open(&pp, depth + 1)?;
            q.parents = b.chain.clone();
            q.backing = Some(b);
        }
        Ok(q)
    }

    /// The description for `inspect`.
    pub fn info(&self) -> ContainerInfo {
        ContainerInfo {
            kind: ContainerKind::Qcow2,
            path: String::new(),
            file_bytes: 0,
            size: self.size,
            variant: format!("v{}", self.version),
            fields: self.fields.clone(),
            parents: self.parents.clone(),
            notes: self.notes.clone(),
        }
    }

    fn l2(&mut self, l1i: u64) -> io::Result<Option<&Vec<u64>>> {
        let e = self.l1.get(l1i as usize).copied().unwrap_or(0);
        let off = e & 0x00ff_ffff_ffff_fe00;
        if off == 0 {
            return Ok(None);
        }
        if let Some(i) = self.l2_cache.iter().position(|(k, _)| *k == l1i) {
            let item = self.l2_cache.remove(i);
            self.l2_cache.push(item);
        } else {
            let cluster = 1u64 << self.cluster_bits;
            if off >= self.len {
                return Err(bad(format!(
                    "L2 table {l1i} lies beyond the end of the file"
                )));
            }
            let mut raw = vec![0u8; cluster as usize];
            pread_lax(&self.f, off, &mut raw)?;
            let t: Vec<u64> = raw.as_chunks::<8>().0.iter().map(|c| be64(c, 0)).collect();
            if self.l2_cache.len() >= L2_CACHE {
                self.l2_cache.remove(0);
            }
            self.l2_cache.push((l1i, t));
        }
        Ok(self.l2_cache.last().map(|(_, t)| t))
    }

    fn backing_read(&mut self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        match self.backing.as_mut() {
            Some(b) => b.read_at(off, buf),
            None => {
                buf.fill(0);
                Ok(())
            }
        }
    }

    fn compressed(&mut self, entry: u64, cluster_idx: u64) -> io::Result<&[u8]> {
        if self
            .comp_cache
            .as_ref()
            .is_none_or(|(k, _)| *k != cluster_idx)
        {
            let cb = self.cluster_bits;
            let cluster = 1usize << cb;
            let x = 62 - (cb - 8);
            let host = entry & ((1u64 << x) - 1);
            let sectors = (entry >> x) & ((1u64 << (62 - x)) - 1);
            let comp_len = ((sectors + 1) * 512).saturating_sub(host & 511);
            if comp_len > MAX_CHUNK || host >= self.len {
                return Err(bad(format!(
                    "compressed cluster {cluster_idx} lies outside the file"
                )));
            }
            let comp_len = comp_len.min(self.len - host);
            let mut c = vec![0u8; comp_len as usize];
            pread(&self.f, host, &mut c)?;
            let out = if self.zstd {
                let mut out = Vec::with_capacity(cluster);
                zrip::decompress_frame_into(&c, &mut out, cluster).map_err(|e| {
                    bad(format!(
                        "compressed cluster {cluster_idx}: Zstandard: {e:?}"
                    ))
                })?;
                out
            } else {
                let mut d = flate2::read::DeflateDecoder::new(&c[..]);
                let mut out = vec![0u8; cluster];
                let mut got = 0;
                while got < cluster {
                    match d.read(&mut out[got..]) {
                        Ok(0) => break,
                        Ok(n) => got += n,
                        Err(e) => {
                            return Err(bad(format!(
                                "compressed cluster {cluster_idx}: deflate: {e}"
                            )))
                        }
                    }
                }
                out.truncate(got);
                out
            };
            if out.len() != cluster {
                return Err(bad(format!(
                    "compressed cluster {cluster_idx} decompresses to {} bytes, not {cluster}",
                    out.len()
                )));
            }
            self.comp_cache = Some((cluster_idx, out));
        }
        Ok(self
            .comp_cache
            .as_ref()
            .map_or(&[][..], |(_, v)| v.as_slice()))
    }
}

fn snapshot_names(f: &File, len: u64, mut at: u64, n: u32) -> Vec<String> {
    let mut names = Vec::new();
    for _ in 0..n {
        let mut h = [0u8; 40];
        if at.checked_add(40).is_none_or(|e| e > len) || pread(f, at, &mut h).is_err() {
            break;
        }
        let id_len = u64::from(be16(&h, 12));
        let name_len = u64::from(be16(&h, 14));
        let extra = u64::from(be32(&h, 36));
        let body = 40 + extra;
        let mut name = vec![0u8; name_len as usize];
        if at + body + id_len + name_len > len || pread(f, at + body + id_len, &mut name).is_err() {
            break;
        }
        names.push(String::from_utf8_lossy(&name).into_owned());
        at += (body + id_len + name_len).div_ceil(8) * 8;
    }
    names
}

impl Decoder for Qcow2 {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        let want = self.size.saturating_sub(off).min(buf.len() as u64) as usize;
        if want == 0 {
            return Ok(0);
        }
        let cb = self.cluster_bits;
        let cluster = 1u64 << cb;
        let ci = off >> cb;
        let inner = off & (cluster - 1);
        let mut n = ((cluster - inner) as usize).min(want);
        let per = cluster / if self.extended { 16 } else { 8 };
        let (l1i, l2i) = (ci / per, ci % per);
        let extended = self.extended;
        let (entry, bitmap) = match self.l2(l1i)? {
            None => (0, 0),
            Some(t) => {
                if extended {
                    (t[(2 * l2i) as usize], t[(2 * l2i + 1) as usize])
                } else {
                    (t[l2i as usize], 0)
                }
            }
        };
        let out = &mut buf[..n];
        if entry & (1 << 62) != 0 {
            let data = self.compressed(entry, ci)?;
            out.copy_from_slice(&data[inner as usize..inner as usize + n]);
            return Ok(n);
        }
        let host = entry & 0x00ff_ffff_ffff_fe00;
        if extended {
            let sc = cluster / 32;
            let s = inner / sc;
            n = n.min((sc - inner % sc) as usize);
            let out = &mut buf[..n];
            if bitmap & (1 << (32 + s)) != 0 {
                out.fill(0);
            } else if bitmap & (1 << s) != 0 {
                pread_lax(&self.f, host + inner, out)?;
            } else {
                self.backing_read(off, out)?;
            }
            return Ok(n);
        }
        if self.version >= 3 && entry & 1 != 0 {
            out.fill(0);
        } else if host == 0 {
            self.backing_read(off, out)?;
        } else {
            pread_lax(&self.f, host + inner, out)?;
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::open;
    use crate::container::testutil::mutations;
    use crate::vhd::tests::tmp;
    use std::io::Read;

    /// A version 3 image of `size` bytes with 4 KiB clusters (cluster bits 12):
    /// header, L1 at cluster 1, one L2 at cluster 2, data from cluster 3.
    /// `clusters` are (virtual cluster index, data or `None` for a zero flag).
    fn image(
        size: u64,
        clusters: &[(u64, Option<Vec<u8>>)],
        compressed: &[(u64, Vec<u8>)],
    ) -> Vec<u8> {
        let cb = 12u32;
        let cs = 1usize << cb;
        let mut out = vec![0u8; 3 * cs];
        out[..4].copy_from_slice(MAGIC);
        out[4..8].copy_from_slice(&3u32.to_be_bytes());
        out[20..24].copy_from_slice(&cb.to_be_bytes());
        out[24..32].copy_from_slice(&size.to_be_bytes());
        out[36..40].copy_from_slice(&1u32.to_be_bytes());
        out[40..48].copy_from_slice(&(cs as u64).to_be_bytes());
        out[96..100].copy_from_slice(&4u32.to_be_bytes());
        out[100..104].copy_from_slice(&104u32.to_be_bytes());
        out[cs..cs + 8].copy_from_slice(&((2 * cs) as u64 | 1 << 63).to_be_bytes());
        for (i, d) in clusters {
            let e = match d {
                Some(d) => {
                    let at = out.len() as u64;
                    let mut d = d.clone();
                    d.resize(cs, 0);
                    out.extend_from_slice(&d);
                    at | 1 << 63
                }
                None => 1,
            };
            let p = 2 * cs + 8 * *i as usize;
            out[p..p + 8].copy_from_slice(&e.to_be_bytes());
        }
        for (i, d) in compressed {
            let mut z = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
            std::io::Write::write_all(&mut z, d).unwrap();
            let c = z.finish().unwrap();
            let at = out.len() as u64 + 7; // deliberately unaligned
            out.resize(at as usize, 0xEE);
            out.extend_from_slice(&c);
            let sectors = ((at & 511) + c.len() as u64).div_ceil(512) - 1;
            let x = 62 - (cb - 8);
            let e = 1u64 << 62 | sectors << x | at;
            let p = 2 * cs + 8 * *i as usize;
            out[p..p + 8].copy_from_slice(&e.to_be_bytes());
        }
        out
    }

    fn pattern(n: usize, seed: u8) -> Vec<u8> {
        (0..n)
            .map(|i| (i as u8).wrapping_mul(13).wrapping_add(seed))
            .collect()
    }

    #[test]
    fn clusters_zero_flags_and_compression() {
        let d = tmp("q1");
        let a = pattern(4096, 1);
        let c = pattern(4096, 9);
        let img = image(
            5 * 4096,
            &[(0, Some(a.clone())), (2, None)],
            &[(3, c.clone())],
        );
        let p = d.join("a.qcow2");
        std::fs::write(&p, &img).unwrap();
        let (info, mut r) = open(&p).unwrap().unwrap();
        assert_eq!(info.kind, ContainerKind::Qcow2);
        let mut v = Vec::new();
        r.read_to_end(&mut v).unwrap();
        assert_eq!(v.len(), 5 * 4096);
        assert_eq!(&v[..4096], &a[..]);
        assert!(v[4096..3 * 4096].iter().all(|&b| b == 0));
        assert_eq!(&v[3 * 4096..4 * 4096], &c[..]);
    }

    #[test]
    fn backing_file() {
        let d = tmp("q2");
        let base = pattern(3 * 4096, 5);
        std::fs::write(d.join("base.raw"), &base).unwrap();
        let top = pattern(4096, 77);
        let mut img = image(3 * 4096, &[(1, Some(top.clone()))], &[]);
        let name = b"base.raw";
        let at = img.len() as u64;
        img.extend_from_slice(name);
        img[8..16].copy_from_slice(&at.to_be_bytes());
        img[16..20].copy_from_slice(&(name.len() as u32).to_be_bytes());
        std::fs::write(d.join("top.qcow2"), &img).unwrap();
        let (info, mut r) = open(&d.join("top.qcow2")).unwrap().unwrap();
        assert_eq!(info.parents.len(), 1);
        let mut v = Vec::new();
        r.read_to_end(&mut v).unwrap();
        let mut want = base.clone();
        want[4096..8192].copy_from_slice(&top);
        assert_eq!(v, want);
    }

    #[test]
    fn encrypted_is_refused() {
        let d = tmp("q3");
        let mut img = image(4096, &[], &[]);
        img[32..36].copy_from_slice(&2u32.to_be_bytes());
        std::fs::write(d.join("e.qcow2"), &img).unwrap();
        let e = open(&d.join("e.qcow2")).err().unwrap().to_string();
        assert!(e.contains("LUKS"), "{e}");
    }

    #[test]
    fn hostile_inputs_do_not_panic() {
        let d = tmp("q4");
        let good = image(
            8 * 4096,
            &[(0, Some(pattern(4096, 1))), (5, None)],
            &[(6, pattern(4096, 3))],
        );
        for (i, m) in mutations(&good, 23, 400).into_iter().enumerate() {
            let p = d.join(format!("m{i}.qcow2"));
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
