// SPDX-License-Identifier: GPL-3.0-or-later
//! The drivesalvage ECC format, version 1: header, layout and checksum tables.
//! The normative description is `docs/ECC-FORMAT.md`; this module implements it.
//!
//! Provenance: our own design. The idea of interleaving codewords across
//! "layers" of the medium so that a contiguous scratch costs each codeword at most
//! one or two symbols comes from the public dvdisaster documentation; no
//! dvdisaster code was read.

use crate::crc::crc32c;
use crate::Error;

/// Header magic.
pub const MAGIC: &[u8; 8] = b"DSALVECC";
/// Checksum table block magic.
pub const TABLE_MAGIC: &[u8; 8] = b"DSECCTBL";
/// Format version this code writes and reads.
pub const VERSION: u16 = 1;
/// Bytes of the header structure (the rest of the header block is zero).
pub const HEADER_LEN: usize = 256;
/// Bytes of the trailer of a checksum table block.
pub const TABLE_TRAILER: usize = 32;
/// Smallest and largest block size.
pub const MIN_BLOCK: u32 = 512;
/// Largest block size.
pub const MAX_BLOCK: u32 = 65_536;
/// Largest protected image: 2^50 bytes (1 PiB). Larger values in a header are
/// treated as damage.
pub const MAX_DATA_BYTES: u64 = 1 << 50;
/// The only checksum algorithm of version 1: CRC-32C.
pub const CHECKSUM_CRC32C: u8 = 1;

/// Where the ECC area lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    /// A separate file.
    Sidecar,
    /// Appended to the image after its data.
    Augmented,
}

/// The numbers that define the code and the layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Params {
    /// Bytes per block (one RS symbol per byte position of a block).
    pub block_size: u32,
    /// Data layers (`k`, data symbols per codeword).
    pub data_layers: u16,
    /// Parity layers (`m`, the number of roots).
    pub parity_layers: u16,
    /// Blocks per layer (`L`, the number of rows).
    pub layer_blocks: u64,
    /// Data blocks (`D`).
    pub data_blocks: u64,
    /// Exact size of the protected data in bytes.
    pub data_bytes: u64,
}

impl Params {
    /// Choose the layout for `data_bytes` bytes in blocks of `block_size`, with
    /// `roots` parity layers.
    pub fn choose(data_bytes: u64, block_size: u32, roots: u16) -> Result<Params, Error> {
        if !(MIN_BLOCK..=MAX_BLOCK).contains(&block_size) || !block_size.is_multiple_of(16) {
            return Err(Error::Invalid(format!(
                "block size {block_size} must be a multiple of 16 from {MIN_BLOCK} to {MAX_BLOCK}"
            )));
        }
        if !(1..=254).contains(&roots) {
            return Err(Error::Invalid(format!(
                "{roots} parity layers: must be 1 to 254"
            )));
        }
        if data_bytes == 0 {
            return Err(Error::Invalid("the image is empty".into()));
        }
        if data_bytes > MAX_DATA_BYTES {
            return Err(Error::Invalid("the image is larger than 1 PiB".into()));
        }
        let b = u64::from(block_size);
        let d = data_bytes.div_ceil(b);
        let kmax = 255 - u64::from(roots);
        let l = d.div_ceil(kmax);
        let k = d.div_ceil(l);
        let p = Params {
            block_size,
            data_layers: k as u16,
            parity_layers: roots,
            layer_blocks: l,
            data_blocks: d,
            data_bytes,
        };
        p.validate()?;
        Ok(p)
    }

    /// Check the internal consistency of the numbers (used on every header read).
    pub fn validate(&self) -> Result<(), Error> {
        let bad = |what: &str| Err(Error::Corrupt(format!("inconsistent header: {what}")));
        let b = u64::from(self.block_size);
        let (k, m) = (u64::from(self.data_layers), u64::from(self.parity_layers));
        if !(MIN_BLOCK..=MAX_BLOCK).contains(&self.block_size)
            || !self.block_size.is_multiple_of(16)
        {
            return bad("block size");
        }
        if k == 0 || m == 0 || k + m > 255 {
            return bad("layer counts");
        }
        if self.data_bytes == 0 || self.data_bytes > MAX_DATA_BYTES {
            return bad("data size");
        }
        if self.data_blocks != self.data_bytes.div_ceil(b) {
            return bad("data blocks");
        }
        if self.layer_blocks == 0 || self.layer_blocks > self.data_blocks {
            return bad("layer size");
        }
        // k is the least number of layers that holds the data.
        if self.data_blocks.div_ceil(self.layer_blocks) != k {
            return bad("data layers");
        }
        Ok(())
    }

    /// Codeword length.
    pub fn n(&self) -> usize {
        usize::from(self.data_layers) + usize::from(self.parity_layers)
    }

    /// Block size as `usize`.
    pub fn b(&self) -> usize {
        self.block_size as usize
    }

    /// Parity blocks (`m * L`).
    pub fn parity_blocks(&self) -> u64 {
        u64::from(self.parity_layers) * self.layer_blocks
    }

    /// Redundancy as a fraction of the data (`m / k`).
    pub fn redundancy(&self) -> f64 {
        f64::from(self.parity_layers) / f64::from(self.data_layers)
    }

    /// Checksum entries per table block.
    pub fn entries_per_table_block(&self) -> u64 {
        ((self.block_size as usize - TABLE_TRAILER) / 4) as u64
    }

    /// Checksum entries: one per data block, then one per parity block.
    pub fn table_entries(&self) -> u64 {
        self.data_blocks + self.parity_blocks()
    }

    /// Blocks of one copy of the checksum table.
    pub fn table_blocks(&self) -> u64 {
        self.table_entries()
            .div_ceil(self.entries_per_table_block())
    }

    /// The layout of the ECC area.
    pub fn layout(&self) -> Layout {
        let t = self.table_blocks();
        let p = self.parity_blocks();
        Layout {
            table_a: 1,
            parity: 1 + t,
            table_b: 1 + t + p,
            last_header: 1 + 2 * t + p,
            total: 2 + 2 * t + p,
            table_blocks: t,
        }
    }

    /// Row and data layer of data block `i`.
    pub fn data_pos(&self, i: u64) -> (u64, usize) {
        (i % self.layer_blocks, (i / self.layer_blocks) as usize)
    }

    /// Data block at `(row, layer)`, or `None` for a padding position.
    pub fn data_block(&self, row: u64, layer: usize) -> Option<u64> {
        let i = layer as u64 * self.layer_blocks + row;
        (i < self.data_blocks).then_some(i)
    }

    /// Index of the ECC-area block that holds parity layer `p` of `row`.
    pub fn parity_area_block(&self, row: u64, p: usize) -> u64 {
        self.layout().parity + p as u64 * self.layer_blocks + row
    }

    /// Bytes of the last data block that belong to the data.
    pub fn last_block_bytes(&self) -> u64 {
        self.data_bytes - (self.data_blocks - 1) * u64::from(self.block_size)
    }
}

/// Block offsets inside the ECC area (in blocks from its start).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Layout {
    /// First block of checksum table copy A.
    pub table_a: u64,
    /// First parity block.
    pub parity: u64,
    /// First block of checksum table copy B.
    pub table_b: u64,
    /// The second header copy.
    pub last_header: u64,
    /// Blocks in the area.
    pub total: u64,
    /// Blocks per table copy.
    pub table_blocks: u64,
}

/// A decoded header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// Sidecar or augmented.
    pub kind: Kind,
    /// Code and layout.
    pub params: Params,
    /// Ties the checksum table blocks to this header.
    pub set_id: u64,
    /// Augmented: block index of the area in the image (normally `data_blocks`).
    /// Sidecar: 0.
    pub area_start: u64,
    /// Image digest: SHA-256 over the SHA-256 digests of consecutive 16 MiB
    /// chunks of the data (see `digest`).
    pub digest: [u8; 32],
    /// Creation time, seconds since 1970 (informational).
    pub created_unix: u64,
    /// Creating tool (informational, at most 32 bytes of UTF-8).
    pub creator: String,
}

fn put_u16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}
fn put_u32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}
fn put_u64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}
fn get_u16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}
fn get_u32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}
fn get_u64(b: &[u8], at: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(a)
}

impl Header {
    /// Encode as one block of `params.block_size` bytes.
    pub fn encode(&self) -> Vec<u8> {
        let p = &self.params;
        let mut b = vec![0u8; p.b()];
        b[0..8].copy_from_slice(MAGIC);
        put_u16(&mut b, 8, VERSION);
        b[10] = match self.kind {
            Kind::Sidecar => 1,
            Kind::Augmented => 2,
        };
        b[11] = 0;
        put_u32(&mut b, 12, HEADER_LEN as u32);
        put_u32(&mut b, 16, p.block_size);
        put_u16(&mut b, 20, p.data_layers);
        put_u16(&mut b, 22, p.parity_layers);
        put_u64(&mut b, 24, p.layer_blocks);
        put_u64(&mut b, 32, p.data_blocks);
        put_u64(&mut b, 40, p.data_bytes);
        put_u32(&mut b, 48, p.entries_per_table_block() as u32);
        put_u32(&mut b, 52, p.table_blocks() as u32);
        put_u16(&mut b, 56, crate::gf::POLY);
        b[58] = crate::rs::FCR as u8;
        b[59] = crate::rs::PRIM as u8;
        b[60] = CHECKSUM_CRC32C;
        put_u64(&mut b, 64, self.set_id);
        put_u64(&mut b, 72, self.area_start);
        put_u64(&mut b, 80, p.layout().total);
        b[88..120].copy_from_slice(&self.digest);
        put_u64(&mut b, 120, self.created_unix);
        let c = self.creator.as_bytes();
        let n = c.len().min(32);
        b[128..128 + n].copy_from_slice(&c[..n]);
        let crc = crc32c(&b[..252]);
        put_u32(&mut b, 252, crc);
        b
    }

    /// Decode and check a header from the first bytes of a block. Any
    /// inconsistency is an error; nothing is trusted before the CRC matches.
    pub fn decode(b: &[u8]) -> Result<Header, Error> {
        if b.len() < HEADER_LEN {
            return Err(Error::Corrupt("header block too short".into()));
        }
        if &b[0..8] != MAGIC {
            return Err(Error::Corrupt("no drivesalvage ECC header (magic)".into()));
        }
        if crc32c(&b[..252]) != get_u32(b, 252) {
            return Err(Error::Corrupt("header checksum mismatch".into()));
        }
        let version = get_u16(b, 8);
        if version != VERSION {
            return Err(Error::Unsupported(format!(
                "ECC format version {version} (this tool reads version {VERSION})"
            )));
        }
        let kind = match b[10] {
            1 => Kind::Sidecar,
            2 => Kind::Augmented,
            x => return Err(Error::Corrupt(format!("unknown ECC kind {x}"))),
        };
        if get_u32(b, 12) as usize != HEADER_LEN {
            return Err(Error::Corrupt("header length".into()));
        }
        if get_u16(b, 56) != crate::gf::POLY
            || usize::from(b[58]) != crate::rs::FCR
            || usize::from(b[59]) != crate::rs::PRIM
        {
            return Err(Error::Unsupported("Reed-Solomon parameters".into()));
        }
        if b[60] != CHECKSUM_CRC32C {
            return Err(Error::Unsupported(format!("checksum algorithm {}", b[60])));
        }
        let params = Params {
            block_size: get_u32(b, 16),
            data_layers: get_u16(b, 20),
            parity_layers: get_u16(b, 22),
            layer_blocks: get_u64(b, 24),
            data_blocks: get_u64(b, 32),
            data_bytes: get_u64(b, 40),
        };
        params.validate()?;
        if u64::from(get_u32(b, 48)) != params.entries_per_table_block()
            || u64::from(get_u32(b, 52)) != params.table_blocks()
            || get_u64(b, 80) != params.layout().total
        {
            return Err(Error::Corrupt("inconsistent header: table layout".into()));
        }
        let area_start = get_u64(b, 72);
        match kind {
            Kind::Sidecar if area_start != 0 => {
                return Err(Error::Corrupt("inconsistent header: area start".into()))
            }
            Kind::Augmented
                if area_start < params.data_blocks || area_start > params.data_blocks + 1024 =>
            {
                return Err(Error::Corrupt("inconsistent header: area start".into()))
            }
            _ => {}
        }
        let mut digest = [0u8; 32];
        digest.copy_from_slice(&b[88..120]);
        let cr = &b[128..160];
        let end = cr.iter().position(|&c| c == 0).unwrap_or(32);
        Ok(Header {
            kind,
            params,
            set_id: get_u64(b, 64),
            area_start,
            digest,
            created_unix: get_u64(b, 120),
            creator: String::from_utf8_lossy(&cr[..end]).into_owned(),
        })
    }
}

/// Encode checksum table block `index` of copy `copy` (0 = A, 1 = B), holding
/// `entries` (at most `entries_per_table_block`; the rest is zero).
pub fn encode_table_block(
    p: &Params,
    set_id: u64,
    index: u64,
    copy: u8,
    entries: &[u32],
) -> Vec<u8> {
    let mut b = vec![0u8; p.b()];
    debug_assert!(entries.len() as u64 <= p.entries_per_table_block());
    for (i, e) in entries.iter().enumerate() {
        put_u32(&mut b, i * 4, *e);
    }
    let t = p.b() - TABLE_TRAILER;
    b[t..t + 8].copy_from_slice(TABLE_MAGIC);
    put_u64(&mut b, t + 8, set_id);
    put_u64(&mut b, t + 16, index);
    b[t + 24] = copy;
    let crc = crc32c(&b[..p.b() - 4]);
    put_u32(&mut b, p.b() - 4, crc);
    b
}

/// Check a table block and return its entries (all `entries_per_table_block`).
pub fn decode_table_block(p: &Params, set_id: u64, index: u64, b: &[u8]) -> Option<Vec<u32>> {
    if b.len() != p.b() {
        return None;
    }
    let t = p.b() - TABLE_TRAILER;
    if &b[t..t + 8] != TABLE_MAGIC
        || get_u64(b, t + 8) != set_id
        || get_u64(b, t + 16) != index
        || crc32c(&b[..p.b() - 4]) != get_u32(b, p.b() - 4)
    {
        return None;
    }
    Some((0..t / 4).map(|i| get_u32(b, i * 4)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(kind: Kind) -> Header {
        let params = Params::choose(10_000_000, 2048, 32).unwrap();
        Header {
            kind,
            params,
            set_id: 0x1122_3344_5566_7788,
            area_start: if kind == Kind::Augmented {
                params.data_blocks
            } else {
                0
            },
            digest: [7; 32],
            created_unix: 1_766_000_000,
            creator: "drivesalvage test".into(),
        }
    }

    #[test]
    fn choose_layout() {
        let p = Params::choose(10_000_000, 2048, 32).unwrap();
        assert_eq!(p.data_blocks, 4883);
        assert_eq!(p.layer_blocks, 22); // ceil(4883 / 223)
        assert_eq!(p.data_layers, 222); // ceil(4883 / 22)
        assert_eq!(p.last_block_bytes(), 10_000_000 - 4882 * 2048);
        // Tiny inputs: one row.
        let t = Params::choose(100, 2048, 8).unwrap();
        assert_eq!((t.data_blocks, t.layer_blocks, t.data_layers), (1, 1, 1));
        assert!(Params::choose(0, 2048, 8).is_err());
        assert!(Params::choose(100, 2001, 8).is_err());
        assert!(Params::choose(100, 256, 8).is_err());
        assert!(Params::choose(100, 2048, 0).is_err());
        assert!(Params::choose(100, 2048, 255).is_err());
        // Data blocks map to rows and layers and back.
        for i in [0, 1, 21, 22, 4882] {
            let (r, l) = p.data_pos(i);
            assert_eq!(p.data_block(r, l), Some(i));
        }
        assert_eq!(p.data_block(21, 221), None);
    }

    #[test]
    fn header_round_trip_and_damage() {
        for kind in [Kind::Sidecar, Kind::Augmented] {
            let h = header(kind);
            let b = h.encode();
            assert_eq!(Header::decode(&b).unwrap(), h);
            // Every single bit flip in the header structure is caught.
            for bit in 0..HEADER_LEN * 8 {
                let mut c = b.clone();
                c[bit / 8] ^= 1 << (bit % 8);
                assert!(Header::decode(&c).is_err(), "bit {bit}");
            }
            assert!(Header::decode(&b[..100]).is_err());
        }
    }

    #[test]
    fn hostile_headers_with_valid_crc() {
        let good = header(Kind::Sidecar).encode();
        let reseal = |mut c: Vec<u8>| {
            let crc = crc32c(&c[..252]);
            put_u32(&mut c, 252, crc);
            c
        };
        let mut seed = 5u64;
        for _ in 0..20_000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let mut c = good.clone();
            let at = 8 + (seed as usize % 80);
            c[at] = (seed >> 32) as u8;
            let c = reseal(c);
            if let Ok(h) = Header::decode(&c) {
                // Whatever is accepted is internally consistent.
                h.params.validate().unwrap();
                assert!(h.params.layout().total < 1 << 45);
            }
        }
        let mut v = good.clone();
        put_u16(&mut v, 8, 2);
        assert!(matches!(
            Header::decode(&reseal(v)),
            Err(Error::Unsupported(_))
        ));
    }

    #[test]
    fn table_blocks() {
        let p = Params::choose(10_000_000, 2048, 32).unwrap();
        let e: Vec<u32> = (0..p.entries_per_table_block() as u32).collect();
        let b = encode_table_block(&p, 9, 3, 1, &e);
        assert_eq!(decode_table_block(&p, 9, 3, &b).unwrap(), e);
        assert!(decode_table_block(&p, 8, 3, &b).is_none());
        assert!(decode_table_block(&p, 9, 4, &b).is_none());
        let mut c = b.clone();
        c[10] ^= 4;
        assert!(decode_table_block(&p, 9, 3, &c).is_none());
    }
}
