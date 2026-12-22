// SPDX-License-Identifier: GPL-3.0-or-later
//! UDF partitions: turning (partition reference, logical block) into disc bytes.
//!
//! # Provenance
//!
//! Written from ECMA-167 3rd edition and OSTA UDF 2.60:
//! - ECMA-167 3/10.5 partition descriptor (starting location and length in
//!   sectors), 3/10.7 partition maps, 4/7.1 logical block addressing (lb_addr);
//! - UDF 2.2.8 / 2.2.9 / 2.2.10 Type 2 maps: virtual (VAT), sparable, metadata;
//! - UDF 2.2.12 sparing table (original logical block -> mapped physical sector,
//!   per packet);
//! - UDF 2.2.13 metadata file and metadata mirror file: a metadata partition's
//!   logical block N is byte N * block size of the metadata file, and with the
//!   duplicate flag the mirror file holds the same content.
//!
//! No UDF implementation's source code was read.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::{Read, Seek};

use crate::image::{DiscImage, ReadError, SECTOR};

/// Most blocks mapped one by one (sparable and virtual partitions).
const MAX_BLOCKWISE: u64 = 1 << 22;

/// A piece of a file: `len` bytes at file offset `file_off`, stored at disc byte
/// `abs` (`None`: not recorded).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Run {
    pub file_off: u64,
    pub abs: Option<u64>,
    pub len: u64,
}

/// How a partition map translates addresses.
#[derive(Debug, Clone)]
pub(crate) enum Kind {
    /// Type 1: logical block N is at partition start + N.
    Physical,
    /// Sparable (UDF 2.2.9): packets listed in the sparing table are moved.
    Sparable {
        packet: u32,
        table: BTreeMap<u32, u32>,
    },
    /// Virtual (UDF 2.2.8): the VAT gives each block's physical block.
    Virtual { vat: Vec<u32> },
    /// Metadata (UDF 2.2.10): blocks are bytes of the metadata file.
    Metadata {
        main: Option<Vec<Run>>,
        mirror: Option<Vec<Run>>,
    },
    /// Cannot be used, and why.
    Unusable(String),
}

/// One partition map, resolved.
#[derive(Debug, Clone)]
pub(crate) struct Map {
    pub kind: Kind,
    /// Partition number (of the partition descriptor it refers to).
    pub number: u16,
    /// First sector of the underlying physical partition.
    pub start: u64,
    /// Length of the underlying physical partition in sectors.
    pub length: u64,
}

/// Why a partition read failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReadFail {
    /// The address cannot be translated.
    Map(String),
    /// A sector could not be read.
    Read { sector: u64, err: ReadError },
}

impl std::fmt::Display for ReadFail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadFail::Map(m) => f.write_str(m),
            ReadFail::Read { sector, err } => write!(f, "sector {sector} {err}"),
        }
    }
}

/// The logical volume's partition maps.
#[derive(Debug, Clone)]
pub(crate) struct Partitions {
    pub maps: Vec<Map>,
    /// Logical block size.
    pub bs: u64,
    /// Metadata blocks that were read from the mirror because the main copy was bad.
    pub mirror_reads: Cell<u64>,
}

fn push_run(out: &mut Vec<(u64, u64)>, abs: u64, len: u64) {
    match out.last_mut() {
        Some((a, l)) if *a + *l == abs => *l += len,
        _ => out.push((abs, len)),
    }
}

/// Map `[off, off + len)` of a file through its runs.
fn through_runs(runs: &[Run], off: u64, len: u64, what: &str) -> Result<Vec<(u64, u64)>, String> {
    let mut out = Vec::new();
    let mut pos = off;
    let end = off.saturating_add(len);
    while pos < end {
        let i = runs.partition_point(|r| r.file_off + r.len <= pos);
        let r = runs
            .get(i)
            .filter(|r| r.file_off <= pos)
            .ok_or_else(|| format!("byte {pos} lies outside the {what}"))?;
        let abs = r
            .abs
            .ok_or_else(|| format!("byte {pos} of the {what} is not recorded"))?;
        let n = (r.file_off + r.len - pos).min(end - pos);
        push_run(&mut out, abs + (pos - r.file_off), n);
        pos += n;
    }
    Ok(out)
}

impl Partitions {
    pub fn new(maps: Vec<Map>, bs: u64) -> Self {
        Partitions {
            maps,
            bs,
            mirror_reads: Cell::new(0),
        }
    }

    fn map(&self, pref: u16) -> Result<&Map, String> {
        self.maps
            .get(usize::from(pref))
            .ok_or_else(|| format!("partition reference {pref} does not exist"))
    }

    /// Disc byte runs holding `len` bytes from logical block `lbn` of partition
    /// reference `pref`.
    pub fn locate(&self, pref: u16, lbn: u32, len: u64) -> Result<Vec<(u64, u64)>, String> {
        let m = self.map(pref)?;
        let bs = self.bs;
        let off = u64::from(lbn) * bs;
        let phys_end = m.length.saturating_mul(SECTOR);
        let base = m.start.saturating_mul(SECTOR);
        let in_partition = |o: u64, l: u64| -> Result<u64, String> {
            if o.saturating_add(l) > phys_end {
                Err(format!(
                    "block {} of partition {} lies past its end ({} sectors)",
                    o / bs,
                    m.number,
                    m.length
                ))
            } else {
                Ok(base + o)
            }
        };
        match &m.kind {
            Kind::Physical => Ok(vec![(in_partition(off, len)?, len)]),
            Kind::Unusable(why) => Err(why.clone()),
            Kind::Metadata { main, .. } => match main {
                Some(runs) => through_runs(runs, off, len, "metadata file"),
                None => Err("the metadata file is unreadable".into()),
            },
            Kind::Sparable { .. } | Kind::Virtual { .. } => {
                let blocks = len.div_ceil(bs).max(1);
                if blocks > MAX_BLOCKWISE {
                    return Err(format!("extent of {blocks} blocks is too large to map"));
                }
                let mut out = Vec::new();
                let mut left = len;
                for i in 0..blocks {
                    let b = u64::from(lbn) + i;
                    let n = left.min(bs);
                    let abs = match &m.kind {
                        Kind::Sparable { packet, table } => {
                            let p = u64::from((*packet).max(1));
                            let first = b - b % p;
                            match u32::try_from(first).ok().and_then(|f| table.get(&f)) {
                                Some(&mapped) => u64::from(mapped) * SECTOR + (b - first) * bs,
                                None => in_partition(b * bs, n)?,
                            }
                        }
                        Kind::Virtual { vat } => {
                            let p = usize::try_from(b)
                                .ok()
                                .and_then(|i| vat.get(i))
                                .copied()
                                .filter(|&p| p != u32::MAX)
                                .ok_or_else(|| {
                                    format!("virtual block {b} is not mapped by the VAT")
                                })?;
                            in_partition(u64::from(p) * bs, n)?
                        }
                        _ => unreachable!("checked above"),
                    };
                    push_run(&mut out, abs, n);
                    left -= n;
                }
                Ok(out)
            }
        }
    }

    /// Where the metadata mirror holds the byte the main metadata file holds at
    /// disc position `abs`.
    pub fn alternate(&self, abs: u64) -> Option<u64> {
        for m in &self.maps {
            if let Kind::Metadata {
                main: Some(main),
                mirror: Some(mirror),
            } = &m.kind
            {
                if let Some(r) = main
                    .iter()
                    .find(|r| r.abs.is_some_and(|a| a <= abs && abs < a + r.len))
                {
                    let off = r.file_off + (abs - r.abs?);
                    if let Ok(v) = through_runs(mirror, off, 1, "metadata mirror file") {
                        return v.first().map(|x| x.0);
                    }
                }
            }
        }
        None
    }

    /// Read `len` bytes at a disc position, a sector at a time where needed, using
    /// the metadata mirror for sectors the main copy lacks. Returns the data and
    /// the position its first byte was actually read from.
    pub fn read_abs<R: Read + Seek>(
        &self,
        img: &mut DiscImage<R>,
        abs: u64,
        len: u64,
    ) -> Result<(Vec<u8>, u64), ReadFail> {
        match img.read_meta(abs, len) {
            Ok(b) => return Ok((b, abs)),
            Err(ReadError::Bad(_)) => {}
            Err(err) => {
                return Err(ReadFail::Read {
                    sector: abs / SECTOR,
                    err,
                })
            }
        }
        let mut out = Vec::with_capacity(len as usize);
        let mut first_used = abs;
        let mut pos = abs;
        let end = abs + len;
        while pos < end {
            let n = (SECTOR - pos % SECTOR).min(end - pos);
            match img.read_meta(pos, n) {
                Ok(b) => out.extend_from_slice(&b),
                Err(err) => {
                    let alt = self
                        .alternate(pos)
                        .and_then(|a| img.read_meta(a, n).ok().map(|b| (a, b)));
                    match alt {
                        Some((a, b)) => {
                            self.mirror_reads.set(self.mirror_reads.get() + 1);
                            if pos == abs {
                                first_used = a;
                            }
                            out.extend_from_slice(&b);
                        }
                        None => {
                            return Err(ReadFail::Read {
                                sector: pos / SECTOR,
                                err,
                            })
                        }
                    }
                }
            }
            pos += n;
        }
        Ok((out, first_used))
    }

    /// Read `len` bytes at logical block `lbn` of partition reference `pref`.
    pub fn read<R: Read + Seek>(
        &self,
        img: &mut DiscImage<R>,
        pref: u16,
        lbn: u32,
        len: u64,
    ) -> Result<(Vec<u8>, u64), ReadFail> {
        if len > crate::image::MAX_METADATA_READ {
            return Err(ReadFail::Map(format!(
                "refusing a {len}-byte metadata read"
            )));
        }
        let runs = self.locate(pref, lbn, len).map_err(ReadFail::Map)?;
        let mut out = Vec::with_capacity(len as usize);
        let mut first = None;
        for (abs, n) in runs {
            let (b, used) = self.read_abs(img, abs, n)?;
            first.get_or_insert(used);
            out.extend_from_slice(&b);
        }
        Ok((out, first.unwrap_or(0)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::BadRanges;
    use std::io::Cursor;

    fn parts(kind: Kind) -> Partitions {
        Partitions::new(
            vec![
                Map {
                    kind: Kind::Physical,
                    number: 0,
                    start: 100,
                    length: 50,
                },
                Map {
                    kind,
                    number: 0,
                    start: 100,
                    length: 50,
                },
            ],
            SECTOR,
        )
    }

    #[test]
    fn physical_and_bounds() {
        let p = parts(Kind::Unusable("nope".into()));
        assert_eq!(p.locate(0, 2, 4096).unwrap(), vec![(102 * SECTOR, 4096)]);
        assert!(p.locate(0, 49, 4097).is_err());
        assert!(p.locate(0, u32::MAX, 1).is_err());
        assert_eq!(p.locate(1, 0, 1).unwrap_err(), "nope");
        assert!(p.locate(7, 0, 1).is_err());
    }

    #[test]
    fn sparable_virtual_metadata() {
        let mut table = BTreeMap::new();
        table.insert(16, 900);
        let p = parts(Kind::Sparable { packet: 16, table });
        assert_eq!(
            p.locate(1, 14, 4 * SECTOR).unwrap(),
            vec![(114 * SECTOR, 2 * SECTOR), (900 * SECTOR, 2 * SECTOR)]
        );
        let p = parts(Kind::Virtual {
            vat: vec![5, 6, 9, u32::MAX],
        });
        assert_eq!(
            p.locate(1, 0, 3 * SECTOR).unwrap(),
            vec![(105 * SECTOR, 2 * SECTOR), (109 * SECTOR, SECTOR)]
        );
        assert!(p.locate(1, 3, 1).is_err());
        assert!(p.locate(1, 4, 1).is_err());
        let main = vec![
            Run {
                file_off: 0,
                abs: Some(120 * SECTOR),
                len: 2 * SECTOR,
            },
            Run {
                file_off: 2 * SECTOR,
                abs: Some(130 * SECTOR),
                len: 2 * SECTOR,
            },
        ];
        let mirror = vec![Run {
            file_off: 0,
            abs: Some(140 * SECTOR),
            len: 4 * SECTOR,
        }];
        let p = parts(Kind::Metadata {
            main: Some(main),
            mirror: Some(mirror),
        });
        assert_eq!(
            p.locate(1, 1, 2 * SECTOR).unwrap(),
            vec![(121 * SECTOR, SECTOR), (130 * SECTOR, SECTOR)]
        );
        assert!(p.locate(1, 4, 1).is_err());
        assert_eq!(p.alternate(130 * SECTOR + 5), Some(142 * SECTOR + 5));

        // Read with the main copy's block 2 bad: the mirror supplies it.
        let mut data = vec![0u8; 200 * SECTOR as usize];
        data[(142 * SECTOR) as usize] = 0xAB;
        let mut img =
            DiscImage::new(Cursor::new(data), 0, BadRanges::from_sectors([(130, 1)])).unwrap();
        let (b, used) = p.read(&mut img, 1, 2, SECTOR).unwrap();
        assert_eq!((b[0], used), (0xAB, 142 * SECTOR));
        assert_eq!(p.mirror_reads.get(), 1);
        let mut img = DiscImage::new(
            Cursor::new(vec![0u8; 200 * SECTOR as usize]),
            0,
            BadRanges::from_sectors([(130, 1), (142, 1)]),
        )
        .unwrap();
        assert!(matches!(
            p.read(&mut img, 1, 2, SECTOR),
            Err(ReadFail::Read { sector: 130, .. })
        ));
    }
}
