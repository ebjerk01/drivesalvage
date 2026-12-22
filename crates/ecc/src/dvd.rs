// SPDX-License-Identifier: GPL-3.0-or-later
//! dvdisaster error-correction data: verify and repair with RS01 ecc files,
//! RS03 ecc files and RS03 augmented images. RS02 augmented images are in
//! [`crate::rs02`], which shares the header parser and the report types.
//!
//! # Provenance
//!
//! Written from the public "dvdisaster Reed-Solomon Codec specification",
//! version 1.01 (October 2021; documentation/codec-specs/codecs.pdf in the
//! dvdisaster documentation): the EccHeader and CrcBlock structures (appendices A
//! and B), the RS01 file layout (section 4), the RS03 layer layout, CRC-layer
//! offset and ecc-file layout (section 2) and the RS(255,k) parameters (appendix
//! C, implemented in `rs.rs`). Facts the specification leaves open were
//! observed black-box on files made by dvdisaster 0.79.10 (Ubuntu package) from
//! our own generated images, never from its source code:
//!
//! - all integers are little-endian and the C structures use natural alignment
//!   (CrcBlock: `sectorsPerLayer` at byte 1112, `selfCRC` at 1120);
//! - the sector "CRC32" is the zlib CRC-32 without its final XOR;
//! - `selfCRC` is that CRC over the 4096-byte header (2048-byte CRC block) with
//!   the field set to 0x4c5047;
//! - RS03 ecc files leave the padding sectors of the last data layer out, and
//!   their content (a text signature plus per-sector data) is not specified, so
//!   rows that contain padding treat it as an erasure (one root less in those
//!   rows) and recover it like any other sector, checked by its CRC.
//!
//! RS01 and RS03 ecc files carry no checksums for their parity sectors; a wrong
//! parity byte is caught by the spare syndromes or by the CRC of the sector it
//! would rebuild, and such a sector is reported, never written.

use std::fs::{File, OpenOptions};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use drivesalvage_image::Mapfile;
use md5::{Digest, Md5};
use serde::Serialize;

use crate::check::{Failure, RepairOutput, MAX_LISTED_RANGES};
use crate::crc::crc32_dvdisaster;
use crate::io::{
    erasures_from_mapfile, open_input, read_full_at, write_full_at, Bitmap, Control, Counter,
    NewFile,
};
use crate::rs::Code;
use crate::Error;

const SECTOR: usize = 2048;
pub(crate) const COOKIE: &[u8; 12] = b"*dvdisaster*";
const SELF_CRC_SEED: u32 = 0x004c_5047;
/// Images larger than this many sectors are treated as damage (16 TiB).
const MAX_SECTORS: u64 = 1 << 33;

/// A decoded dvdisaster EccHeader (appendix A).
#[derive(Debug, Clone, Serialize)]
pub struct DvdHeader {
    /// `RS01`, `RS02` or `RS03`.
    pub method: String,
    /// methodFlags bytes.
    pub method_flags: [u8; 4],
    /// MD5 of the fingerprint sector (hex).
    pub medium_fp: String,
    /// MD5 of the image (hex), if recorded.
    pub medium_sum: String,
    /// RS01: MD5 of the ecc file after the header (hex).
    pub ecc_sum: String,
    /// Sectors of the protected image.
    pub sectors: u64,
    /// Data layers including the CRC layer (RS03).
    pub data_bytes: u32,
    /// Roots.
    pub ecc_bytes: u32,
    /// dvdisaster version that created it (e.g. 7910 = 0.79.10).
    pub creator_version: i32,
    /// Oldest version that can decode it.
    pub needed_version: i32,
    /// Fingerprint sector.
    pub fp_sector: i32,
    /// Bytes in the last sector (2048 if 0).
    pub in_last: u32,
    /// RS03 layer size.
    pub sectors_per_layer: u64,
    /// RS02: MD5 of the CRC sectors (hex).
    pub crc_sum: String,
    /// RS02: sectors added to the image (0 before codec version 1.01).
    pub sectors_added_by_ecc: u64,
    /// Whether the header's selfCRC matched (`None`: RS01, which has none).
    pub self_crc_ok: Option<bool>,
    /// `ecc-file` or `augmented`.
    pub storage: &'static str,
}

pub(crate) fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}
fn le64(b: &[u8], at: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(a)
}
pub(crate) fn hexs(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Parse and check a 4096-byte header.
pub fn parse_header(b: &[u8], storage: &'static str) -> Result<DvdHeader, Error> {
    if b.len() < 4096 || &b[..12] != COOKIE {
        return Err(Error::Corrupt("no dvdisaster header".into()));
    }
    let method = String::from_utf8_lossy(&b[12..16]).into_owned();
    let mut flags = [0u8; 4];
    flags.copy_from_slice(&b[16..20]);
    let self_crc = le32(b, 96);
    let self_crc_ok = if method == "RS01" {
        None
    } else {
        let mut c = b[..4096].to_vec();
        c[96..100].copy_from_slice(&SELF_CRC_SEED.to_le_bytes());
        Some(crc32_dvdisaster(&c) == self_crc)
    };
    let h = DvdHeader {
        method,
        method_flags: flags,
        medium_fp: hexs(&b[20..36]),
        medium_sum: hexs(&b[36..52]),
        ecc_sum: hexs(&b[52..68]),
        sectors: le64(b, 68),
        data_bytes: le32(b, 76),
        ecc_bytes: le32(b, 80),
        creator_version: le32(b, 84) as i32,
        needed_version: le32(b, 88) as i32,
        fp_sector: le32(b, 92) as i32,
        in_last: le32(b, 116),
        sectors_per_layer: le64(b, 120),
        crc_sum: hexs(&b[100..116]),
        sectors_added_by_ecc: le64(b, 128),
        self_crc_ok,
        storage,
    };
    if h.self_crc_ok == Some(false) {
        return Err(Error::Corrupt("dvdisaster header checksum mismatch".into()));
    }
    match h.method.as_str() {
        "RS01" | "RS02" | "RS03" => {}
        m => return Err(Error::Unsupported(format!("dvdisaster method '{m}'"))),
    }
    if h.data_bytes + h.ecc_bytes != 255 || !(1..=254).contains(&h.ecc_bytes) {
        return Err(Error::Corrupt("dvdisaster header: layer counts".into()));
    }
    if h.sectors == 0 || h.sectors > MAX_SECTORS || h.in_last > 2048 {
        return Err(Error::Corrupt("dvdisaster header: image size".into()));
    }
    if h.method == "RS03" {
        let n = u64::from(h.data_bytes) - 1;
        let extra = if storage == "augmented" { 2 } else { 0 };
        if h.sectors_per_layer == 0
            || n == 0
            || h.sectors_per_layer > MAX_SECTORS
            || n * h.sectors_per_layer < h.sectors + extra
        {
            return Err(Error::Corrupt("dvdisaster header: layer size".into()));
        }
    }
    Ok(h)
}

/// How the codec lays out the rows.
#[derive(Debug, Clone)]
enum Layout {
    Rs01 {
        /// Layer size in sectors.
        ls: u64,
        /// File offset of the parity bytes.
        parity_off: u64,
    },
    Rs03 {
        ls: u64,
        /// Sector offset of the CRC layer in `file` (ecc file: 2; augmented:
        /// n * ls).
        crc_sector: u64,
        /// Sector offset of ecc layer 0.
        ecc_sector: u64,
        /// Data sectors beyond the image are padding that is not stored (ecc
        /// file).
        virtual_padding: bool,
    },
}

/// dvdisaster ECC data opened for use.
pub struct Dvd {
    /// The header.
    pub header: DvdHeader,
    file: File,
    file_len: u64,
    layout: Layout,
    /// Data layers (excluding the RS03 CRC layer).
    n_data: usize,
    m: usize,
    /// CRC per data sector (`None` = unknown), indexed by data sector.
    crcs: Vec<Option<u32>>,
    /// RS03: CRC sectors that failed their self check.
    bad_crc_sectors: Bitmap,
}

/// Open a dvdisaster ecc file (`ecc`) or, with `ecc == None`, an RS03 augmented
/// image.
pub fn open(image: &Path, ecc: Option<&Path>) -> Result<Dvd, Error> {
    let (file, file_len, storage, hdr_off) = match ecc {
        Some(e) => {
            let (f, l) = open_input("ecc file", e)?;
            (f, l, "ecc-file", 0u64)
        }
        None => {
            let (f, l) = open_input("image", image)?;
            let off = find_rs03_header(&f, l)
                .ok_or_else(|| Error::NotFound("no dvdisaster RS03 header in the image".into()))?;
            (f, l, "augmented", off)
        }
    };
    let mut hb = vec![0u8; 4096];
    let got = read_full_at(&file, &mut hb, hdr_off).map_err(|e| Error::Io(e.to_string()))?;
    if got < 4096 {
        return Err(Error::Corrupt("dvdisaster header truncated".into()));
    }
    let header = parse_header(&hb, storage)?;
    if header.method == "RS02" {
        return Err(Error::Unsupported(
            "dvdisaster RS02 data lives inside the augmented image; verify or repair the image \
             itself (without --ecc)"
                .into(),
        ));
    }
    let m = header.ecc_bytes as usize;
    let s = header.sectors;
    let (layout, n_data) = if header.method == "RS01" {
        if storage != "ecc-file" {
            return Err(Error::Invalid("RS01 exists only as an ecc file".into()));
        }
        let k = 255 - m;
        let ls = s.div_ceil(k as u64);
        let parity_off = 4096 + 4 * s;
        if file_len < parity_off {
            return Err(Error::Corrupt(
                "RS01 ecc file truncated in its CRC section".into(),
            ));
        }
        (Layout::Rs01 { ls, parity_off }, k)
    } else {
        let ls = header.sectors_per_layer;
        let n = header.data_bytes as usize - 1;
        let lay = if storage == "augmented" {
            Layout::Rs03 {
                ls,
                crc_sector: n as u64 * ls,
                ecc_sector: (n as u64 + 1) * ls,
                virtual_padding: false,
            }
        } else {
            Layout::Rs03 {
                ls,
                crc_sector: 2,
                ecc_sector: 2 + ls,
                virtual_padding: true,
            }
        };
        let crc_sector = match lay {
            Layout::Rs03 { crc_sector, .. } => crc_sector,
            Layout::Rs01 { .. } => 0,
        };
        if file_len < (crc_sector + ls) * SECTOR as u64 {
            return Err(Error::Corrupt(
                "dvdisaster data truncated in its CRC layer".into(),
            ));
        }
        (lay, n)
    };
    let mut d = Dvd {
        header,
        file,
        file_len,
        layout,
        n_data,
        m,
        crcs: Vec::new(),
        bad_crc_sectors: Bitmap::new(0),
    };
    d.load_crcs()?;
    Ok(d)
}

fn find_rs03_header(f: &File, len: u64) -> Option<u64> {
    let blocks = len / SECTOR as u64;
    let mut cands = Vec::new();
    if let Some(n) = crate::augmented::iso_volume_blocks(f) {
        cands.extend([n, n + 1, n + 150, n + 151]);
    }
    let ok = |b: u64| {
        let mut h = vec![0u8; 4096];
        matches!(read_full_at(f, &mut h, b * SECTOR as u64), Ok(4096))
            && parse_header(&h, "augmented").is_ok_and(|x| x.method == "RS03")
    };
    if let Some(b) = cands.into_iter().find(|&b| b + 1 < blocks && ok(b)) {
        return Some(b * SECTOR as u64);
    }
    // Scan for the cookie.
    let mut buf = vec![0u8; 1 << 20];
    let mut off = 0u64;
    while off < len {
        let n = read_full_at(f, &mut buf, off).ok()?;
        if n == 0 {
            break;
        }
        for at in (0..n).step_by(SECTOR) {
            if n - at >= 16 && &buf[at..at + 12] == COOKIE && &buf[at + 12..at + 16] == b"RS03" {
                let b = (off + at as u64) / SECTOR as u64;
                if ok(b) {
                    return Some(b * SECTOR as u64);
                }
            }
        }
        off += n as u64;
    }
    None
}

impl Dvd {
    fn ls(&self) -> u64 {
        match self.layout {
            Layout::Rs01 { ls, .. } | Layout::Rs03 { ls, .. } => ls,
        }
    }

    /// Data symbols per codeword (RS03: data layers + the CRC layer).
    fn k(&self) -> usize {
        255 - self.m
    }

    fn load_crcs(&mut self) -> Result<(), Error> {
        let s = self.header.sectors;
        match self.layout {
            Layout::Rs01 { .. } => {
                let mut raw = vec![0u8; (4 * s) as usize];
                read_full_at(&self.file, &mut raw, 4096).map_err(|e| Error::Io(e.to_string()))?;
                self.crcs = raw
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| Some(le32(c, 0)))
                    .collect();
            }
            Layout::Rs03 { ls, crc_sector, .. } => {
                let n = self.n_data;
                self.crcs = vec![None; n * ls as usize];
                self.bad_crc_sectors = Bitmap::new(ls);
                let mut b = vec![0u8; SECTOR];
                for i in 0..ls {
                    let ok = matches!(
                        read_full_at(&self.file, &mut b, (crc_sector + i) * SECTOR as u64),
                        Ok(SECTOR)
                    ) && self.crc_block_ok(&b);
                    if !ok {
                        self.bad_crc_sectors.set(i);
                        continue;
                    }
                    // CRC sector i holds the CRCs of row (i + 1) mod ls.
                    let row = (i + 1) % ls;
                    for k in 0..n.min(256) {
                        self.crcs[(k as u64 * ls + row) as usize] = Some(le32(&b, 4 * k));
                    }
                }
            }
        }
        Ok(())
    }

    fn crc_block_ok(&self, b: &[u8]) -> bool {
        if &b[1024..1036] != COOKIE || &b[1036..1040] != b"RS03" {
            return false;
        }
        let mut c = b.to_vec();
        c[1120..1124].copy_from_slice(&SELF_CRC_SEED.to_le_bytes());
        crc32_dvdisaster(&c) == le32(b, 1120)
            && le64(b, 1088) == self.header.sectors
            && le64(b, 1112) == self.header.sectors_per_layer
    }

    /// Data sectors in the code's layers (RS03 includes header and padding
    /// sectors).
    fn data_sectors(&self) -> u64 {
        match self.layout {
            Layout::Rs01 { .. } => self.header.sectors,
            Layout::Rs03 { ls, .. } => self.n_data as u64 * ls,
        }
    }

    /// Whether data sector `i` is stored in the image file (and not virtual).
    fn stored(&self, i: u64) -> bool {
        match self.layout {
            Layout::Rs01 { .. } => i < self.header.sectors,
            Layout::Rs03 {
                virtual_padding, ..
            } => !virtual_padding || i < self.header.sectors,
        }
    }

    /// Bytes of the image this data sector holds (the last image sector may be
    /// short: `inLast`).
    fn sector_bytes(&self, i: u64) -> usize {
        if i + 1 == self.header.sectors && self.header.in_last != 0 {
            self.header.in_last as usize
        } else {
            SECTOR
        }
    }

    /// The `m` parity blocks of row `r`, laid out back to back. Returns the
    /// parity positions to treat as erasures: not in the file, marked unread by
    /// `file_bad` (augmented images), or (RS03) all zero, which genuine parity
    /// practically never is but a zero-filled unreadable sector is.
    fn read_parity(&self, r: u64, out: &mut [u8], file_bad: Option<&Bitmap>) -> Vec<usize> {
        let m = self.m;
        let mut erased = Vec::new();
        match self.layout {
            Layout::Rs01 { parity_off, .. } => {
                let mut raw = vec![0u8; SECTOR * m];
                let off = parity_off + r * (SECTOR * m) as u64;
                let got = read_full_at(&self.file, &mut raw, off).unwrap_or(0);
                for x in 0..SECTOR {
                    for q in 0..m {
                        out[q * SECTOR + x] = raw[x * m + q];
                    }
                }
                if got < raw.len() {
                    // Parity of ecc block x, byte q, is at x * m + q.
                    let first_missing = got / m;
                    if first_missing < SECTOR {
                        erased.extend(0..m);
                    }
                }
            }
            Layout::Rs03 { ls, ecc_sector, .. } => {
                for q in 0..m {
                    let sector = ecc_sector + q as u64 * ls + r;
                    let blk = &mut out[q * SECTOR..(q + 1) * SECTOR];
                    let ok = matches!(
                        read_full_at(&self.file, blk, sector * SECTOR as u64),
                        Ok(SECTOR)
                    );
                    if !ok || file_bad.is_some_and(|b| b.get(sector)) || blk.iter().all(|&x| x == 0)
                    {
                        erased.push(q);
                    }
                }
            }
        }
        erased
    }

    /// Sectors of the file a mapfile marks unread (augmented images only).
    fn file_erasures(&self, map: Option<&Mapfile>) -> Option<Bitmap> {
        if self.header.storage != "augmented" {
            return None;
        }
        let map = map?;
        let sectors = self.file_len.div_ceil(SECTOR as u64);
        Some(erasures_from_mapfile(
            map,
            SECTOR as u64,
            sectors,
            sectors * SECTOR as u64,
            0,
        ))
    }
}

/// The result of a dvdisaster verify.
#[derive(Debug, Clone, Serialize)]
pub struct DvdVerifyReport {
    /// The header.
    pub header: DvdHeader,
    /// The image.
    pub image: String,
    /// Image sectors.
    pub sectors: u64,
    /// Sectors whose CRC matches.
    pub good: u64,
    /// CRC mismatch.
    pub damaged: u64,
    /// Beyond the end of the image file.
    pub missing: u64,
    /// Unread per the mapfile.
    pub unread: u64,
    /// Without a CRC (RS03 CRC sector lost).
    pub unverified: u64,
    /// Damaged sectors as `[first, end)` (at most 1000 ranges).
    pub damaged_ranges: Vec<[u64; 2]>,
    /// Rows with damage.
    pub damaged_rows: u64,
    /// Rows with more erasures than roots.
    pub unrepairable_rows: u64,
    /// Damaged sectors in repairable rows.
    pub repairable: u64,
    /// Damaged sectors in unrepairable rows.
    pub unrepairable: u64,
    /// RS03: CRC layer sectors damaged.
    pub crc_sectors_damaged: u64,
    /// The image MD5 (when recorded and every sector is present): matches?
    pub md5_ok: Option<bool>,
    /// RS01: the ecc file's own MD5 matches?
    pub ecc_md5_ok: Option<bool>,
    /// `good`, `repairable`, `partly-repairable`, `unrepairable`.
    pub status: &'static str,
    /// RS02: the image layout.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rs02_layout: Option<crate::rs02::Layout>,
    /// RS02: parity sectors damaged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parity_sectors_damaged: Option<u64>,
    /// RS02: header sectors (first header and copies) damaged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub header_sectors_damaged: Option<u64>,
    /// RS02: the CRC sectors match their recorded MD5.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crc_md5_ok: Option<bool>,
}

struct DvdScan {
    bad: Bitmap,
    unknown: Bitmap,
    damaged: u64,
    missing: u64,
    unread: u64,
}

fn scan(
    d: &Dvd,
    img: &File,
    img_len: u64,
    map: Option<&Mapfile>,
    ctl: &Control,
) -> Result<DvdScan, Error> {
    let total = d.data_sectors();
    let s = d.header.sectors;
    let map_bad = map.map(|m| {
        if d.header.storage == "augmented" {
            erasures_from_mapfile(m, SECTOR as u64, total, total * SECTOR as u64, 0)
        } else {
            let bytes = (s - 1) * SECTOR as u64 + d.sector_bytes(s - 1) as u64;
            erasures_from_mapfile(m, SECTOR as u64, total.min(s), bytes, 0)
        }
    });
    let chunk = 4096u64;
    let jobs = total.div_ceil(chunk);
    let next = AtomicU64::new(0);
    let counter = Counter::new(*ctl, "scan", "bytes", total * SECTOR as u64);
    type Flags = Vec<(u64, u8)>;
    let parts: Vec<Result<Flags, Error>> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..ctl.workers().min(jobs.max(1) as usize))
            .map(|_| {
                sc.spawn(|| -> Result<Flags, Error> {
                    let mut buf = vec![0u8; chunk as usize * SECTOR];
                    let mut out = Vec::new();
                    loop {
                        ctl.check()?;
                        let j = next.fetch_add(1, Ordering::Relaxed);
                        if j >= jobs {
                            return Ok(out);
                        }
                        let a = j * chunk;
                        let e = (a + chunk).min(total);
                        let n = ((e - a) as usize) * SECTOR;
                        let got = read_full_at(img, &mut buf[..n], a * SECTOR as u64)
                            .map_err(|e| Error::Io(format!("cannot read the image: {e}")))?;
                        for i in a..e {
                            if !d.stored(i) {
                                continue;
                            }
                            let o = ((i - a) as usize) * SECTOR;
                            let sb = d.sector_bytes(i);
                            let flag = if o + sb > got || (i * SECTOR as u64 + sb as u64) > img_len
                            {
                                1
                            } else if map_bad.as_ref().is_some_and(|m| m.get(i)) {
                                2
                            } else {
                                // dvdisaster checksums the zero-padded sector.
                                let mut tmp;
                                let blk = if sb < SECTOR {
                                    tmp = buf[o..o + SECTOR].to_vec();
                                    tmp[sb..].fill(0);
                                    &tmp[..]
                                } else {
                                    &buf[o..o + SECTOR]
                                };
                                match d.crcs.get(i as usize).copied().flatten() {
                                    Some(c) if c == crc32_dvdisaster(blk) => 0,
                                    Some(_) => 3,
                                    None => 4,
                                }
                            };
                            if flag != 0 {
                                out.push((i, flag));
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
    let mut r = DvdScan {
        bad: Bitmap::new(total),
        unknown: Bitmap::new(total),
        damaged: 0,
        missing: 0,
        unread: 0,
    };
    for p in parts {
        for (i, f) in p? {
            match f {
                1 => r.missing += 1,
                2 => r.unread += 1,
                3 => r.damaged += 1,
                _ => {
                    r.unknown.set(i);
                    continue;
                }
            }
            r.bad.set(i);
        }
    }
    Ok(r)
}

/// Erasures per row: bad stored sectors, plus (RS03 ecc file) virtual padding
/// and damaged CRC sectors.
fn row_counts(d: &Dvd, sc: &DvdScan) -> Vec<u16> {
    let ls = d.ls();
    let mut rows = vec![0u16; ls as usize];
    for i in sc.bad.iter() {
        rows[(i % ls) as usize] += 1;
    }
    let mut out = rows.clone();
    for (r, v) in out.iter_mut().enumerate() {
        if *v == 0 {
            continue;
        }
        let r = r as u64;
        for k in 0..d.n_data {
            let i = k as u64 * ls + r;
            if i < d.data_sectors() && !d.stored(i) {
                *v += 1;
            }
        }
        if d.bad_crc_sectors.get(r) {
            *v += 1;
        }
    }
    out
}

fn md5_file(f: &File, off: u64, len: u64) -> Result<[u8; 16], Error> {
    let mut h = Md5::new();
    let mut buf = vec![0u8; 4 << 20];
    let mut at = 0u64;
    while at < len {
        let n = (len - at).min(buf.len() as u64) as usize;
        let got = read_full_at(f, &mut buf[..n], off + at).map_err(|e| Error::Io(e.to_string()))?;
        h.update(&buf[..got]);
        if got < n {
            break;
        }
        at += n as u64;
    }
    Ok(h.finalize().into())
}

fn image_bytes(d: &Dvd) -> u64 {
    let s = d.header.sectors;
    (s - 1) * SECTOR as u64 + d.sector_bytes(s - 1) as u64
}

fn verify_report(
    d: &Dvd,
    image: &Path,
    img: &File,
    sc: &DvdScan,
) -> Result<DvdVerifyReport, Error> {
    let rows = row_counts(d, sc);
    let m = d.m as u64;
    let ls = d.ls();
    let s = d.header.sectors;
    let mut unrep = 0;
    let mut ranges: Vec<[u64; 2]> = Vec::new();
    for i in sc.bad.iter() {
        if u64::from(rows[(i % ls) as usize]) > m {
            unrep += 1;
        }
        match ranges.last_mut() {
            Some(r) if r[1] == i => r[1] += 1,
            _ => ranges.push([i, i + 1]),
        }
    }
    ranges.truncate(MAX_LISTED_RANGES);
    let bad = sc.bad.count();
    let unknown = sc.unknown.count();
    let image_sectors_bad = sc.bad.iter().filter(|&i| i < s).count() as u64;
    let md5_ok = if bad == 0 && (d.header.method == "RS01" || d.header.method_flags[0] & 1 != 0) {
        let sum = md5_file(img, 0, image_bytes(d))?;
        Some(hexs(&sum) == d.header.medium_sum)
    } else {
        None
    };
    let ecc_md5_ok = if d.header.method == "RS01" {
        Some(hexs(&md5_file(&d.file, 4096, d.file_len.saturating_sub(4096))?) == d.header.ecc_sum)
    } else {
        None
    };
    let status = if bad == 0 && unknown == 0 && md5_ok != Some(false) {
        "good"
    } else if bad == 0 {
        "unverified"
    } else if unrep == 0 {
        "repairable"
    } else if unrep < bad {
        "partly-repairable"
    } else {
        "unrepairable"
    };
    Ok(DvdVerifyReport {
        header: d.header.clone(),
        image: image.display().to_string(),
        sectors: s,
        good: d.data_sectors().min(s)
            - image_sectors_bad
            - sc.unknown.iter().filter(|&i| i < s).count() as u64,
        damaged: sc.damaged,
        missing: sc.missing,
        unread: sc.unread,
        unverified: unknown,
        damaged_ranges: ranges,
        damaged_rows: rows.iter().filter(|&&v| v > 0).count() as u64,
        unrepairable_rows: rows.iter().filter(|&&v| u64::from(v) > m).count() as u64,
        repairable: bad - unrep,
        unrepairable: unrep,
        crc_sectors_damaged: d.bad_crc_sectors.count(),
        md5_ok,
        ecc_md5_ok,
        status,
        rs02_layout: None,
        parity_sectors_damaged: None,
        header_sectors_damaged: None,
        crc_md5_ok: None,
    })
}

/// Verify an image with a dvdisaster ecc file (`ecc`), or an RS03 augmented
/// image (`ecc` is the image itself or `None`).
pub fn verify(
    image: &Path,
    ecc: Option<&Path>,
    map: Option<&Mapfile>,
    ctl: &Control,
) -> Result<DvdVerifyReport, Error> {
    let d = open(image, ecc)?;
    let (img, len) = open_input("image", image)?;
    let sc = scan(&d, &img, len, map, ctl)?;
    verify_report(&d, image, &img, &sc)
}

/// The result of a dvdisaster repair.
#[derive(Debug, Clone, Serialize)]
pub struct DvdRepairReport {
    /// Before.
    pub before: DvdVerifyReport,
    /// Output.
    pub output: String,
    /// Image sectors repaired.
    pub repaired: u64,
    /// Image sectors still damaged.
    pub unrepaired: u64,
    /// Why (ranges).
    pub failures: Vec<Failure>,
    /// After a complete repair: the image MD5 matches (when recorded).
    pub md5_ok: Option<bool>,
    /// `repaired`, `partly-repaired`, `nothing-to-do`, `failed`.
    pub status: &'static str,
    /// RS02: CRC, parity and header sectors restored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ecc_area_repaired: Option<u64>,
    /// Repaired image sectors (`RepairOutput::Collect`, RS02 only).
    #[serde(skip)]
    pub blocks: Vec<(u64, Vec<u8>)>,
}

/// Repair an image with a dvdisaster ecc file.
pub fn repair(
    image: &Path,
    ecc: Option<&Path>,
    map: Option<&Mapfile>,
    out: &RepairOutput,
    ctl: &Control,
) -> Result<DvdRepairReport, Error> {
    let d = open(image, ecc)?;
    let (img, len) = open_input("image", image)?;
    let sc = scan(&d, &img, len, map, ctl)?;
    let before = verify_report(&d, image, &img, &sc)?;
    let s = d.header.sectors;
    let total_bytes = image_bytes(&d);
    let mut newfile = None;
    let out_file: File = match out {
        RepairOutput::NewFile { path, overwrite } => {
            let nf = NewFile::create(path, *overwrite)?;
            crate::io::file_digest(&img, 0, len, Some(&nf.file), ctl)?;
            if len < total_bytes {
                nf.file
                    .set_len(total_bytes)
                    .map_err(|e| Error::Io(e.to_string()))?;
            }
            let f = nf.file.try_clone().map_err(|e| Error::Io(e.to_string()))?;
            newfile = Some(nf);
            f
        }
        RepairOutput::InPlace => OpenOptions::new()
            .read(true)
            .write(true)
            .open(image)
            .map_err(|e| Error::Io(format!("cannot open {} for writing: {e}", image.display())))?,
        RepairOutput::Collect => {
            return Err(Error::Invalid(
                "dvdisaster repair writes an image file".into(),
            ))
        }
    };
    let code = Code::new(d.k(), d.m).ok_or_else(|| Error::Invalid("bad code".into()))?;
    let file_bad = d.file_erasures(map);
    let ls = d.ls();
    let rows: Vec<u64> = {
        let mut has = Bitmap::new(ls);
        for i in sc.bad.iter() {
            has.set(i % ls);
        }
        has.iter().collect()
    };
    let next = AtomicU64::new(0);
    let counter = Counter::new(*ctl, "repair", "rows", rows.len() as u64);
    type Res = (u64, Vec<(u64, &'static str)>);
    let results: Vec<Result<Res, Error>> = std::thread::scope(|scope| {
        let hs: Vec<_> = (0..ctl.workers().min(rows.len().max(1)))
            .map(|_| {
                scope.spawn(|| -> Result<Res, Error> {
                    let mut fixed = 0u64;
                    let mut failed = Vec::new();
                    let mut row = vec![0u8; 255 * SECTOR];
                    loop {
                        ctl.check()?;
                        let ti = next.fetch_add(1, Ordering::Relaxed) as usize;
                        if ti >= rows.len() {
                            return Ok((fixed, failed));
                        }
                        let r = rows[ti];
                        let mut erased = Vec::new();
                        let mut targets = Vec::new();
                        for t in 0..d.n_data {
                            let i = t as u64 * ls + r;
                            let blk = &mut row[t * SECTOR..(t + 1) * SECTOR];
                            blk.fill(0);
                            if i >= d.data_sectors() {
                                continue;
                            }
                            if !d.stored(i) {
                                erased.push(t);
                                continue;
                            }
                            if sc.bad.get(i) {
                                erased.push(t);
                                targets.push((t, i));
                                continue;
                            }
                            let sb = d.sector_bytes(i);
                            let got = read_full_at(&img, &mut blk[..sb], i * SECTOR as u64)
                                .map_err(|e| Error::Io(e.to_string()))?;
                            if got < sb {
                                erased.push(t);
                                targets.push((t, i));
                            }
                        }
                        let mut pos = d.n_data;
                        if let Layout::Rs03 { crc_sector, .. } = d.layout {
                            let blk = &mut row[pos * SECTOR..(pos + 1) * SECTOR];
                            let ok = matches!(
                                read_full_at(&d.file, blk, (crc_sector + r) * SECTOR as u64),
                                Ok(SECTOR)
                            ) && !d.bad_crc_sectors.get(r)
                                && !file_bad.as_ref().is_some_and(|b| b.get(crc_sector + r));
                            if !ok {
                                erased.push(pos);
                            }
                            pos += 1;
                        }
                        let par = &mut row[pos * SECTOR..(pos + d.m) * SECTOR];
                        for q in d.read_parity(r, par, file_bad.as_ref()) {
                            erased.push(pos + q);
                        }
                        let bad: Vec<u64> = targets.iter().map(|x| x.1).collect();
                        let mut fail =
                            |why| failed.extend(bad.iter().filter(|&&i| i < s).map(|&i| (i, why)));
                        let Some(solver) = code.solver(&erased, 4) else {
                            fail("too-many-erasures");
                            counter.add(1);
                            continue;
                        };
                        if !code.solve(&solver, &mut row, SECTOR) {
                            fail("inconsistent");
                            counter.add(1);
                            continue;
                        }
                        // Every decoded data sector (and virtual padding) must match
                        // its CRC.
                        let mut ok = true;
                        let mut unconfirmed = false;
                        for &t in &erased {
                            if t >= d.n_data {
                                continue;
                            }
                            let i = t as u64 * ls + r;
                            let blk = &row[t * SECTOR..(t + 1) * SECTOR];
                            match d.crcs.get(i as usize).copied().flatten() {
                                Some(c) => ok &= c == crc32_dvdisaster(blk),
                                None => unconfirmed |= solver.checks() == 0,
                            }
                            let sb = d.sector_bytes(i);
                            ok &= blk[sb..].iter().all(|&x| x == 0) || !d.stored(i);
                        }
                        if !ok {
                            fail("checksum-mismatch");
                            counter.add(1);
                            continue;
                        }
                        if unconfirmed {
                            fail("unconfirmed");
                            counter.add(1);
                            continue;
                        }
                        for &(t, i) in &targets {
                            let sb = d.sector_bytes(i);
                            write_full_at(
                                &out_file,
                                &row[t * SECTOR..t * SECTOR + sb],
                                i * SECTOR as u64,
                            )
                            .map_err(|e| Error::Io(format!("cannot write the output: {e}")))?;
                            if i < s {
                                fixed += 1;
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
    let mut repaired = 0;
    let mut fails = Vec::new();
    for r in results {
        let (f, b) = r?;
        repaired += f;
        fails.extend(b);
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
    let bad_image = sc.bad.iter().filter(|&i| i < s).count() as u64;
    let unrepaired = bad_image - repaired;
    let md5_ok = if unrepaired == 0
        && bad_image > 0
        && (d.header.method == "RS01" || d.header.method_flags[0] & 1 != 0)
    {
        Some(hexs(&md5_file(&out_file, 0, total_bytes)?) == d.header.medium_sum)
    } else {
        None
    };
    if md5_ok == Some(false) {
        drop(newfile);
        return Err(Error::Corrupt(
            "the repaired image does not match the MD5 recorded by dvdisaster; nothing was written"
                .into(),
        ));
    }
    ctl.check()?;
    let output = match (out, newfile) {
        (RepairOutput::NewFile { path, .. }, Some(nf)) => {
            nf.commit()?;
            path.display().to_string()
        }
        _ => {
            out_file.sync_all().map_err(|e| Error::Io(e.to_string()))?;
            image.display().to_string()
        }
    };
    let status = if bad_image == 0 {
        "nothing-to-do"
    } else if unrepaired == 0 {
        "repaired"
    } else if repaired > 0 {
        "partly-repaired"
    } else {
        "failed"
    };
    Ok(DvdRepairReport {
        before,
        output,
        repaired,
        unrepaired,
        failures,
        md5_ok,
        status,
        ecc_area_repaired: None,
        blocks: Vec::new(),
    })
}

/// Read the header of a dvdisaster ecc file or RS03 augmented image.
pub fn info(path: &Path) -> Result<DvdHeader, Error> {
    let (f, _) = open_input("file", path)?;
    let mut hb = vec![0u8; 4096];
    read_full_at(&f, &mut hb, 0).map_err(|e| Error::Io(e.to_string()))?;
    parse_header(&hb, "ecc-file")
}

/// Human-readable header.
pub fn render_info(h: &DvdHeader) -> String {
    let mut s = String::new();
    let mut l = |k: &str, v: String| s.push_str(&format!("{:<22}{v}\n", format!("{k}:")));
    l("format", format!("dvdisaster {} ({})", h.method, h.storage));
    l("protects", format!("{} sectors", h.sectors));
    l(
        "redundancy",
        format!(
            "{} roots, {:.1} %",
            h.ecc_bytes,
            f64::from(h.ecc_bytes) * 100.0 / f64::from(h.data_bytes)
        ),
    );
    if h.method == "RS03" {
        l("layer size", format!("{} sectors", h.sectors_per_layer));
    }
    if h.method == "RS02" {
        if let Some(lay) = crate::rs02::Layout::new(h.sectors, h.ecc_bytes as usize) {
            l(
                "layers",
                format!(
                    "{} data + {} parity, {} sectors each",
                    lay.data_layers, lay.roots, lay.layer_size
                ),
            );
            l(
                "added sectors",
                format!(
                    "{} (CRC {}, parity {}, {} header copies)",
                    lay.added_sectors,
                    lay.crc_sectors,
                    lay.ecc_sectors,
                    lay.copies + 1
                ),
            );
            l("image size", format!("{} sectors", lay.total_sectors()));
        }
    }
    l(
        "image md5",
        if h.medium_sum.chars().all(|c| c == '0') {
            "not recorded".into()
        } else {
            h.medium_sum.clone()
        },
    );
    let v = h.creator_version;
    l(
        "creator version",
        format!("{}.{}.{}", v / 10000, v / 100 % 100, v % 100),
    );
    s
}

fn ranges(v: &[[u64; 2]]) -> String {
    let mut s: Vec<String> = v
        .iter()
        .take(8)
        .map(|r| {
            if r[1] - r[0] == 1 {
                r[0].to_string()
            } else {
                format!("{}-{}", r[0], r[1] - 1)
            }
        })
        .collect();
    if v.len() > 8 {
        s.push("...".into());
    }
    s.join(", ")
}

/// Human-readable verify report.
pub fn render_verify(r: &DvdVerifyReport) -> String {
    let mut s = String::new();
    let mut l = |k: &str, v: String| s.push_str(&format!("{:<22}{v}\n", format!("{k}:")));
    l("image", r.image.clone());
    l(
        "ECC data",
        format!(
            "dvdisaster {} ({}), {} roots",
            r.header.method, r.header.storage, r.header.ecc_bytes
        ),
    );
    l("status", r.status.into());
    l("sectors", format!("{} good of {}", r.good, r.sectors));
    if r.damaged + r.missing + r.unread > 0 {
        l(
            "damaged",
            format!(
                "{} CRC errors, {} missing, {} unread (mapfile)",
                r.damaged, r.missing, r.unread
            ),
        );
        l("damaged sectors", ranges(&r.damaged_ranges));
        l("repairable", format!("{} sectors", r.repairable));
        if r.unrepairable > 0 {
            l("NOT repairable", format!("{} sectors", r.unrepairable));
        }
    }
    if r.unverified > 0 {
        l(
            "unverified",
            format!("{} sectors (CRC layer damaged)", r.unverified),
        );
    }
    if let Some(ok) = r.md5_ok {
        l(
            "image md5",
            if ok {
                "matches".into()
            } else {
                "DIFFERS".into()
            },
        );
    }
    let rs02 = r.rs02_layout.is_some();
    if let Some(ok) = r.ecc_md5_ok {
        l(
            if rs02 { "parity md5" } else { "ecc file md5" },
            match (ok, rs02) {
                (true, _) => "matches".into(),
                (false, false) => "DIFFERS: the ecc file is damaged".into(),
                (false, true) => "DIFFERS: the parity is damaged (repair restores it)".into(),
            },
        );
    }
    if rs02 {
        let n = r.crc_sectors_damaged
            + r.parity_sectors_damaged.unwrap_or(0)
            + r.header_sectors_damaged.unwrap_or(0);
        if n > 0 {
            l(
                "ECC area damaged",
                format!(
                    "{} CRC, {} parity, {} header sectors",
                    r.crc_sectors_damaged,
                    r.parity_sectors_damaged.unwrap_or(0),
                    r.header_sectors_damaged.unwrap_or(0)
                ),
            );
        }
    }
    s
}

/// Human-readable repair report.
pub fn render_repair(r: &DvdRepairReport) -> String {
    let mut s = render_verify(&r.before);
    s.push_str("-- repair\n");
    let mut l = |k: &str, v: String| s.push_str(&format!("{:<22}{v}\n", format!("{k}:")));
    l("result", r.status.into());
    l("output", r.output.clone());
    l("repaired", format!("{} sectors", r.repaired));
    if r.unrepaired > 0 {
        l("NOT repaired", format!("{} sectors", r.unrepaired));
    }
    if let Some(n) = r.ecc_area_repaired.filter(|&n| n > 0) {
        l("ECC area restored", format!("{n} sectors"));
    }
    if let Some(ok) = r.md5_ok {
        l(
            "image md5",
            if ok {
                "matches: restored exactly".into()
            } else {
                "DIFFERS".into()
            },
        );
    }
    s
}
