// SPDX-License-Identifier: GPL-3.0-or-later
//! Verifying and repairing an image with drivesalvage ECC data (sidecar or
//! augmented).
//!
//! Damage is located first: a data or parity block is an *erasure* if its CRC-32C
//! differs from the checksum table, if the image file ends before it, or if a
//! ddrescue mapfile does not mark it finished. A block whose checksum entry is
//! lost in both table copies is *unverified*: used as data, but a row that holds
//! one is only repaired when spare syndromes or its own checksum confirm the
//! result. Each damaged row is then solved by erasure decoding. A repaired block
//! is written only if its checksum (when known) matches and the spare syndromes
//! are zero; a row with more erasures than parity layers is reported as
//! unrepairable, never guessed. After a complete repair the image digest is
//! compared with the one recorded at creation.
//!
//! Provenance: original code; format in `docs/ECC-FORMAT.md`.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

use drivesalvage_image::{Block, BlockStatus, Mapfile};
use serde::Serialize;

use crate::crc::crc32c;
use crate::create::hex;
use crate::format::{decode_table_block, encode_table_block, Header, Kind, Params, HEADER_LEN};
use crate::io::{
    erasures_from_mapfile, file_digest, open_input, read_full_at, write_full_at, Bitmap, Control,
    Counter, NewFile, DIGEST_CHUNK,
};
use crate::rs::Code;
use crate::Error;

/// Ranges listed in a report at most (the counts are always complete).
pub const MAX_LISTED_RANGES: usize = 1000;

/// ECC data opened for use.
pub struct Ecc {
    /// The header (from whichever copy was intact).
    pub header: Header,
    file: File,
    file_len: u64,
    /// File offset of the area's block 0.
    area_off: u64,
    /// Where it came from (for reports).
    pub location: String,
    /// Header copies intact: first, last.
    pub headers_ok: [bool; 2],
    /// Area blocks a mapfile marks unread (augmented images).
    area_erased: Option<Bitmap>,
}

fn try_header(f: &File, off: u64) -> Option<Header> {
    let mut b = [0u8; HEADER_LEN];
    match read_full_at(f, &mut b, off) {
        Ok(n) if n == HEADER_LEN => Header::decode(&b).ok(),
        _ => None,
    }
}

impl Ecc {
    /// Open a sidecar ECC file.
    pub fn open_sidecar(path: &Path) -> Result<Ecc, Error> {
        let (file, len) = open_input("ECC file", path)?;
        let mut b = [0u8; HEADER_LEN];
        let n = read_full_at(&file, &mut b, 0).map_err(|e| Error::Io(e.to_string()))?;
        if n >= 12 && &b[..12] == b"*dvdisaster*" {
            return Err(Error::Dvdisaster);
        }
        let first = (n == HEADER_LEN)
            .then(|| Header::decode(&b))
            .and_then(Result::ok);
        let header_err = (n == HEADER_LEN)
            .then(|| Header::decode(&b).err())
            .flatten();
        // The last copy: try every block size that divides the file length.
        let last = |bs: u64| {
            try_header(&file, len.checked_sub(bs)?).filter(|h| {
                u64::from(h.params.block_size) == bs && h.params.layout().total * bs == len
            })
        };
        let (header, ok) = match first {
            Some(h) => {
                let bs = u64::from(h.params.block_size);
                let ok_last = last(bs).as_ref() == Some(&h);
                (h, [true, ok_last])
            }
            None => {
                if let Some(Error::Unsupported(u)) = header_err {
                    return Err(Error::Unsupported(u));
                }
                let h = (512u64..=65536)
                    .step_by(16)
                    .filter(|bs| len % bs == 0)
                    .find_map(last)
                    .ok_or_else(|| {
                        Error::Corrupt(format!(
                            "{} is not a drivesalvage ECC file, or both its headers are damaged",
                            path.display()
                        ))
                    })?;
                (h, [false, true])
            }
        };
        if header.kind != Kind::Sidecar {
            return Err(Error::Corrupt("the header is not a sidecar header".into()));
        }
        let ecc = Ecc {
            header,
            file,
            file_len: len,
            area_off: 0,
            location: path.display().to_string(),
            headers_ok: ok,
            area_erased: None,
        };
        ecc.check_size()?;
        Ok(ecc)
    }

    /// Find the ECC area in an augmented image (thorough search if `scan`).
    pub fn open_augmented(image: &Path, scan: bool) -> Result<Ecc, Error> {
        let (file, len) = open_input("image", image)?;
        let found = if scan {
            crate::augmented::scan(&file, len)
        } else {
            crate::augmented::detect_in(&file, len)
        }
        .ok_or_else(|| {
            Error::NotFound(format!(
                "{} carries no drivesalvage ECC area{}",
                image.display(),
                if scan {
                    ""
                } else {
                    " (quick search; try a full scan)"
                }
            ))
        })?;
        let lay = found.header.params.layout();
        let other = if found.copy == 0 {
            found.area_off + lay.last_header * 2048
        } else {
            found.area_off
        };
        let other_ok = try_header(&file, other).as_ref() == Some(&found.header);
        let headers_ok = if found.copy == 0 {
            [true, other_ok]
        } else {
            [other_ok, true]
        };
        let ecc = Ecc {
            header: found.header,
            file,
            file_len: len,
            area_off: found.area_off,
            location: format!("{} (augmented)", image.display()),
            headers_ok,
            area_erased: None,
        };
        ecc.check_size()?;
        Ok(ecc)
    }

    /// Refuse a header whose tables cannot be in the file (bounds memory use by
    /// the bytes actually present).
    fn check_size(&self) -> Result<(), Error> {
        let p = &self.header.params;
        let b = u64::from(p.block_size);
        let lay = p.layout();
        let have = self.file_len.saturating_sub(self.area_off);
        if have < (1 + lay.table_blocks) * b || p.table_entries() > 1 << 33 {
            return Err(Error::Corrupt(
                "the ECC data is truncated: its checksum table is missing".into(),
            ));
        }
        Ok(())
    }

    /// Mark area blocks as unreadable from the image's mapfile (augmented).
    fn set_area_erasures(&mut self, map: &Mapfile) {
        let b = 2048u64;
        let total = self.header.params.layout().total;
        let first = -((self.area_off / b) as i64);
        self.area_erased = Some(erasures_from_mapfile(map, b, total, total * b, first));
    }

    fn area_block_ok(&self, i: u64) -> bool {
        !self.area_erased.as_ref().is_some_and(|m| m.get(i))
    }

    fn read_area(&self, blk: u64, buf: &mut [u8]) -> bool {
        let off = self.area_off + blk * buf.len() as u64;
        matches!(read_full_at(&self.file, buf, off), Ok(n) if n == buf.len())
            && self.area_block_ok(blk)
    }
}

/// The checksum table, assembled from both copies.
struct Table {
    entries: Vec<u32>,
    /// Table blocks with a valid copy.
    known: Bitmap,
    bad_a: u64,
    bad_b: u64,
    per: u64,
}

impl Table {
    fn load(ecc: &Ecc) -> Table {
        let p = &ecc.header.params;
        let lay = p.layout();
        let per = p.entries_per_table_block();
        let t = lay.table_blocks;
        let mut entries = vec![0u32; (t * per) as usize];
        let mut known = Bitmap::new(t);
        let (mut bad_a, mut bad_b) = (0, 0);
        let mut buf = vec![0u8; p.b()];
        for i in 0..t {
            let mut got = None;
            for (copy, base) in [(0, lay.table_a), (1, lay.table_b)] {
                let ok = ecc.read_area(base + i, &mut buf);
                let dec = if ok {
                    decode_table_block(p, ecc.header.set_id, i, &buf)
                } else {
                    None
                };
                match dec {
                    Some(e) if got.is_none() => got = Some(e),
                    Some(_) => {}
                    None if copy == 0 => bad_a += 1,
                    None => bad_b += 1,
                }
            }
            if let Some(e) = got {
                let a = (i * per) as usize;
                entries[a..a + per as usize].copy_from_slice(&e[..per as usize]);
                known.set(i);
            }
        }
        Table {
            entries,
            known,
            bad_a,
            bad_b,
            per,
        }
    }

    /// Checksum of entry `i`, if its table block survived.
    fn get(&self, i: u64) -> Option<u32> {
        self.known
            .get(i / self.per)
            .then(|| self.entries[i as usize])
    }
}

/// Where the image data is.
#[derive(Debug, Clone)]
pub struct ImageSpec {
    /// The image file.
    pub path: PathBuf,
    /// Data block that file block 0 holds (normally 0; a `.dsr` resolved image
    /// starts at its first LBA).
    pub first_block: i64,
    /// A ddrescue mapfile of the image: blocks it does not mark finished are
    /// erasures.
    pub map: Option<Mapfile>,
}

impl ImageSpec {
    /// A plain image without mapfile.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        ImageSpec {
            path: path.into(),
            first_block: 0,
            map: None,
        }
    }
}

/// The state of every block after the scan.
struct Scan {
    /// Data blocks that are erasures.
    bad_data: Bitmap,
    /// Data blocks without a checksum (and not erased).
    unknown_data: Bitmap,
    mismatched: u64,
    missing: u64,
    map_erased: u64,
    bad_parity: Bitmap,
    unknown_parity: Bitmap,
    digest: Option<[u8; 32]>,
    image_len: u64,
}

struct Img {
    file: File,
    len: u64,
    first: i64,
    b: u64,
    data_bytes: u64,
}

impl Img {
    /// File offset and byte count of data block `i`, if the file holds it fully.
    fn span(&self, i: u64) -> Option<(u64, usize)> {
        let fb = i as i64 - self.first;
        if fb < 0 {
            return None;
        }
        let n = ((i + 1) * self.b).min(self.data_bytes) - i * self.b;
        let off = fb as u64 * self.b;
        (off + n <= self.len).then_some((off, n as usize))
    }

    /// Read data block `i` into `buf` (zero padded); false if not in the file.
    fn read(&self, i: u64, buf: &mut [u8]) -> Result<bool, Error> {
        let Some((off, n)) = self.span(i) else {
            buf.fill(0);
            return Ok(false);
        };
        let got = read_full_at(&self.file, &mut buf[..n], off)
            .map_err(|e| Error::Io(format!("cannot read the image: {e}")))?;
        buf[n..].fill(0);
        Ok(got == n)
    }
}

fn scan(
    ecc: &Ecc,
    table: &Table,
    img: &Img,
    map_bad: Option<&Bitmap>,
    ctl: &Control,
) -> Result<Scan, Error> {
    let p = &ecc.header.params;
    let b = p.b() as u64;
    let d = p.data_blocks;
    let aligned = img.first == 0 && DIGEST_CHUNK.is_multiple_of(b);
    let chunk_blocks = (DIGEST_CHUNK / b).max(1);
    let chunks = d.div_ceil(chunk_blocks);
    let next = AtomicU64::new(0);
    let counter = Counter::new(*ctl, "scan", "bytes", p.data_bytes);
    let all_present = AtomicBool::new(true);
    type Part = (Vec<(u64, u8)>, Vec<(u64, [u8; 32])>);
    let parts: Vec<Result<Part, Error>> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..ctl.workers().min(chunks.max(1) as usize))
            .map(|_| {
                s.spawn(|| -> Result<Part, Error> {
                    let mut buf = vec![0u8; (chunk_blocks * b) as usize];
                    let mut flags = Vec::new();
                    let mut digests = Vec::new();
                    loop {
                        ctl.check()?;
                        let c = next.fetch_add(1, Ordering::Relaxed);
                        if c >= chunks {
                            return Ok((flags, digests));
                        }
                        let a = c * chunk_blocks;
                        let e = (a + chunk_blocks).min(d);
                        // Bytes of data in this chunk.
                        let bytes = (e * b).min(p.data_bytes) - a * b;
                        let fa = a as i64 - img.first;
                        let got = if fa >= 0 {
                            read_full_at(&img.file, &mut buf[..bytes as usize], fa as u64 * b)
                                .map_err(|e| Error::Io(format!("cannot read the image: {e}")))?
                        } else {
                            // The file starts inside this chunk.
                            let skip = ((-fa) as u64 * b).min(bytes) as usize;
                            buf[..skip].fill(0);
                            read_full_at(&img.file, &mut buf[skip..bytes as usize], 0)
                                .map_err(|e| Error::Io(format!("cannot read the image: {e}")))?;
                            0
                        };
                        // The last block's padding is zero (the buffer is reused).
                        buf[bytes as usize..((e - a) * b) as usize].fill(0);
                        if aligned && got as u64 == bytes {
                            digests.push((c, crate::io::sha256(&buf[..bytes as usize])));
                        } else {
                            all_present.store(false, Ordering::Relaxed);
                        }
                        for i in a..e {
                            // 1 = missing, 2 = map, 3 = mismatch, 4 = unknown.
                            let flag = match img.span(i) {
                                None => 1,
                                Some(_) if map_bad.is_some_and(|m| m.get(i)) => 2,
                                Some(_) => {
                                    let o = ((i - a) * b) as usize;
                                    let blk = &buf[o..o + b as usize];
                                    match table.get(i) {
                                        Some(c) if c == crc32c(blk) => 0,
                                        Some(_) => 3,
                                        None => 4,
                                    }
                                }
                            };
                            if flag != 0 {
                                flags.push((i, flag));
                            }
                        }
                        counter.add(bytes);
                    }
                })
            })
            .collect();
        hs.into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(Error::Io("worker panicked".into())))
            })
            .collect()
    });
    counter.finish();
    let mut sc = Scan {
        bad_data: Bitmap::new(d),
        unknown_data: Bitmap::new(d),
        mismatched: 0,
        missing: 0,
        map_erased: 0,
        bad_parity: Bitmap::new(p.parity_blocks()),
        unknown_parity: Bitmap::new(p.parity_blocks()),
        digest: None,
        image_len: img.len,
    };
    let mut digests = vec![[0u8; 32]; chunks as usize];
    for part in parts {
        let (flags, ds) = part?;
        for (i, f) in flags {
            match f {
                1 => sc.missing += 1,
                2 => sc.map_erased += 1,
                3 => sc.mismatched += 1,
                _ => {
                    sc.unknown_data.set(i);
                    continue;
                }
            }
            sc.bad_data.set(i);
        }
        for (c, dg) in ds {
            digests[c as usize] = dg;
        }
    }
    if aligned && all_present.load(Ordering::Relaxed) && b * chunk_blocks == DIGEST_CHUNK {
        sc.digest = Some(crate::io::combine_digest(&digests));
    }
    // Parity blocks.
    let lay = p.layout();
    let pb = p.parity_blocks();
    let next = AtomicU64::new(0);
    let per_job = chunk_blocks;
    let jobs = pb.div_ceil(per_job);
    let counter = Counter::new(*ctl, "scan-ecc", "bytes", pb * b);
    let parts: Vec<Result<Vec<(u64, u8)>, Error>> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..ctl.workers().min(jobs.max(1) as usize))
            .map(|_| {
                s.spawn(|| -> Result<Vec<(u64, u8)>, Error> {
                    let mut buf = vec![0u8; (per_job * b) as usize];
                    let mut flags = Vec::new();
                    loop {
                        ctl.check()?;
                        let j = next.fetch_add(1, Ordering::Relaxed);
                        if j >= jobs {
                            return Ok(flags);
                        }
                        let a = j * per_job;
                        let e = (a + per_job).min(pb);
                        let n = ((e - a) * b) as usize;
                        let off = ecc.area_off + (lay.parity + a) * b;
                        let got = read_full_at(&ecc.file, &mut buf[..n], off)
                            .map_err(|e| Error::Io(format!("cannot read the ECC data: {e}")))?;
                        for i in a..e {
                            let o = ((i - a) * b) as usize;
                            let flag = if o + b as usize > got || !ecc.area_block_ok(lay.parity + i)
                            {
                                1
                            } else {
                                match table.get(d + i) {
                                    Some(c) if c == crc32c(&buf[o..o + b as usize]) => 0,
                                    Some(_) => 1,
                                    None => 4,
                                }
                            };
                            if flag != 0 {
                                flags.push((i, flag));
                            }
                        }
                        counter.add(n as u64);
                    }
                })
            })
            .collect();
        hs.into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(Error::Io("worker panicked".into())))
            })
            .collect()
    });
    counter.finish();
    for part in parts {
        for (i, f) in part? {
            if f == 4 {
                sc.unknown_parity.set(i);
            } else {
                sc.bad_parity.set(i);
            }
        }
    }
    Ok(sc)
}

/// Erasures per row.
fn row_damage(p: &Params, sc: &Scan, with_parity_only: bool) -> Vec<u16> {
    let l = p.layer_blocks;
    let mut rows = vec![0u16; l as usize];
    let mut data_rows = Bitmap::new(l);
    for i in sc.bad_data.iter() {
        rows[(i % l) as usize] += 1;
        data_rows.set(i % l);
    }
    for i in sc.bad_parity.iter() {
        rows[(i % l) as usize] += 1;
    }
    if !with_parity_only {
        for (r, v) in rows.iter_mut().enumerate() {
            if !data_rows.get(r as u64) {
                *v = 0;
            }
        }
    }
    rows
}

/// Block counts of the protected data.
#[derive(Debug, Clone, Default, Serialize)]
pub struct DataCounts {
    /// Data blocks.
    pub blocks: u64,
    /// Checksum matches (and the mapfile, if given, marks them finished).
    pub good: u64,
    /// Checksum differs.
    pub damaged: u64,
    /// Not in the image file (it is shorter).
    pub missing: u64,
    /// Marked unread by the mapfile.
    pub unread: u64,
    /// No checksum available (lost in both table copies); not counted as good.
    pub unverified: u64,
}

/// Health of the ECC data itself.
#[derive(Debug, Clone, Default, Serialize)]
pub struct EccHealth {
    /// Header copies intact: first, last.
    pub headers_ok: [bool; 2],
    /// Parity blocks.
    pub parity_blocks: u64,
    /// Parity blocks damaged or unreadable.
    pub parity_damaged: u64,
    /// Parity blocks without a checksum.
    pub parity_unverified: u64,
    /// Checksum table blocks per copy.
    pub table_blocks: u64,
    /// Damaged in copy A.
    pub table_damaged_a: u64,
    /// Damaged in copy B.
    pub table_damaged_b: u64,
    /// Lost in both copies.
    pub table_lost: u64,
}

/// The result of `verify`.
#[derive(Debug, Clone, Serialize)]
pub struct VerifyReport {
    /// Sidecar or augmented.
    pub kind: Kind,
    /// The ECC data's location.
    pub ecc: String,
    /// The image.
    pub image: String,
    /// Code and layout.
    pub params: Params,
    /// Redundancy in percent.
    pub redundancy_percent: f64,
    /// Creator recorded in the header.
    pub creator: String,
    /// Bytes of protected data.
    pub data_bytes: u64,
    /// Bytes in the image file.
    pub image_bytes: u64,
    /// Data blocks by state.
    pub data: DataCounts,
    /// Damaged data blocks as `[first, end)`, at most 1000 ranges.
    pub damaged_ranges: Vec<[u64; 2]>,
    /// More ranges than listed.
    pub damaged_ranges_truncated: bool,
    /// ECC data health.
    pub ecc_health: EccHealth,
    /// Rows (codewords of blocks).
    pub rows: u64,
    /// Rows with damaged data.
    pub damaged_rows: u64,
    /// Rows with more erasures than parity layers.
    pub unrepairable_rows: u64,
    /// Most erasures in one row (repairable up to `parity_layers`).
    pub worst_row_erasures: u64,
    /// Damaged data blocks in repairable rows.
    pub repairable_blocks: u64,
    /// Damaged data blocks in unrepairable rows.
    pub unrepairable_blocks: u64,
    /// Unrepairable data blocks as ranges (at most 1000).
    pub unrepairable_ranges: Vec<[u64; 2]>,
    /// The image digest recorded at creation.
    pub digest_expected: String,
    /// The digest of the image as it is (only when every block is present).
    pub digest_actual: Option<String>,
    /// `good`, `repairable`, `partly-repairable` or `unrepairable`.
    pub status: &'static str,
}

fn list(b: &Bitmap) -> (Vec<[u64; 2]>, bool) {
    let r = b.ranges();
    let t = r.len() > MAX_LISTED_RANGES;
    (
        r.into_iter()
            .take(MAX_LISTED_RANGES)
            .map(|(a, b)| [a, b])
            .collect(),
        t,
    )
}

struct Prepared {
    ecc: Ecc,
    table: Table,
    img: Img,
    sc: Scan,
}

fn prepare(image: &ImageSpec, mut ecc: Ecc, ctl: &Control) -> Result<Prepared, Error> {
    let (file, len) = open_input("image", &image.path)?;
    let p = ecc.header.params;
    if let (Kind::Augmented, Some(map)) = (ecc.header.kind, &image.map) {
        ecc.set_area_erasures(map);
    }
    let table = Table::load(&ecc);
    let img = Img {
        file,
        len,
        first: image.first_block,
        b: u64::from(p.block_size),
        data_bytes: p.data_bytes,
    };
    let map_bad = image
        .map
        .as_ref()
        .map(|m| erasures_from_mapfile(m, img.b, p.data_blocks, p.data_bytes, image.first_block));
    let sc = scan(&ecc, &table, &img, map_bad.as_ref(), ctl)?;
    Ok(Prepared {
        ecc,
        table,
        img,
        sc,
    })
}

fn report(pr: &Prepared, image: &ImageSpec) -> VerifyReport {
    let p = &pr.ecc.header.params;
    let sc = &pr.sc;
    let m = u64::from(p.parity_layers);
    let rows = row_damage(p, sc, false);
    let mut unrep = Bitmap::new(p.data_blocks);
    for i in sc.bad_data.iter() {
        if u64::from(rows[(i % p.layer_blocks) as usize]) > m {
            unrep.set(i);
        }
    }
    let bad = sc.bad_data.count();
    let unrep_n = unrep.count();
    let (damaged_ranges, damaged_ranges_truncated) = list(&sc.bad_data);
    let (unrepairable_ranges, _) = list(&unrep);
    let unknown = sc.unknown_data.count();
    let status = if bad == 0 && unknown == 0 {
        "good"
    } else if unrep_n == 0 {
        "repairable"
    } else if unrep_n < bad {
        "partly-repairable"
    } else {
        "unrepairable"
    };
    let status = if bad == 0 && unknown > 0 {
        "unverified"
    } else {
        status
    };
    VerifyReport {
        kind: pr.ecc.header.kind,
        ecc: pr.ecc.location.clone(),
        image: image.path.display().to_string(),
        params: *p,
        redundancy_percent: p.redundancy() * 100.0,
        creator: pr.ecc.header.creator.clone(),
        data_bytes: p.data_bytes,
        image_bytes: sc.image_len,
        data: DataCounts {
            blocks: p.data_blocks,
            good: p.data_blocks - bad - unknown,
            damaged: sc.mismatched,
            missing: sc.missing,
            unread: sc.map_erased,
            unverified: unknown,
        },
        damaged_ranges,
        damaged_ranges_truncated,
        ecc_health: EccHealth {
            headers_ok: pr.ecc.headers_ok,
            parity_blocks: p.parity_blocks(),
            parity_damaged: sc.bad_parity.count(),
            parity_unverified: sc.unknown_parity.count(),
            table_blocks: p.layout().table_blocks,
            table_damaged_a: pr.table.bad_a,
            table_damaged_b: pr.table.bad_b,
            table_lost: p.layout().table_blocks - pr.table.known.count(),
        },
        rows: p.layer_blocks,
        damaged_rows: rows.iter().filter(|&&v| v > 0).count() as u64,
        unrepairable_rows: rows.iter().filter(|&&v| u64::from(v) > m).count() as u64,
        worst_row_erasures: rows.iter().copied().max().map_or(0, u64::from),
        repairable_blocks: bad - unrep_n,
        unrepairable_blocks: unrep_n,
        unrepairable_ranges,
        digest_expected: hex(&pr.ecc.header.digest),
        digest_actual: sc.digest.map(|d| hex(&d)),
        status,
    }
}

/// Where the ECC data comes from.
#[derive(Debug, Clone)]
pub enum EccSource {
    /// A sidecar file.
    Sidecar(PathBuf),
    /// Inside the image (augmented); `scan` searches every sector.
    Augmented {
        /// Search the whole image when the quick search fails.
        scan: bool,
    },
}

/// Open the ECC data for an image.
pub fn open(image: &Path, src: &EccSource) -> Result<Ecc, Error> {
    match src {
        EccSource::Sidecar(p) => Ecc::open_sidecar(p),
        EccSource::Augmented { scan } => Ecc::open_augmented(image, *scan),
    }
}

/// Check an image against its ECC data and say what could be repaired.
pub fn verify(image: &ImageSpec, src: &EccSource, ctl: &Control) -> Result<VerifyReport, Error> {
    let ecc = open(&image.path, src)?;
    let mut pr = prepare(image, ecc, ctl)?;
    // A digest needs every block present; compute it the slow way if the fast
    // path could not (unaligned block size or offset image).
    if pr.sc.digest.is_none()
        && pr.sc.missing == 0
        && pr.sc.map_erased == 0
        && image.first_block == 0
    {
        pr.sc.digest = file_digest(&pr.img.file, 0, pr.ecc.header.params.data_bytes, None, ctl)?;
    }
    let mut r = report(&pr, image);
    if r.status == "good" && r.digest_actual.as_deref() != Some(r.digest_expected.as_str()) {
        r.status = "digest-mismatch";
    }
    Ok(r)
}

/// Where repaired data goes.
#[derive(Debug, Clone)]
pub enum RepairOutput {
    /// A new image file (a copy of the input with the repairs; for an augmented
    /// image, including its repaired ECC area).
    NewFile {
        /// The output path.
        path: PathBuf,
        /// Replace an existing file.
        overwrite: bool,
    },
    /// Write the repaired blocks into the image itself.
    InPlace,
    /// Return the repaired data blocks in the report (for `.dsr` projects).
    Collect,
}

/// A data block that could not be repaired, and why.
#[derive(Debug, Clone, Serialize)]
pub struct Failure {
    /// First and end block of the range.
    pub blocks: [u64; 2],
    /// `too-many-erasures`, `inconsistent` (spare syndromes not zero: more damage
    /// than located), `checksum-mismatch` (decoded data fails its checksum) or
    /// `unconfirmed` (no checksum and no spare redundancy to confirm).
    pub reason: &'static str,
}

/// The result of `repair`.
#[derive(Debug, Clone, Serialize)]
pub struct RepairReport {
    /// The state before the repair.
    pub before: VerifyReport,
    /// Where the output went.
    pub output: String,
    /// Data blocks repaired.
    pub repaired_blocks: u64,
    /// Repaired data blocks as ranges (at most 1000).
    pub repaired_ranges: Vec<[u64; 2]>,
    /// Parity blocks repaired (augmented output).
    pub repaired_parity_blocks: u64,
    /// Data blocks still damaged.
    pub unrepaired_blocks: u64,
    /// Why, by range (at most 1000).
    pub failures: Vec<Failure>,
    /// After a complete repair: whether the image digest matches the one recorded
    /// at creation (`None` if the repair was not complete).
    pub digest_ok: Option<bool>,
    /// `repaired`, `partly-repaired`, `nothing-to-do` or `failed`.
    pub status: &'static str,
    /// Collected repaired blocks (`RepairOutput::Collect` only).
    #[serde(skip)]
    pub blocks: Vec<(u64, Vec<u8>)>,
    /// Every repaired data block (all of them, for mapfile updates).
    #[serde(skip)]
    pub repaired: Bitmap,
}

/// Repair an image with its ECC data.
pub fn repair(
    image: &ImageSpec,
    src: &EccSource,
    out: &RepairOutput,
    ctl: &Control,
) -> Result<RepairReport, Error> {
    let ecc = open(&image.path, src)?;
    let pr = prepare(image, ecc, ctl)?;
    let before = report(&pr, image);
    let p = pr.ecc.header.params;
    let b = p.b();
    let augmented = pr.ecc.header.kind == Kind::Augmented;
    let fix_parity = augmented && !matches!(out, RepairOutput::Collect);
    if matches!(out, RepairOutput::NewFile { .. } | RepairOutput::InPlace) && image.first_block != 0
    {
        return Err(Error::Invalid(
            "writing a repaired image needs an image starting at block 0".into(),
        ));
    }
    // Output file.
    let mut newfile = None;
    let out_file: Option<File> = match out {
        RepairOutput::NewFile { path, overwrite } => {
            let nf = NewFile::create(path, *overwrite)?;
            let copy_len = pr.img.len;
            file_digest(&pr.img.file, 0, copy_len, Some(&nf.file), ctl)?;
            let want = if augmented {
                pr.ecc.area_off + p.layout().total * b as u64
            } else {
                p.data_bytes
            };
            if copy_len < want {
                nf.file
                    .set_len(want)
                    .map_err(|e| Error::Io(format!("cannot extend the output: {e}")))?;
            }
            let f = nf.file.try_clone().map_err(|e| Error::Io(e.to_string()))?;
            newfile = Some(nf);
            Some(f)
        }
        RepairOutput::InPlace => Some(
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(&image.path)
                .map_err(|e| {
                    Error::Io(format!(
                        "cannot open {} for writing: {e}",
                        image.path.display()
                    ))
                })?,
        ),
        RepairOutput::Collect => None,
    };
    let code = Code::new(usize::from(p.data_layers), usize::from(p.parity_layers))
        .ok_or_else(|| Error::Invalid("bad code parameters".into()))?;
    let rows = row_damage(&p, &pr.sc, fix_parity);
    let todo: Vec<u64> = (0..p.layer_blocks)
        .filter(|&r| rows[r as usize] > 0)
        .collect();
    let (k, m, n) = (code.k(), code.m(), code.n());
    let lay = p.layout();
    let next = AtomicU64::new(0);
    let counter = Counter::new(*ctl, "repair", "rows", todo.len() as u64);
    let collected: Mutex<Vec<(u64, Vec<u8>)>> = Mutex::new(Vec::new());
    type Res = (Vec<u64>, u64, Vec<(u64, &'static str)>);
    let results: Vec<Result<Res, Error>> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..ctl.workers().min(todo.len().max(1)))
            .map(|_| {
                s.spawn(|| -> Result<Res, Error> {
                    let mut fixed = Vec::new();
                    let mut fixed_parity = 0u64;
                    let mut failed = Vec::new();
                    let mut row = vec![0u8; n * b];
                    loop {
                        ctl.check()?;
                        let ti = next.fetch_add(1, Ordering::Relaxed) as usize;
                        if ti >= todo.len() {
                            return Ok((fixed, fixed_parity, failed));
                        }
                        let r = todo[ti];
                        let mut erased = Vec::new();
                        let data_bad: Vec<u64> = (0..k)
                            .filter_map(|j| p.data_block(r, j))
                            .filter(|&i| pr.sc.bad_data.get(i))
                            .collect();
                        for j in 0..k {
                            let blk = &mut row[j * b..(j + 1) * b];
                            match p.data_block(r, j) {
                                None => blk.fill(0),
                                Some(i) => {
                                    if pr.sc.bad_data.get(i) {
                                        erased.push(j);
                                        blk.fill(0);
                                    } else {
                                        if !pr.img.read(i, blk)? {
                                            erased.push(j);
                                        }
                                    }
                                }
                            }
                        }
                        for q in 0..m {
                            let pi = q as u64 * p.layer_blocks + r;
                            let blk = &mut row[(k + q) * b..(k + q + 1) * b];
                            if pr.sc.bad_parity.get(pi) || !pr.ecc.read_area(lay.parity + pi, blk) {
                                erased.push(k + q);
                                blk.fill(0);
                            }
                        }
                        erased.sort_unstable();
                        erased.dedup();
                        let fail = |failed: &mut Vec<(u64, &'static str)>, why| {
                            failed.extend(data_bad.iter().map(|&i| (i, why)));
                        };
                        let Some(solver) = code.solver(&erased, 4) else {
                            fail(&mut failed, "too-many-erasures");
                            counter.add(1);
                            continue;
                        };
                        if !code.solve(&solver, &mut row, b) {
                            fail(&mut failed, "inconsistent");
                            counter.add(1);
                            continue;
                        }
                        // Check every decoded block against its checksum.
                        let mut ok = true;
                        let mut unconfirmed = false;
                        for &t in &erased {
                            let blk = &row[t * b..(t + 1) * b];
                            let entry = if t < k {
                                p.data_block(r, t)
                            } else {
                                Some(p.data_blocks + (t - k) as u64 * p.layer_blocks + r)
                            };
                            let Some(e) = entry else { continue };
                            match pr.table.get(e) {
                                Some(c) if c == crc32c(blk) => {}
                                Some(_) => ok = false,
                                None => unconfirmed |= solver.checks() == 0,
                            }
                            // The padding of the last data block decodes to zero.
                            if t < k && e == p.data_blocks - 1 {
                                let used = p.last_block_bytes() as usize;
                                ok &= blk[used..].iter().all(|&x| x == 0);
                            }
                        }
                        if !ok {
                            fail(&mut failed, "checksum-mismatch");
                            counter.add(1);
                            continue;
                        }
                        if unconfirmed {
                            fail(&mut failed, "unconfirmed");
                            counter.add(1);
                            continue;
                        }
                        for &t in &erased {
                            let blk = &row[t * b..(t + 1) * b];
                            if t < k {
                                let Some(i) = p.data_block(r, t) else {
                                    continue;
                                };
                                let used = if i == p.data_blocks - 1 {
                                    p.last_block_bytes() as usize
                                } else {
                                    b
                                };
                                match &out_file {
                                    Some(f) => write_full_at(f, &blk[..used], i * b as u64)
                                        .map_err(|e| {
                                            Error::Io(format!("cannot write the output: {e}"))
                                        })?,
                                    None => collected
                                        .lock()
                                        .map_err(|_| Error::Io("lock poisoned".into()))?
                                        .push((i, blk[..used].to_vec())),
                                }
                                fixed.push(i);
                            } else if fix_parity {
                                if let Some(f) = &out_file {
                                    let pi = (t - k) as u64 * p.layer_blocks + r;
                                    write_full_at(
                                        f,
                                        blk,
                                        pr.ecc.area_off + (lay.parity + pi) * b as u64,
                                    )
                                    .map_err(|e| {
                                        Error::Io(format!("cannot write the output: {e}"))
                                    })?;
                                    fixed_parity += 1;
                                }
                            }
                        }
                        counter.add(1);
                    }
                })
            })
            .collect();
        hs.into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(Error::Io("worker panicked".into())))
            })
            .collect()
    });
    counter.finish();
    let mut repaired = Bitmap::new(p.data_blocks);
    let mut fails: Vec<(u64, &'static str)> = Vec::new();
    let mut repaired_parity = 0;
    for r in results {
        let (f, fp, bad) = r?;
        for i in f {
            repaired.set(i);
        }
        repaired_parity += fp;
        fails.extend(bad);
    }
    fails.sort_unstable();
    let mut failures: Vec<Failure> = Vec::new();
    for (i, why) in &fails {
        match failures.last_mut() {
            Some(f) if f.blocks[1] == *i && f.reason == *why => f.blocks[1] += 1,
            _ => failures.push(Failure {
                blocks: [*i, i + 1],
                reason: why,
            }),
        }
    }
    failures.truncate(MAX_LISTED_RANGES);
    let unrepaired = pr.sc.bad_data.count() - repaired.count();
    // Augmented output: rewrite headers and the table copies that survive.
    if fix_parity {
        if let Some(f) = &out_file {
            let hb = pr.ecc.header.encode();
            let bs = b as u64;
            for blk in [0, lay.last_header] {
                write_full_at(f, &hb, pr.ecc.area_off + blk * bs)
                    .map_err(|e| Error::Io(format!("cannot write the output: {e}")))?;
            }
            let per = pr.table.per as usize;
            for i in pr.table.known.iter() {
                let e = &pr.table.entries[i as usize * per..(i as usize + 1) * per];
                for (copy, base) in [(0u8, lay.table_a), (1u8, lay.table_b)] {
                    let tb = encode_table_block(&p, pr.ecc.header.set_id, i, copy, e);
                    write_full_at(f, &tb, pr.ecc.area_off + (base + i) * bs)
                        .map_err(|e| Error::Io(format!("cannot write the output: {e}")))?;
                }
            }
        }
    }
    let mut digest_ok = None;
    if unrepaired == 0 && pr.sc.unknown_data.count() == 0 {
        if let Some(f) = &out_file {
            let d = file_digest(f, 0, p.data_bytes, None, ctl)?;
            digest_ok = Some(d == Some(pr.ecc.header.digest));
        } else if image.first_block == 0 && !repaired.is_empty() {
            // Collect mode: the digest over the input with the repairs applied.
            let col = collected
                .lock()
                .map_err(|_| Error::Io("lock poisoned".into()))?;
            digest_ok = Some(digest_with(&pr.img, &p, &col)? == pr.ecc.header.digest);
        }
    }
    if digest_ok == Some(false) {
        // Never hand out data that fails the final check.
        drop(newfile);
        return Err(Error::Corrupt(
            "the repaired image does not match the digest recorded when the ECC data was \
             created; nothing was written. The image may not be the one the ECC data was made \
             for, or the ECC data was altered"
                .into(),
        ));
    }
    ctl.check()?;
    let output = match out {
        RepairOutput::NewFile { path, .. } => {
            if let Some(nf) = newfile {
                nf.commit()?;
            }
            path.display().to_string()
        }
        RepairOutput::InPlace => {
            if let Some(f) = &out_file {
                f.sync_all()
                    .map_err(|e| Error::Io(format!("cannot sync: {e}")))?;
            }
            image.path.display().to_string()
        }
        RepairOutput::Collect => "(collected)".into(),
    };
    let (repaired_ranges, _) = list(&repaired);
    let bad_total = pr.sc.bad_data.count();
    let status = if bad_total == 0 && repaired_parity == 0 {
        "nothing-to-do"
    } else if unrepaired == 0 {
        "repaired"
    } else if repaired.count() > 0 {
        "partly-repaired"
    } else {
        "failed"
    };
    let mut blocks = collected
        .into_inner()
        .map_err(|_| Error::Io("lock poisoned".into()))?;
    blocks.sort_by_key(|x| x.0);
    Ok(RepairReport {
        before,
        output,
        repaired_blocks: repaired.count(),
        repaired_ranges,
        repaired_parity_blocks: repaired_parity,
        unrepaired_blocks: unrepaired,
        failures,
        digest_ok,
        status,
        blocks,
        repaired,
    })
}

/// Digest of the image with `repl` blocks replaced (collect mode).
fn digest_with(img: &Img, p: &Params, repl: &[(u64, Vec<u8>)]) -> Result<[u8; 32], Error> {
    let mut map = std::collections::HashMap::new();
    for (i, d) in repl {
        map.insert(*i, d);
    }
    let b = p.b();
    let mut digests = Vec::new();
    let mut chunk = Vec::with_capacity(DIGEST_CHUNK as usize);
    let mut buf = vec![0u8; b];
    for i in 0..p.data_blocks {
        let used = if i == p.data_blocks - 1 {
            p.last_block_bytes() as usize
        } else {
            b
        };
        match map.get(&i) {
            Some(d) => buf[..used].copy_from_slice(&d[..used]),
            None => {
                img.read(i, &mut buf)?;
            }
        }
        let mut rest = &buf[..used];
        while !rest.is_empty() {
            let take = rest.len().min(DIGEST_CHUNK as usize - chunk.len());
            chunk.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if chunk.len() == DIGEST_CHUNK as usize {
                digests.push(crate::io::sha256(&chunk));
                chunk.clear();
            }
        }
    }
    if !chunk.is_empty() {
        digests.push(crate::io::sha256(&chunk));
    }
    Ok(crate::io::combine_digest(&digests))
}

/// A copy of `map` with the byte ranges of `repaired` data blocks marked
/// finished (`+`), extended if the repairs reach past its end.
pub fn mark_repaired(
    map: &Mapfile,
    repaired: &Bitmap,
    block_size: u64,
    data_bytes: u64,
    first_block: i64,
) -> Mapfile {
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    for (a, e) in repaired.ranges() {
        let fa = a as i64 - first_block;
        if fa < 0 {
            continue;
        }
        let start = fa as u64 * block_size;
        let end = start + ((e * block_size).min(data_bytes) - a * block_size);
        ranges.push((start, end));
    }
    let mut out: Vec<Block> = Vec::new();
    let push = |out: &mut Vec<Block>, pos: u64, end: u64, st: BlockStatus| {
        if end <= pos {
            return;
        }
        if let Some(l) = out.last_mut() {
            if l.status == st && l.end() == pos {
                l.size = end - l.pos;
                return;
            }
        }
        out.push(Block {
            pos,
            size: end - pos,
            status: st,
        });
    };
    let mut ri = 0;
    let dom_end = map.domain_end();
    let mut cuts: Vec<(u64, u64, BlockStatus)> = map
        .blocks
        .iter()
        .map(|b| (b.pos, b.end(), b.status))
        .collect();
    let max_end = ranges.last().map_or(0, |r| r.1);
    if max_end > dom_end {
        cuts.push((dom_end, max_end, BlockStatus::NonTried));
    }
    for (pos, end, st) in cuts {
        let mut at = pos;
        while at < end {
            while ri < ranges.len() && ranges[ri].1 <= at {
                ri += 1;
            }
            match ranges.get(ri) {
                Some(&(a, e)) if a <= at => {
                    let to = e.min(end);
                    push(&mut out, at, to, BlockStatus::Finished);
                    at = to;
                }
                Some(&(a, _)) if a < end => {
                    push(&mut out, at, a, st);
                    at = a;
                }
                _ => {
                    push(&mut out, at, end, st);
                    at = end;
                }
            }
        }
    }
    Mapfile::from_blocks(map.current, out).unwrap_or_else(|_| map.clone())
}
