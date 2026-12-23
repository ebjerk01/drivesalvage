// SPDX-License-Identifier: GPL-3.0-or-later
//! Block pointers (`blkptr_t`, 128 bytes) and data virtual addresses.
//!
//! Provenance: the "ZFS On-Disk Specification" (2006) section 2.3: three
//! DVAs of two 64-bit words each (vdev id in the high 32 bits of word 0, the
//! allocated size in 512-byte sectors in its low 24 bits, the gang bit and
//! the offset in 512-byte sectors in word 1; physical position = offset +
//! 4 MiB of labels and boot block), the properties word (logical and
//! physical size in sectors minus one, compression, checksum, type, level,
//! byte order), birth txg, fill count and the four checksum words. The
//! embedded-data form (payload inside the pointer, sizes in bytes, the
//! checksum byte reused as embedded type) and the encryption and dedup
//! bits were established by observation: `zdb -dddddd` prints `EMBEDDED`,
//! sizes, `encrypted` and `dedup` for pointers of our own pools, and our
//! decoding of the same pointers was compared with it.

use serde::Serialize;

/// Bytes before the allocatable space of every leaf vdev (labels 0 and 1
/// and the boot block).
pub const LABEL_START: u64 = 4 << 20;

/// A data virtual address.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize)]
pub struct Dva {
    /// Top-level vdev number.
    pub vdev: u32,
    /// Gang bit: the address holds a gang header.
    pub gang: bool,
    /// Allocated bytes (with parity and padding).
    pub asize: u64,
    /// Byte offset within the top-level vdev's allocatable space.
    pub offset: u64,
}

impl Dva {
    /// Decode from its two words.
    pub fn from_words(w0: u64, w1: u64) -> Dva {
        Dva {
            vdev: (w0 >> 32) as u32,
            asize: (w0 & 0xff_ffff) << 9,
            gang: w1 >> 63 != 0,
            offset: (w1 & !(1 << 63)) << 9,
        }
    }
    /// Whether the address is unused.
    pub fn is_empty(&self) -> bool {
        self.vdev == 0 && self.asize == 0 && self.offset == 0 && !self.gang
    }
}

impl std::fmt::Display for Dva {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "<{}:{:x}:{:x}{}>",
            self.vdev,
            self.offset,
            self.asize,
            if self.gang { "G" } else { "" }
        )
    }
}

/// A decoded block pointer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlkPtr {
    /// The three copies (unused ones empty).
    pub dva: [Dva; 3],
    /// Logical (uncompressed) size in bytes.
    pub lsize: u64,
    /// Physical (compressed) size in bytes.
    pub psize: u64,
    /// Compression function.
    pub comp: u8,
    /// Checksum function (for embedded pointers: the embedded data type).
    pub cksum: u8,
    /// DMU object type of the block.
    pub typ: u8,
    /// Indirection level (0 = data).
    pub level: u8,
    /// The data is inside the pointer.
    pub embedded: bool,
    /// Deduplicated.
    pub dedup: bool,
    /// Encrypted or authenticated.
    pub encrypted: bool,
    /// Byte order of the block: true little-endian.
    pub le: bool,
    /// Logical birth txg.
    pub birth: u64,
    /// Physical birth txg (0: same as `birth`).
    pub phys_birth: u64,
    /// Fill count (blocks below, or dnodes in a dnode block).
    pub fill: u64,
    /// The checksum words.
    pub checksum: [u64; 4],
    /// The payload of an embedded pointer.
    #[serde(skip)]
    pub payload: Vec<u8>,
}

/// Size of a block pointer.
pub const BP_SIZE: usize = 128;

fn word(b: &[u8], i: usize, le: bool) -> u64 {
    let s: [u8; 8] = b
        .get(i * 8..i * 8 + 8)
        .and_then(|s| s.try_into().ok())
        .unwrap_or([0; 8]);
    if le {
        u64::from_le_bytes(s)
    } else {
        u64::from_be_bytes(s)
    }
}

impl BlkPtr {
    /// Decode 128 bytes stored in byte order `le` (that of the block or
    /// uberblock holding the pointer).
    pub fn parse(b: &[u8], le: bool) -> BlkPtr {
        let w = |i| word(b, i, le);
        let prop = w(6);
        let embedded = prop >> 39 & 1 != 0;
        let mut bp = BlkPtr {
            dva: [Dva::default(); 3],
            lsize: 0,
            psize: 0,
            comp: (prop >> 32 & 0x7f) as u8,
            cksum: (prop >> 40 & 0xff) as u8,
            typ: (prop >> 48 & 0xff) as u8,
            level: (prop >> 56 & 0x1f) as u8,
            embedded,
            dedup: prop >> 62 & 1 != 0,
            encrypted: prop >> 61 & 1 != 0,
            le: prop >> 63 != 0,
            birth: w(10),
            phys_birth: 0,
            fill: 0,
            checksum: [0; 4],
            payload: Vec::new(),
        };
        if embedded {
            bp.lsize = (prop & 0x1ff_ffff) + 1;
            bp.psize = (prop >> 25 & 0x7f) + 1;
            // Payload: words 0-5, 7-9 and 11-15 in stored byte order.
            let mut p = Vec::with_capacity(112);
            for i in (0..6).chain(7..10).chain(11..16) {
                if let Some(s) = b.get(i * 8..i * 8 + 8) {
                    p.extend_from_slice(s);
                }
            }
            if !le {
                // Stored as words of the writer's order: the payload bytes
                // are the words' memory images on that machine.
                let mut q = Vec::with_capacity(p.len());
                for c in p.as_chunks::<8>().0 {
                    q.extend(c.iter().rev());
                }
                p = q;
            }
            p.truncate(bp.psize as usize);
            bp.payload = p;
        } else {
            bp.lsize = ((prop & 0xffff) + 1) << 9;
            bp.psize = ((prop >> 16 & 0xffff) + 1) << 9;
            for (i, d) in bp.dva.iter_mut().enumerate() {
                *d = Dva::from_words(w(i * 2), w(i * 2 + 1));
            }
            bp.phys_birth = w(9);
            bp.fill = w(11);
            bp.checksum = [w(12), w(13), w(14), w(15)];
        }
        bp
    }

    /// A hole: no data (reads as zeros).
    pub fn is_hole(&self) -> bool {
        !self.embedded && self.dva[0].is_empty()
    }

    /// The copies in use.
    pub fn dvas(&self) -> impl Iterator<Item = &Dva> {
        self.dva.iter().filter(|d| !d.is_empty())
    }

    /// One-line description in the style of `zdb`.
    pub fn describe(&self) -> String {
        if self.embedded {
            return format!(
                "EMBEDDED et={} {} size={:x}L/{:x}P birth={}",
                self.cksum,
                crate::compress::name(self.comp),
                self.lsize,
                self.psize,
                self.birth
            );
        }
        if self.is_hole() {
            return format!("HOLE size={:x}L birth={}", self.lsize, self.birth);
        }
        let d: Vec<String> = self.dvas().map(|d| d.to_string()).collect();
        format!(
            "{} L{} type={} {} {} size={:x}L/{:x}P birth={} fill={}{}",
            d.join(" "),
            self.level,
            self.typ,
            crate::checksum::name(self.cksum),
            crate::compress::name(self.comp),
            self.lsize,
            self.psize,
            self.birth,
            self.fill,
            if self.encrypted { " encrypted" } else { "" }
        )
    }
}

/// Encode a regular pointer (little-endian; test fixtures).
#[allow(clippy::too_many_arguments)]
pub fn encode(
    dva: &[Dva],
    lsize: u64,
    psize: u64,
    comp: u8,
    cksum: u8,
    typ: u8,
    level: u8,
    birth: u64,
    fill: u64,
    checksum: [u64; 4],
) -> [u8; 128] {
    let mut w = [0u64; 16];
    for (i, d) in dva.iter().take(3).enumerate() {
        w[i * 2] = u64::from(d.vdev) << 32 | (d.asize >> 9 & 0xff_ffff);
        w[i * 2 + 1] = (d.offset >> 9) | u64::from(d.gang) << 63;
    }
    w[6] = ((lsize >> 9) - 1)
        | ((psize >> 9) - 1) << 16
        | u64::from(comp) << 32
        | u64::from(cksum) << 40
        | u64::from(typ) << 48
        | u64::from(level) << 56
        | 1 << 63;
    w[10] = birth;
    w[11] = fill;
    w[12..16].copy_from_slice(&checksum);
    let mut out = [0u8; 128];
    for (i, x) in w.iter().enumerate() {
        out[i * 8..i * 8 + 8].copy_from_slice(&x.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let d = Dva {
            vdev: 1,
            gang: false,
            asize: 0x1000,
            offset: 0x2_0000,
        };
        let b = encode(&[d], 0x4000, 0x1000, 15, 7, 10, 0, 42, 32, [1, 2, 3, 4]);
        let p = BlkPtr::parse(&b, true);
        assert_eq!(p.dva[0], d);
        assert!(p.dva[1].is_empty());
        assert_eq!(
            (p.lsize, p.psize, p.comp, p.cksum, p.typ, p.level),
            (0x4000, 0x1000, 15, 7, 10, 0)
        );
        assert_eq!((p.birth, p.fill, p.checksum), (42, 32, [1, 2, 3, 4]));
        assert!(p.le && !p.embedded && !p.is_hole());
        assert!(BlkPtr::parse(&[0u8; 128], true).is_hole());
        assert!(p.describe().contains("<1:20000:1000>"));
    }

    #[test]
    fn embedded_payload() {
        let mut b = [0u8; 128];
        for (i, x) in b.iter_mut().enumerate() {
            *x = i as u8;
        }
        let prop: u64 = (99 - 1) | (20 - 1) << 25 | 1 << 39 | 2 << 32 | 1 << 63;
        b[48..56].copy_from_slice(&prop.to_le_bytes());
        let p = BlkPtr::parse(&b, true);
        assert!(p.embedded && !p.is_hole());
        assert_eq!((p.lsize, p.psize), (99, 20));
        assert_eq!(p.payload, (0..20).collect::<Vec<u8>>());
    }
}
