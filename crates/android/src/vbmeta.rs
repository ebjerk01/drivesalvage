// SPDX-License-Identifier: GPL-3.0-or-later
//! Android Verified Boot 2.0: the `vbmeta` structure (in a vbmeta
//! partition, or at the end of a partition image behind an `AVBf` footer),
//! its descriptors, and checks that need no key: the vbmeta hash, the
//! hash-descriptor digests and the hashtree root digests of partition
//! images that are at hand. Signatures are reported, never checked
//! against a trusted key, and nothing is ever modified.
//!
//! Provenance: written from the public AVB documentation (the `README.md`
//! of Android's `external/avb` project: the vbmeta image layout of header,
//! authentication data and auxiliary data blocks, the descriptor types,
//! the footer, rollback indexes, flags, the dm-verity hash tree and how
//! the salt is used) and from source.android.com "Verified Boot" pages;
//! the byte layouts of the 256-byte header, the descriptors and the
//! 64-byte footer from public write-ups of the format, confirmed against
//! `avbtool info_image` output on images it made, run as a black box
//! where available (see docs/ANDROID.md). The dm-verity tree from the
//! kernel's `Documentation/admin-guide/device-mapper/verity.rst`. No
//! libavb or avbtool code was read.

use std::io::{self, Read, Seek, SeekFrom};

use serde::Serialize;
use sha2::{Digest, Sha256, Sha512};

use crate::bytes::{be32, be64, cstr, hex};

/// vbmeta magic.
pub const MAGIC: &[u8; 4] = b"AVB0";
/// Footer magic.
pub const FOOTER_MAGIC: &[u8; 4] = b"AVBf";
/// Footer size.
pub const FOOTER_SIZE: u64 = 64;
/// Largest vbmeta accepted.
const MAX_VBMETA: u64 = 1 << 20;

/// An `AVBf` footer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Footer {
    /// Version `major.minor`.
    pub version: String,
    /// Bytes of the image before AVB data was appended.
    pub original_image_size: u64,
    /// Offset of the vbmeta structure.
    pub vbmeta_offset: u64,
    /// Bytes of the vbmeta structure.
    pub vbmeta_size: u64,
}

/// A descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Descriptor {
    /// A key/value property.
    Property {
        /// Key.
        key: String,
        /// Value (lossy text).
        value: String,
    },
    /// A dm-verity hash tree over a partition.
    Hashtree {
        /// Partition.
        partition: String,
        /// dm-verity version.
        dm_verity_version: u32,
        /// Bytes of data covered.
        image_size: u64,
        /// Tree offset in the partition.
        tree_offset: u64,
        /// Tree bytes.
        tree_size: u64,
        /// Data block size.
        data_block_size: u32,
        /// Hash block size.
        hash_block_size: u32,
        /// FEC parity roots (0: no FEC).
        fec_num_roots: u32,
        /// FEC offset.
        fec_offset: u64,
        /// FEC bytes.
        fec_size: u64,
        /// Hash algorithm.
        hash_algorithm: String,
        /// Salt, hex.
        salt: String,
        /// Root digest, hex.
        root_digest: String,
        /// Flags.
        flags: u32,
    },
    /// A digest of a whole partition.
    Hash {
        /// Partition.
        partition: String,
        /// Bytes hashed.
        image_size: u64,
        /// Hash algorithm.
        hash_algorithm: String,
        /// Salt, hex.
        salt: String,
        /// Digest, hex.
        digest: String,
        /// Flags.
        flags: u32,
    },
    /// A kernel command-line fragment.
    KernelCmdline {
        /// Flags (1: only when hashtree is enabled, 2: only when disabled).
        flags: u32,
        /// The fragment.
        cmdline: String,
    },
    /// Verification delegated to another partition's own vbmeta.
    ChainPartition {
        /// Partition.
        partition: String,
        /// Rollback index location.
        rollback_index_location: u32,
        /// SHA-256 of the public key it must be signed with.
        public_key_sha256: String,
        /// Flags.
        flags: u32,
    },
    /// Unknown tag.
    Unknown {
        /// Tag.
        tag: u64,
        /// Bytes.
        bytes: u64,
    },
}

/// A parsed vbmeta structure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VbMeta {
    /// Offset in the image.
    pub offset: u64,
    /// Footer, when the vbmeta came from one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub footer: Option<Footer>,
    /// Required libavb version.
    pub required_libavb_version: String,
    /// Algorithm name (`SHA256_RSA4096`, `NONE`, ...).
    pub algorithm: String,
    /// Rollback index.
    pub rollback_index: u64,
    /// Rollback index location.
    pub rollback_index_location: u32,
    /// Header flags (1: hashtree disabled, 2: verification disabled).
    pub flags: u32,
    /// Flag names.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub flag_names: Vec<&'static str>,
    /// Release string (`avbtool 1.x.y`).
    pub release: String,
    /// SHA-256 of the embedded public key (absent: unsigned).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_key_sha256: Option<String>,
    /// Signature bytes (0: unsigned).
    pub signature_bytes: u64,
    /// The recorded hash of header + auxiliary data matches what we compute
    /// (`None`: algorithm NONE, nothing to compare).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash_ok: Option<bool>,
    /// Descriptors.
    pub descriptors: Vec<Descriptor>,
    /// Problems.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<String>,
}

fn algorithm(a: u32) -> (&'static str, Option<&'static str>) {
    match a {
        0 => ("NONE", None),
        1 => ("SHA256_RSA2048", Some("sha256")),
        2 => ("SHA256_RSA4096", Some("sha256")),
        3 => ("SHA256_RSA8192", Some("sha256")),
        4 => ("SHA512_RSA2048", Some("sha512")),
        5 => ("SHA512_RSA4096", Some("sha512")),
        6 => ("SHA512_RSA8192", Some("sha512")),
        _ => ("UNKNOWN", None),
    }
}

fn digest(alg: &str, parts: &[&[u8]]) -> Option<Vec<u8>> {
    match alg {
        "sha256" => {
            let mut h = Sha256::new();
            for p in parts {
                h.update(p);
            }
            Some(h.finalize().to_vec())
        }
        "sha512" => {
            let mut h = Sha512::new();
            for p in parts {
                h.update(p);
            }
            Some(h.finalize().to_vec())
        }
        _ => None,
    }
}

/// Parse a footer from the last 64 bytes of an image.
pub fn footer(last64: &[u8]) -> Option<Footer> {
    if last64.len() < 64 || !last64.starts_with(FOOTER_MAGIC) {
        return None;
    }
    Some(Footer {
        version: format!("{}.{}", be32(last64, 4), be32(last64, 8)),
        original_image_size: be64(last64, 12),
        vbmeta_offset: be64(last64, 20),
        vbmeta_size: be64(last64, 28),
    })
}

fn slice(b: &[u8], off: u64, len: u64) -> Option<&[u8]> {
    let s = usize::try_from(off).ok()?;
    let e = s.checked_add(usize::try_from(len).ok()?)?;
    b.get(s..e)
}

fn parse_descriptors(d: &[u8], issues: &mut Vec<String>) -> Vec<Descriptor> {
    let mut out = Vec::new();
    let mut p = 0usize;
    while p + 16 <= d.len() {
        let tag = be64(d, p);
        let nb = be64(d, p + 8);
        let Some(body) = slice(d, p as u64, 16u64.saturating_add(nb)) else {
            issues.push(format!("descriptor at {p} runs past the descriptor area"));
            break;
        };
        let name_after = |fixed: usize, nlen: u32| -> Option<(String, usize)> {
            let n = slice(body, fixed as u64, nlen as u64)?;
            Some((
                String::from_utf8_lossy(n).into_owned(),
                fixed + nlen as usize,
            ))
        };
        let desc = match tag {
            0 => {
                let kl = be64(body, 16);
                let vl = be64(body, 24);
                match (
                    slice(body, 32, kl),
                    slice(body, 33u64.saturating_add(kl), vl),
                ) {
                    (Some(k), Some(v)) => Some(Descriptor::Property {
                        key: String::from_utf8_lossy(k).into_owned(),
                        value: String::from_utf8_lossy(v).into_owned(),
                    }),
                    _ => None,
                }
            }
            1 => {
                let nlen = be32(body, 104);
                let slen = be32(body, 108);
                let rlen = be32(body, 112);
                name_after(180, nlen).and_then(|(partition, at)| {
                    let salt = slice(body, at as u64, slen as u64)?;
                    let root = slice(body, at as u64 + slen as u64, rlen as u64)?;
                    Some(Descriptor::Hashtree {
                        partition,
                        dm_verity_version: be32(body, 16),
                        image_size: be64(body, 20),
                        tree_offset: be64(body, 28),
                        tree_size: be64(body, 36),
                        data_block_size: be32(body, 44),
                        hash_block_size: be32(body, 48),
                        fec_num_roots: be32(body, 52),
                        fec_offset: be64(body, 56),
                        fec_size: be64(body, 64),
                        hash_algorithm: cstr(body, 72, 32),
                        salt: hex(salt),
                        root_digest: hex(root),
                        flags: be32(body, 116),
                    })
                })
            }
            2 => {
                let nlen = be32(body, 56);
                let slen = be32(body, 60);
                let dlen = be32(body, 64);
                name_after(132, nlen).and_then(|(partition, at)| {
                    let salt = slice(body, at as u64, slen as u64)?;
                    let dg = slice(body, at as u64 + slen as u64, dlen as u64)?;
                    Some(Descriptor::Hash {
                        partition,
                        image_size: be64(body, 16),
                        hash_algorithm: cstr(body, 24, 32),
                        salt: hex(salt),
                        digest: hex(dg),
                        flags: be32(body, 68),
                    })
                })
            }
            3 => {
                let len = be32(body, 20);
                slice(body, 24, len as u64).map(|c| Descriptor::KernelCmdline {
                    flags: be32(body, 16),
                    cmdline: String::from_utf8_lossy(c).into_owned(),
                })
            }
            4 => {
                let nlen = be32(body, 20);
                let klen = be32(body, 24);
                name_after(92, nlen).and_then(|(partition, at)| {
                    let key = slice(body, at as u64, klen as u64)?;
                    Some(Descriptor::ChainPartition {
                        partition,
                        rollback_index_location: be32(body, 16),
                        public_key_sha256: hex(&Sha256::digest(key)),
                        flags: be32(body, 28),
                    })
                })
            }
            t => Some(Descriptor::Unknown { tag: t, bytes: nb }),
        };
        match desc {
            Some(x) => out.push(x),
            None => issues.push(format!("descriptor at {p} (tag {tag}) is malformed")),
        }
        p = p.saturating_add(16).saturating_add(nb as usize);
        if out.len() > 4096 {
            issues.push("more than 4096 descriptors".into());
            break;
        }
    }
    out
}

/// Parse a vbmeta structure from `b` (which starts with `AVB0`).
pub fn parse(b: &[u8], offset: u64) -> Result<VbMeta, String> {
    if b.len() < 256 || !b.starts_with(MAGIC) {
        return Err("not a vbmeta structure (no AVB0 magic)".into());
    }
    let auth = be64(b, 12);
    let aux = be64(b, 20);
    let total = 256u64.saturating_add(auth).saturating_add(aux);
    if total > b.len() as u64 {
        return Err(format!(
            "vbmeta needs {total} bytes, {} available (truncated)",
            b.len()
        ));
    }
    let auth_b = &b[256..256 + auth as usize];
    let aux_b = &b[256 + auth as usize..total as usize];
    let (alg_name, alg_hash) = algorithm(be32(b, 28));
    let mut issues = Vec::new();
    let hash = slice(auth_b, be64(b, 32), be64(b, 40));
    let sig_size = be64(b, 56);
    let pk = slice(aux_b, be64(b, 64), be64(b, 72)).filter(|k| !k.is_empty());
    let hash_ok = match (alg_hash, hash) {
        (Some(h), Some(want)) => Some(digest(h, &[&b[..256], aux_b]).is_some_and(|d| d == want)),
        (Some(_), None) => {
            issues.push("the hash lies outside the authentication block".into());
            Some(false)
        }
        _ => None,
    };
    if hash_ok == Some(false) {
        issues.push(
            "the vbmeta hash does not match: the header or descriptors were changed or damaged"
                .into(),
        );
    }
    let descriptors = match slice(aux_b, be64(b, 96), be64(b, 104)) {
        Some(d) => parse_descriptors(d, &mut issues),
        None => {
            issues.push("the descriptors lie outside the auxiliary block".into());
            Vec::new()
        }
    };
    let flags = be32(b, 120);
    let mut flag_names = Vec::new();
    if flags & 1 != 0 {
        flag_names.push("hashtree_disabled");
    }
    if flags & 2 != 0 {
        flag_names.push("verification_disabled");
    }
    Ok(VbMeta {
        offset,
        footer: None,
        required_libavb_version: format!("{}.{}", be32(b, 4), be32(b, 8)),
        algorithm: alg_name.to_string(),
        rollback_index: be64(b, 112),
        rollback_index_location: be32(b, 124),
        flags,
        flag_names,
        release: cstr(b, 128, 48),
        public_key_sha256: pk.map(|k| hex(&Sha256::digest(k))),
        signature_bytes: sig_size,
        hash_ok,
        descriptors,
        issues,
    })
}

/// Find and parse the vbmeta of an image of `len` bytes: at byte 0 (a
/// vbmeta partition) or through the footer in the last 64 bytes.
pub fn read<R: Read + Seek>(r: &mut R, len: u64) -> Result<VbMeta, String> {
    let mut head = [0u8; 4];
    r.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let n = r.read(&mut head).map_err(|e| e.to_string())?;
    let (off, size, foot) = if n == 4 && &head == MAGIC {
        (0, len.min(MAX_VBMETA), None)
    } else {
        if len < FOOTER_SIZE {
            return Err("no vbmeta: too small".into());
        }
        let mut last = vec![0u8; 64];
        r.seek(SeekFrom::Start(len - 64))
            .map_err(|e| e.to_string())?;
        r.read_exact(&mut last).map_err(|e| e.to_string())?;
        let f = footer(&last).ok_or("no vbmeta: neither AVB0 at byte 0 nor an AVBf footer")?;
        if f.vbmeta_size > MAX_VBMETA || f.vbmeta_offset.saturating_add(f.vbmeta_size) > len {
            return Err(format!(
                "the footer points at {} bytes at {}, outside the image",
                f.vbmeta_size, f.vbmeta_offset
            ));
        }
        (f.vbmeta_offset, f.vbmeta_size, Some(f))
    };
    let mut b = vec![0u8; size as usize];
    r.seek(SeekFrom::Start(off)).map_err(|e| e.to_string())?;
    let got = read_full(r, &mut b).map_err(|e| e.to_string())?;
    b.truncate(got);
    let mut v = parse(&b, off)?;
    v.footer = foot;
    Ok(v)
}

fn read_full<R: Read>(r: &mut R, b: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < b.len() {
        match r.read(&mut b[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .filter_map(|i| u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok())
        .collect()
}

/// The outcome of checking a partition image against a descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    /// Partition.
    pub partition: String,
    /// `hash` or `hashtree`.
    pub kind: &'static str,
    /// `match`, `MISMATCH`, or why it could not be checked.
    pub result: String,
}

/// Check a `Hash` or `Hashtree` descriptor against the partition image
/// `r` (`len` bytes). `progress(done, total)` returning false stops.
pub fn check<R: Read + Seek>(
    d: &Descriptor,
    r: &mut R,
    len: u64,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Option<Check> {
    match d {
        Descriptor::Hash {
            partition,
            image_size,
            hash_algorithm,
            salt,
            digest: want,
            ..
        } => {
            let result = (|| {
                if *image_size > len {
                    return format!(
                        "the image has {len} bytes, the descriptor covers {image_size}"
                    );
                }
                let salt = unhex(salt);
                let alg = hash_algorithm.as_str();
                let mut h = match alg {
                    "sha256" => Hasher::A(Sha256::new()),
                    "sha512" => Hasher::B(Sha512::new()),
                    _ => return format!("hash algorithm {alg} is not supported"),
                };
                h.update(&salt);
                if r.seek(SeekFrom::Start(0)).is_err() {
                    return "cannot read the image".into();
                }
                let mut buf = vec![0u8; 1 << 20];
                let mut left = *image_size;
                while left > 0 {
                    let n = left.min(buf.len() as u64) as usize;
                    if r.read_exact(&mut buf[..n]).is_err() {
                        return "cannot read the image".into();
                    }
                    h.update(&buf[..n]);
                    left -= n as u64;
                    if !progress(image_size - left, *image_size) {
                        return "cancelled".into();
                    }
                }
                let got = h.finish();
                if hex(&got) == *want {
                    "match".into()
                } else {
                    "MISMATCH".into()
                }
            })();
            Some(Check {
                partition: partition.clone(),
                kind: "hash",
                result,
            })
        }
        Descriptor::Hashtree {
            partition,
            image_size,
            data_block_size,
            hash_block_size,
            hash_algorithm,
            salt,
            root_digest,
            ..
        } => {
            let result = match hashtree_root(
                r,
                len,
                *image_size,
                *data_block_size,
                *hash_block_size,
                hash_algorithm,
                &unhex(salt),
                progress,
            ) {
                Ok(root) if hex(&root) == *root_digest => "match".into(),
                Ok(_) => "MISMATCH".into(),
                Err(e) => e,
            };
            Some(Check {
                partition: partition.clone(),
                kind: "hashtree",
                result,
            })
        }
        _ => None,
    }
}

/// Compute the dm-verity root digest over the first `size` bytes of `r`.
#[allow(clippy::too_many_arguments)]
pub fn hashtree_root<R: Read + Seek>(
    r: &mut R,
    len: u64,
    size: u64,
    dbs: u32,
    hbs: u32,
    alg: &str,
    salt: &[u8],
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<Vec<u8>, String> {
    if size > len {
        return Err(format!("the image has {len} bytes, the tree covers {size}"));
    }
    if alg != "sha256" && alg != "sha512" {
        return Err(format!("hash algorithm {alg} is not supported"));
    }
    if !(512..=65536).contains(&dbs) || !(512..=65536).contains(&hbs) {
        return Err(format!("implausible block sizes {dbs}/{hbs}"));
    }
    let h = |b: &[u8]| digest(alg, &[salt, b]).unwrap_or_default();
    // Level 0: digests of the data blocks.
    let mut level: Vec<u8> = Vec::new();
    r.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let mut blk = vec![0u8; dbs as usize];
    let mut done = 0u64;
    while done < size {
        let n = (size - done).min(dbs as u64) as usize;
        blk.fill(0);
        r.read_exact(&mut blk[..n])
            .map_err(|e| format!("cannot read the image: {e}"))?;
        level.extend_from_slice(&h(&blk));
        done += n as u64;
        if done % (64 << 20) < dbs as u64 && !progress(done, size) {
            return Err("cancelled".into());
        }
    }
    if level.len() <= digest_len(alg) && size <= dbs as u64 {
        // One data block: its digest is the root.
        return Ok(level);
    }
    loop {
        // Pad the level to whole hash blocks, then hash each block.
        let hb = hbs as usize;
        while !level.len().is_multiple_of(hb) {
            level.push(0);
        }
        if level.len() == hb {
            return Ok(h(&level));
        }
        let mut up = Vec::with_capacity(level.len() / hb * digest_len(alg));
        for b in level.chunks(hb) {
            up.extend_from_slice(&h(b));
        }
        level = up;
    }
}

enum Hasher {
    A(Sha256),
    B(Sha512),
}

impl Hasher {
    fn update(&mut self, b: &[u8]) {
        match self {
            Hasher::A(h) => h.update(b),
            Hasher::B(h) => h.update(b),
        }
    }

    fn finish(self) -> Vec<u8> {
        match self {
            Hasher::A(h) => h.finalize().to_vec(),
            Hasher::B(h) => h.finalize().to_vec(),
        }
    }
}

fn digest_len(alg: &str) -> usize {
    if alg == "sha512" {
        64
    } else {
        32
    }
}

#[doc(hidden)]
pub mod testimg {
    //! A generated vbmeta with a hash and a property descriptor,
    //! algorithm NONE or with a SHA-256 hash (no real signature).
    use super::*;

    fn desc(tag: u64, body: &[u8]) -> Vec<u8> {
        let mut b = body.to_vec();
        while !(b.len() + 16).is_multiple_of(8) {
            b.push(0);
        }
        let mut v = tag.to_be_bytes().to_vec();
        v.extend_from_slice(&(b.len() as u64).to_be_bytes());
        v.extend_from_slice(&b);
        v
    }

    /// vbmeta over `image` as partition `name`.
    pub fn build(name: &str, image: &[u8], salt: &[u8], hashed: bool) -> Vec<u8> {
        let mut hd = vec![0u8; 116];
        hd[0..8].copy_from_slice(&(image.len() as u64).to_be_bytes());
        hd[8..14].copy_from_slice(b"sha256");
        hd[40..44].copy_from_slice(&(name.len() as u32).to_be_bytes());
        hd[44..48].copy_from_slice(&(salt.len() as u32).to_be_bytes());
        hd[48..52].copy_from_slice(&32u32.to_be_bytes());
        hd.extend_from_slice(name.as_bytes());
        hd.extend_from_slice(salt);
        hd.extend_from_slice(&digest("sha256", &[salt, image]).unwrap());
        let mut pd = Vec::new();
        pd.extend_from_slice(&3u64.to_be_bytes());
        pd.extend_from_slice(&3u64.to_be_bytes());
        pd.extend_from_slice(b"key\0val\0");
        let mut descs = desc(2, &hd);
        descs.extend(desc(0, &pd));
        let aux = descs.clone();
        let auth = if hashed { vec![0u8; 64] } else { Vec::new() };
        let mut h = vec![0u8; 256];
        h[0..4].copy_from_slice(MAGIC);
        h[4..8].copy_from_slice(&1u32.to_be_bytes());
        h[12..20].copy_from_slice(&(auth.len() as u64).to_be_bytes());
        h[20..28].copy_from_slice(&(aux.len() as u64).to_be_bytes());
        h[28..32].copy_from_slice(&(if hashed { 2u32 } else { 0 }).to_be_bytes());
        if hashed {
            h[40..48].copy_from_slice(&32u64.to_be_bytes());
        }
        h[96..104].copy_from_slice(&0u64.to_be_bytes());
        h[104..112].copy_from_slice(&(descs.len() as u64).to_be_bytes());
        h[112..120].copy_from_slice(&7u64.to_be_bytes());
        h[128..139].copy_from_slice(b"avbtool 1.3");
        let mut auth = auth;
        if hashed {
            let d = digest("sha256", &[&h, &aux]).unwrap();
            auth[..32].copy_from_slice(&d);
        }
        let mut v = h;
        v.extend_from_slice(&auth);
        v.extend_from_slice(&aux);
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn parses_and_checks_hash_descriptor() {
        let image: Vec<u8> = (0..10_000u32).map(|i| i as u8).collect();
        let v = testimg::build("boot", &image, b"salt", true);
        let m = parse(&v, 0).unwrap();
        assert_eq!(m.algorithm, "SHA256_RSA4096");
        assert_eq!(m.hash_ok, Some(true));
        assert_eq!(m.rollback_index, 7);
        assert_eq!(m.release, "avbtool 1.3");
        assert_eq!(m.descriptors.len(), 2);
        let c = check(
            &m.descriptors[0],
            &mut Cursor::new(&image),
            10_000,
            &mut |_, _| true,
        )
        .unwrap();
        assert_eq!(c.result, "match");
        let mut bad = image.clone();
        bad[5] ^= 1;
        let c = check(
            &m.descriptors[0],
            &mut Cursor::new(&bad),
            10_000,
            &mut |_, _| true,
        )
        .unwrap();
        assert_eq!(c.result, "MISMATCH");
        assert!(
            matches!(&m.descriptors[1], Descriptor::Property { key, value } if key == "key" && value == "val")
        );
        // A changed descriptor breaks the vbmeta hash.
        let mut v2 = v.clone();
        let last = v2.len() - 20;
        v2[last] ^= 1;
        assert_eq!(parse(&v2, 0).unwrap().hash_ok, Some(false));
    }

    #[test]
    fn footer_is_followed() {
        let image = vec![5u8; 8192];
        let vb = testimg::build("system", &image, b"", false);
        let mut img = image.clone();
        let off = img.len() as u64;
        img.extend_from_slice(&vb);
        img.resize(16384 - 64, 0);
        let mut f = vec![0u8; 64];
        f[..4].copy_from_slice(FOOTER_MAGIC);
        f[4..8].copy_from_slice(&1u32.to_be_bytes());
        f[12..20].copy_from_slice(&8192u64.to_be_bytes());
        f[20..28].copy_from_slice(&off.to_be_bytes());
        f[28..36].copy_from_slice(&(vb.len() as u64).to_be_bytes());
        img.extend_from_slice(&f);
        let len = img.len() as u64;
        let m = read(&mut Cursor::new(img), len).unwrap();
        assert_eq!(m.footer.unwrap().original_image_size, 8192);
        assert_eq!(m.algorithm, "NONE");
        assert_eq!(m.hash_ok, None);
    }

    #[test]
    fn hashtree_root_two_levels() {
        // 3 data blocks of 4096 -> one hash block holds their 3 digests.
        let data = vec![0xABu8; 3 * 4096];
        let r = hashtree_root(
            &mut Cursor::new(&data),
            12288,
            12288,
            4096,
            4096,
            "sha256",
            b"s",
            &mut |_, _| true,
        )
        .unwrap();
        let leaf = digest("sha256", &[b"s", &data[..4096]]).unwrap();
        let mut blk = Vec::new();
        for _ in 0..3 {
            blk.extend_from_slice(&leaf);
        }
        blk.resize(4096, 0);
        assert_eq!(r, digest("sha256", &[b"s", &blk]).unwrap());
    }

    #[test]
    fn fuzz_never_panics() {
        let v = testimg::build("boot", b"abc", b"salt", true);
        let mut seed = 5u32;
        for _ in 0..4000 {
            let mut b = v.clone();
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let p = seed as usize % b.len();
            b[p] = (seed >> 11) as u8;
            b.truncate(256 + (seed >> 3) as usize % (b.len() - 255));
            let _ = parse(&b, 0);
        }
    }
}
