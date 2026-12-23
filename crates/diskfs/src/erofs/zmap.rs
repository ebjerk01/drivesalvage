// SPDX-License-Identifier: GPL-3.0-or-later
//! EROFS compressed files: the logical-cluster index (full and compact
//! forms), the extents it describes, and decompression.
//!
//! Provenance: written from `Documentation/filesystems/erofs.rst` and the
//! erofs.docs.kernel.org "Compression" page (logical clusters of 2^n
//! blocks, HEAD / NONHEAD / PLAIN cluster types, the per-file map header
//! after the inode, full 8-byte indexes and compacted 2- and 4-byte
//! indexes packed with a 32-bit block address per pack, big physical
//! clusters whose block count follows the head, zero padding before LZ4
//! data, the MicroLZMA and DEFLATE algorithms), with the exact bit layout
//! confirmed by black-box observation of `mkfs.erofs` (erofs-utils 1.9)
//! images (default compact indexes and `-E legacy-compress`) whose files
//! were compared byte for byte with the originals. No EROFS implementation
//! was read.

use std::io::{Read, Seek};

use drivesalvage_discfs::DiscImage;

use super::{le16, le32, Inode, Sb, COMPRESSED_COMPACT, COMPRESSED_FULL};

const PLAIN: u8 = 0;
const HEAD1: u8 = 1;
const NONHEAD: u8 = 2;
const HEAD2: u8 = 3;
const CBLKCNT: u32 = 1 << 11;

const ADV_COMPACTED_2B: u16 = 0x1;
const ADV_BIG_PCLUSTER_1: u16 = 0x2;
const ADV_BIG_PCLUSTER_2: u16 = 0x4;
const ADV_INLINE_PCLUSTER: u16 = 0x8;
const ADV_INTERLACED: u16 = 0x10;
const ADV_FRAGMENT: u16 = 0x20;

/// Largest file decompressed into memory.
const MAX_FILE: u64 = 1 << 30;

/// A compression algorithm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Alg {
    /// Stored uncompressed.
    Plain,
    Lz4,
    Lzma,
    Deflate,
    Zstd,
    Other(u8),
}

impl Alg {
    fn from(n: u8) -> Alg {
        match n {
            0 => Alg::Lz4,
            1 => Alg::Lzma,
            2 => Alg::Deflate,
            3 => Alg::Zstd,
            n => Alg::Other(n),
        }
    }

    fn name(self) -> String {
        match self {
            Alg::Plain => "stored".into(),
            Alg::Lz4 => "lz4".into(),
            Alg::Lzma => "lzma".into(),
            Alg::Deflate => "deflate".into(),
            Alg::Zstd => "zstd".into(),
            Alg::Other(n) => format!("algorithm {n}"),
        }
    }
}

/// One extent of a compressed file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ZExt {
    /// First file byte.
    pub(crate) lstart: u64,
    /// File bytes.
    pub(crate) llen: u64,
    /// First block of the physical cluster.
    pub(crate) pblk: u64,
    /// Blocks of the physical cluster.
    pub(crate) pblocks: u64,
    pub(crate) alg: Alg,
}

impl ZExt {
    /// (byte offset, bytes) of the physical cluster.
    pub(crate) fn physical(&self, sb: &Sb) -> (u64, u64) {
        (
            self.pblk.saturating_mul(sb.bs()),
            self.pblocks.saturating_mul(sb.bs()),
        )
    }
}

/// Names of the algorithms used, for notes.
pub(crate) fn algorithms(z: &[ZExt]) -> String {
    let mut v: Vec<String> = Vec::new();
    for x in z {
        let n = x.alg.name();
        if !v.contains(&n) {
            v.push(n);
        }
    }
    if v.is_empty() {
        "empty".into()
    } else {
        v.join(", ")
    }
}

/// One decoded logical cluster.
#[derive(Debug, Clone, Copy)]
struct Lc {
    ty: u8,
    /// HEAD/PLAIN: offset of the extent start in the cluster.
    clusterofs: u32,
    /// HEAD/PLAIN: physical block.
    pblk: u64,
    /// NONHEAD: the raw low field (delta or CBLKCNT | count).
    lo: u32,
}

struct Index<'a> {
    /// The index bytes, from `base` on.
    b: &'a [u8],
    base: u64,
    lbits: u32,
    full: bool,
    big: bool,
    initial4: u64,
    compact2: u64,
}

impl Index<'_> {
    fn at(&self, pos: u64, n: usize) -> &[u8] {
        let o = (pos - self.base) as usize;
        self.b.get(o..o + n).unwrap_or(&[])
    }

    fn decode_bits(&self, pack: u64, bit: u32) -> (u32, u8) {
        let w = self.at(pack + (bit / 8) as u64, 4);
        let v = if w.len() == 4 {
            u32::from_le_bytes([w[0], w[1], w[2], w[3]]) >> (bit & 7)
        } else {
            0
        };
        let lo = v & ((1u32 << self.lbits) - 1);
        (lo, ((v >> self.lbits) & 3) as u8)
    }

    fn get(&self, lcn: u64) -> Result<Lc, String> {
        if self.full {
            let p = self.base + lcn * 8;
            let e = self.at(p, 8);
            if e.len() < 8 {
                return Err("index past its end".into());
            }
            let ty = (le16(e, 0) & 3) as u8;
            return Ok(Lc {
                ty,
                clusterofs: le16(e, 2) as u32,
                pblk: le32(e, 4) as u64,
                lo: le16(e, 4) as u32,
            });
        }
        let (shift, pos) = if lcn < self.initial4 {
            (2u32, self.base + lcn * 4)
        } else if lcn < self.initial4 + self.compact2 {
            (1, self.base + self.initial4 * 4 + (lcn - self.initial4) * 2)
        } else {
            (
                2,
                self.base
                    + self.initial4 * 4
                    + self.compact2 * 2
                    + (lcn - self.initial4 - self.compact2) * 4,
            )
        };
        let vcnt: u64 = if shift == 2 { 2 } else { 16 };
        let packsize = vcnt << shift;
        let encodebits = ((packsize - 4) * 8 / vcnt) as u32;
        let eofs = pos % packsize;
        let pack = pos - eofs;
        let i = (eofs >> shift) as i64;
        let (lo, ty) = self.decode_bits(pack, encodebits * i as u32);
        if ty == NONHEAD {
            let lo = if lo & CBLKCNT != 0 || (i as u64) + 1 != vcnt {
                lo
            } else {
                // The last cluster of a pack stores the distance to the
                // next head; the distance back comes from its neighbour.
                let (plo, pty) = self.decode_bits(pack, encodebits * (i as u32 - 1));
                let d = if pty != NONHEAD {
                    0
                } else if plo & CBLKCNT != 0 {
                    1
                } else {
                    plo
                };
                d + 1
            };
            return Ok(Lc {
                ty,
                clusterofs: 1 << self.lbits,
                pblk: 0,
                lo,
            });
        }
        let mut i = i;
        let nblk: i64 = if !self.big {
            let mut nblk = 1i64;
            while i > 0 {
                i -= 1;
                let (l, t) = self.decode_bits(pack, encodebits * i as u32);
                if t == NONHEAD {
                    i -= l as i64;
                }
                if i >= 0 {
                    nblk += 1;
                }
            }
            nblk
        } else {
            let mut nblk = 0i64;
            while i > 0 {
                i -= 1;
                let (l, t) = self.decode_bits(pack, encodebits * i as u32);
                if t == NONHEAD {
                    if l & CBLKCNT != 0 {
                        i -= 1;
                        nblk += (l & !CBLKCNT) as i64;
                        continue;
                    }
                    if l <= 1 {
                        return Err("corrupt compact index".into());
                    }
                    i -= l as i64 - 2;
                    continue;
                }
                nblk += 1;
            }
            nblk
        };
        let w = self.at(pack + packsize - 4, 4);
        let base = le32(w, 0) as i64;
        Ok(Lc {
            ty,
            clusterofs: lo,
            pblk: (base + nblk).max(0) as u64,
            lo: 0,
        })
    }
}

/// The extents of a compressed inode.
pub(crate) fn extents<R: Read + Seek>(
    img: &mut DiscImage<R>,
    sb: &Sb,
    ino: &Inode,
) -> Result<Vec<ZExt>, String> {
    if ino.size == 0 {
        return Ok(Vec::new());
    }
    let hpos = ino.end().div_ceil(8) * 8;
    let h = img
        .read_meta(hpos, 8)
        .map_err(|e| format!("map header: {e}"))?;
    let advise = le16(&h, 4);
    let algs = h[6];
    let cbits = h[7];
    if cbits & 0x80 != 0 || advise & ADV_FRAGMENT != 0 {
        return Err("stored in the packed (fragments) inode, which is not read".into());
    }
    if advise & ADV_INLINE_PCLUSTER != 0 {
        return Err("tail-packed (ztailpacking) cluster, which is not read".into());
    }
    if advise & ADV_INTERLACED != 0 {
        return Err("interlaced stored clusters, which are not read".into());
    }
    let lbits = sb.blkbits + (cbits & 7) as u32;
    if lbits > 20 {
        return Err(format!("logical cluster size 2^{lbits}"));
    }
    let lcs = 1u64 << lbits;
    let total = ino.size.div_ceil(lcs);
    if total > (MAX_FILE >> 9) {
        return Err(format!("{total} logical clusters"));
    }
    let full = ino.layout == COMPRESSED_FULL;
    debug_assert!(full || ino.layout == COMPRESSED_COMPACT);
    let big1 = advise & ADV_BIG_PCLUSTER_1 != 0;
    let big2 = advise & ADV_BIG_PCLUSTER_2 != 0;
    let (base, len, initial4, compact2) = if full {
        (hpos + 16, total * 8, 0, 0)
    } else {
        if lbits > 14 || (advise & ADV_COMPACTED_2B != 0 && lbits > 12) {
            return Err(format!("compact index with logical clusters of 2^{lbits}"));
        }
        let ebase = hpos + 8;
        let initial4 = (((32 - ebase % 32) / 4) & 7).min(total);
        let compact2 = if advise & ADV_COMPACTED_2B != 0 && initial4 < total {
            (total - initial4) / 16 * 16
        } else {
            0
        };
        let rest = total - initial4 - compact2;
        // Whole packs, rounded up.
        let bytes = initial4.div_ceil(2) * 8 + compact2 * 2 + rest.div_ceil(2) * 8 + 8;
        (ebase, bytes, initial4, compact2)
    };
    let b = img
        .read_meta(base, len)
        .or_else(|_| img.read_meta(base, len.saturating_sub(8)))
        .map_err(|e| format!("cluster index: {e}"))?;
    let idx = Index {
        b: &b,
        base,
        lbits,
        full,
        big: big1 || big2,
        initial4,
        compact2,
    };
    let mut heads: Vec<(u64, Lc)> = Vec::new();
    let mut cblk: Vec<u64> = Vec::new();
    let mut prev_head = false;
    for lcn in 0..total {
        let lc = idx.get(lcn)?;
        match lc.ty {
            NONHEAD => {
                if lcn == 0 {
                    return Err("the first logical cluster is not a head".into());
                }
                if prev_head && lc.lo & CBLKCNT != 0 {
                    if let Some(c) = cblk.last_mut() {
                        *c = (lc.lo & !CBLKCNT) as u64;
                    }
                }
                prev_head = false;
            }
            _ => {
                if lc.clusterofs as u64 >= lcs {
                    return Err(format!("cluster {lcn}: offset {}", lc.clusterofs));
                }
                heads.push((lcn, lc));
                cblk.push(1);
                prev_head = true;
            }
        }
    }
    let mut out = Vec::new();
    for (k, (lcn, lc)) in heads.iter().enumerate() {
        let lstart = lcn * lcs + lc.clusterofs as u64;
        let lend = heads
            .get(k + 1)
            .map_or(ino.size, |(n, l)| n * lcs + l.clusterofs as u64)
            .min(ino.size);
        if k == 0 && lstart != 0 {
            return Err("the first extent does not start at byte 0".into());
        }
        if lend <= lstart {
            continue;
        }
        let alg = match lc.ty {
            PLAIN => Alg::Plain,
            HEAD1 => Alg::from(algs & 0xF),
            HEAD2 => Alg::from(algs >> 4),
            _ => unreachable!(),
        };
        let big = (lc.ty == HEAD1 && big1)
            || (lc.ty == HEAD2 && big2)
            || (lc.ty == PLAIN && (big1 || big2));
        out.push(ZExt {
            lstart,
            llen: lend - lstart,
            pblk: lc.pblk,
            pblocks: if big { cblk[k].max(1) } else { 1 },
            alg,
        });
    }
    Ok(out)
}

fn decompress(x: &ZExt, raw: &[u8], zero_pad: bool) -> Result<Vec<u8>, String> {
    let n = x.llen as usize;
    let input = if zero_pad && x.alg != Alg::Plain {
        let z = raw.iter().position(|&c| c != 0).unwrap_or(raw.len());
        &raw[z..]
    } else {
        raw
    };
    match x.alg {
        Alg::Plain => raw
            .get(..n)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| "stored cluster shorter than its extent".into()),
        Alg::Lz4 => {
            let mut out = vec![0u8; n + 4096];
            let k = lz4_flex::block::decompress_into(input, &mut out)
                .map_err(|e| format!("lz4: {e}"))?;
            if k < n {
                return Err(format!("lz4 gave {k} of {n} bytes"));
            }
            out.truncate(n);
            Ok(out)
        }
        Alg::Lzma => {
            // MicroLZMA: the first byte is the inverted properties byte in
            // place of the range coder's always-zero first byte.
            let Some((&p, rest)) = input.split_first() else {
                return Err("empty lzma cluster".into());
            };
            let mut s = Vec::with_capacity(input.len() + 5);
            s.push(!p);
            s.extend_from_slice(&(8u32 << 20).to_le_bytes());
            s.push(0);
            s.extend_from_slice(rest);
            let mut out = Vec::with_capacity(n);
            let opts = lzma_rs::decompress::Options {
                unpacked_size: lzma_rs::decompress::UnpackedSize::UseProvided(Some(n as u64)),
                memlimit: Some(64 << 20),
                allow_incomplete: false,
            };
            lzma_rs::lzma_decompress_with_options(&mut &s[..], &mut out, &opts)
                .map_err(|e| format!("lzma: {e}"))?;
            if out.len() < n {
                return Err(format!("lzma gave {} of {n} bytes", out.len()));
            }
            out.truncate(n);
            Ok(out)
        }
        Alg::Deflate => {
            let mut out = Vec::with_capacity(n);
            flate2::read::DeflateDecoder::new(input)
                .take(n as u64)
                .read_to_end(&mut out)
                .map_err(|e| format!("deflate: {e}"))?;
            if out.len() < n {
                return Err(format!("deflate gave {} of {n} bytes", out.len()));
            }
            Ok(out)
        }
        a => Err(format!("{} is not supported", a.name())),
    }
}

fn read_impl<R: Read + Seek>(
    img: &mut DiscImage<R>,
    sb: &Sb,
    ino: &Inode,
    lossy: bool,
) -> Result<Vec<u8>, String> {
    if ino.size > MAX_FILE {
        return Err(format!(
            "{} bytes is too large to decompress in memory",
            ino.size
        ));
    }
    let z = extents(img, sb, ino)?;
    let mut out = vec![0u8; ino.size as usize];
    for x in &z {
        let (at, n) = x.physical(sb);
        let res = img
            .read_meta(at, n)
            .map_err(|e| e.to_string())
            .and_then(|raw| decompress(x, &raw, sb.zero_padding()));
        match res {
            Ok(d) => out[x.lstart as usize..(x.lstart + x.llen) as usize].copy_from_slice(&d),
            Err(e) if !lossy => {
                return Err(format!("cluster at file byte {}: {e}", x.lstart));
            }
            Err(_) => {}
        }
    }
    Ok(out)
}

/// A compressed inode's bytes; fails on any unreadable cluster.
pub(crate) fn read_compressed<R: Read + Seek>(
    img: &mut DiscImage<R>,
    sb: &Sb,
    ino: &Inode,
) -> Result<Vec<u8>, String> {
    read_impl(img, sb, ino, false)
}

/// A compressed inode's bytes, unreadable clusters as zeros.
pub(crate) fn read_compressed_lossy<R: Read + Seek>(
    img: &mut DiscImage<R>,
    sb: &Sb,
    ino: &Inode,
) -> Result<Vec<u8>, String> {
    read_impl(img, sb, ino, true)
}
