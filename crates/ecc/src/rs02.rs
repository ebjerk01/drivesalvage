// SPDX-License-Identifier: GPL-3.0-or-later
//! dvdisaster RS02 augmented images: find, verify, repair and create.
//!
//! An RS02 image is the ISO image followed by a 4096-byte ecc header, the
//! CRC32 of every ISO sector, and `k` parity layers interleaved with copies of
//! the header at multiples of `2^p`. The 255 "layers" (the protected sectors cut
//! into `n = 255 - k` data layers of `layer size` sectors, then the `k` parity
//! layers) give one RS(255, n) codeword per byte position of every layer row, so
//! a contiguous scratch costs each codeword few symbols. Every part of the image
//! can be rebuilt: ISO sectors, CRC sectors and parity by erasure decoding, the
//! headers from any intact copy.
//!
//! # Provenance
//!
//! Written from the public "dvdisaster Reed-Solomon Codec specification",
//! version 1.01 (<https://dvdisaster.jcea.es/downloads/codecs.pdf>): chapter 3
//! (RS02 physical and logical layout 3.1-3.2, layout calculation 3.3 and its
//! example 3.4, header search 3.5, sector addressing 3.6, checksum order 3.7,
//! encoding 3.8), appendix A (the EccHeader) and appendix C (the RS(255,k) code,
//! implemented in `rs.rs`). Facts the specification leaves open were observed
//! black-box on images that dvdisaster 0.79.10 (Ubuntu package) made from our
//! own generated ISO images, never from its source code:
//!
//! - the header-copy modulus `2^p` is never below 32 (`p >= 5`), also where the
//!   formula of section 3.3.1 gives less; a layout whose first header copy would
//!   lie beyond the parity is refused;
//! - the medium test of section 3.3.1 accepts an image that fills the medium
//!   exactly (augmented size `<=` capacity);
//! - header bytes 2048.. hold the CRC32s of layer row `first layer crc idx`
//!   (data layers in order, ISO sectors only), the rest is zero;
//! - every interleaved copy is the 4096-byte header, byte for byte;
//! - `eccSum` is the MD5 of the 16-byte MD5s of the ecc layers in order, each
//!   over its `layer size` sectors in row order; `crcSum` is the MD5 of all CRC
//!   sectors including the `GPL\0` filler; the sector "CRC32" is the zlib CRC-32
//!   without its final XOR (as for RS01/RS03, see `crc.rs`).
//!
//! What is our own: the damage model (an all-zero parity sector is suspect only
//! when `eccSum` fails; a CRC sector most of whose checksums disagree with
//! readable sectors is treated as lost), the repair order (rows, then the CRC
//! sectors they restored are reloaded and the newly checkable rows repaired
//! again, the bootstrap section 3.7 describes), re-encoding parity that fails
//! `eccSum` once the data is whole, and never writing a sector the code cannot
//! confirm.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use drivesalvage_image::Mapfile;
use md5::{Digest, Md5};
use serde::Serialize;

use crate::check::{Failure, RepairOutput, MAX_LISTED_RANGES};
use crate::crc::crc32_dvdisaster;
use crate::dvd::{hexs, le32, parse_header, DvdHeader, DvdRepairReport, DvdVerifyReport, COOKIE};
use crate::io::{
    erasures_from_mapfile, open_input, read_full_at, write_full_at, Bitmap, Control, Counter,
    NewFile,
};
use crate::rs::Code;
use crate::Error;

const SECTOR: usize = 2048;
const SB: u64 = SECTOR as u64;
/// Fewest roots dvdisaster accepts for RS02 (section 3.3.1).
pub const MIN_ROOTS: usize = 8;
/// Most roots (section 3.3.1).
pub const MAX_ROOTS: usize = 170;
/// Smallest header-copy exponent (observed).
const MIN_P: u32 = 5;
/// Images larger than this many sectors are treated as damage (16 TiB).
const MAX_SECTORS: u64 = 1 << 33;
const HEADER_LEN: usize = 4096;
const SELF_CRC_SEED: u32 = 0x004c_5047;
/// Version fields we write: the RS02 format level (dvdisaster 0.66), not a
/// claim to be dvdisaster.
const VERSION_FIELD: i32 = 6600;
/// Sectors per read in the scans.
const CHUNK: u64 = 2048;
/// Bytes of data held per encoder batch (all layers).
const BATCH_BYTES: usize = 48 << 20;

fn io(e: std::io::Error) -> Error {
    Error::Io(e.to_string())
}

fn zero(b: &[u8]) -> bool {
    b.iter().all(|&x| x == 0)
}

/// The RS02 layout of an augmented image (sections 3.3 and 3.6), in sectors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Layout {
    /// Sectors of the original image; the first ecc header is at this sector.
    pub image_sectors: u64,
    /// Roots (parity layers).
    pub roots: usize,
    /// Data layers, `255 - roots`.
    pub data_layers: usize,
    /// CRC sectors, from `image_sectors + 2`.
    pub crc_sectors: u64,
    /// Image, first header and CRC sectors: the data the parity protects.
    pub protected_sectors: u64,
    /// Sectors per layer (rows).
    pub layer_size: u64,
    /// Parity sectors, `roots * layer_size`.
    pub ecc_sectors: u64,
    /// Header copies sit at multiples of this (`2^p`).
    pub header_modulo: u64,
    /// The first interleaved header copy.
    pub first_copy: u64,
    /// Interleaved header copies.
    pub copies: u64,
    /// Sectors added to the image (`sectorsAddedByEcc`).
    pub added_sectors: u64,
}

/// What a sector of an augmented image holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    /// ISO image.
    Image,
    /// The first ecc header (2 sectors).
    Header,
    /// CRC sector (index in the CRC area).
    Crc(u64),
    /// Parity sector of a layer and row.
    Parity {
        /// Parity layer.
        layer: usize,
        /// Row.
        row: u64,
    },
    /// An interleaved header copy.
    HeaderCopy,
    /// Past the augmented image.
    Beyond,
}

impl Layout {
    /// The layout for an image of `image_sectors` with `roots` roots; `None` if
    /// no valid layout exists.
    pub fn new(image_sectors: u64, roots: usize) -> Option<Layout> {
        if image_sectors == 0 || image_sectors > MAX_SECTORS || !(1..=254).contains(&roots) {
            return None;
        }
        let n = 255 - roots;
        let crc = (4 * image_sectors).div_ceil(SB);
        let prot = image_sectors + 2 + crc;
        let ls = prot.div_ceil(n as u64);
        let ecc = roots as u64 * ls;
        // p = ceil(log2(ecc / 40)), at least 5.
        let mut p = MIN_P;
        while (40u64 << p) < ecc {
            p += 1;
        }
        let modulo = 1u64 << p;
        let first = prot.div_ceil(modulo) * modulo;
        if first > prot + ecc {
            return None;
        }
        let copies = (prot + ecc - first) / (modulo - 2) + 1;
        Some(Layout {
            image_sectors,
            roots,
            data_layers: n,
            crc_sectors: crc,
            protected_sectors: prot,
            layer_size: ls,
            ecc_sectors: ecc,
            header_modulo: modulo,
            first_copy: first,
            copies,
            added_sectors: 2 + crc + ecc + 2 * copies,
        })
    }

    /// Sectors of the augmented image.
    pub fn total_sectors(&self) -> u64 {
        self.image_sectors + self.added_sectors
    }

    /// Redundancy in percent of the data.
    pub fn redundancy_percent(&self) -> f64 {
        self.roots as f64 * 100.0 / self.data_layers as f64
    }

    /// Layer row of the first CRC sector (`first layer crc idx`).
    fn first_crc_row(&self) -> u64 {
        (self.image_sectors + 2) % self.layer_size
    }

    /// Sector of parity layer `layer`, row `row` (section 3.6).
    pub fn parity_sector(&self, layer: usize, row: u64) -> u64 {
        let idx = layer as u64 * self.layer_size + row;
        let prot = self.protected_sectors;
        let base = self.first_copy - prot;
        if idx < base {
            prot + idx
        } else {
            prot + idx + 2 * ((idx - base) / (self.header_modulo - 2)) + 2
        }
    }

    /// First sectors of the header and its copies.
    pub fn header_sectors(&self) -> impl Iterator<Item = u64> + '_ {
        std::iter::once(self.image_sectors)
            .chain((0..self.copies).map(|q| self.first_copy + q * self.header_modulo))
    }

    /// Whether a header may sit at sector `s`.
    pub fn is_header_sector(&self, s: u64) -> bool {
        s == self.image_sectors
            || (s >= self.first_copy
                && (s - self.first_copy).is_multiple_of(self.header_modulo)
                && (s - self.first_copy) / self.header_modulo < self.copies)
    }

    /// What sector `s` holds (section 3.6, reverse mapping).
    pub fn part(&self, s: u64) -> Part {
        let iso = self.image_sectors;
        let prot = self.protected_sectors;
        if s < iso {
            return Part::Image;
        }
        if s < iso + 2 {
            return Part::Header;
        }
        if s < prot {
            return Part::Crc(s - iso - 2);
        }
        if s >= self.total_sectors() {
            return Part::Beyond;
        }
        let idx = if s < self.first_copy {
            s - prot
        } else {
            let off = s - self.first_copy;
            if off % self.header_modulo < 2 {
                return Part::HeaderCopy;
            }
            (self.first_copy - prot)
                + (off / self.header_modulo) * (self.header_modulo - 2)
                + (off % self.header_modulo - 2)
        };
        if idx >= self.ecc_sectors {
            return Part::Beyond;
        }
        Part::Parity {
            layer: (idx / self.layer_size) as usize,
            row: idx % self.layer_size,
        }
    }

    /// Layer row of a protected sector.
    fn row_of(&self, s: u64) -> Option<u64> {
        match self.part(s) {
            Part::Image | Part::Crc(_) => Some(s % self.layer_size),
            Part::Parity { row, .. } => Some(row),
            _ => None,
        }
    }

    /// ISO sectors in layer row `y` (data layers `0..count`).
    fn crc_count(&self, y: u64) -> u64 {
        let q = self.image_sectors / self.layer_size;
        q + u64::from(y < self.image_sectors % self.layer_size)
    }

    /// Index of the first CRC entry of every row (section 3.7: rows from
    /// `first layer crc idx + 1` on, wrapping around).
    fn crc_row_start(&self) -> Vec<u64> {
        let ls = self.layer_size;
        let f = self.first_crc_row();
        let mut start = vec![0u64; ls as usize];
        let mut e = 0;
        for t in 1..=ls {
            let y = (f + t) % ls;
            start[y as usize] = e;
            e += self.crc_count(y);
        }
        start
    }
}

/// How a layout is chosen for [`create`].
#[derive(Debug, Clone, Copy, Default)]
pub struct Plan {
    /// The augmented image must fit this many sectors.
    pub capacity: Option<u64>,
    /// Exactly this many roots (else the most that fit `capacity`).
    pub roots: Option<usize>,
}

/// The layout for an image of `image_sectors` (section 3.3.1, 3.3.2).
pub fn plan(image_sectors: u64, p: Plan) -> Result<Layout, Error> {
    let fits = |l: &Layout| p.capacity.is_none_or(|c| l.total_sectors() <= c);
    if let Some(r) = p.roots {
        if !(MIN_ROOTS..=MAX_ROOTS).contains(&r) {
            return Err(Error::Invalid(format!(
                "RS02 takes {MIN_ROOTS} to {MAX_ROOTS} roots, not {r}"
            )));
        }
        let l = Layout::new(image_sectors, r)
            .ok_or_else(|| Error::Invalid("the image is too small for an RS02 layout".into()))?;
        if !fits(&l) {
            return Err(Error::Invalid(format!(
                "{r} roots need {} sectors; the medium holds {}",
                l.total_sectors(),
                p.capacity.unwrap_or(0)
            )));
        }
        return Ok(l);
    }
    let cap = p.capacity.ok_or_else(|| {
        Error::Invalid("RS02: give a medium capacity or a number of roots".into())
    })?;
    let prot = image_sectors + 2 + (4 * image_sectors).div_ceil(SB);
    let none = || {
        Error::Invalid(format!(
            "not enough space on the medium for RS02 data: {image_sectors} image sectors, \
             {cap} sectors capacity (at least {MIN_ROOTS} roots are needed)"
        ))
    };
    if prot >= cap {
        return Err(none());
    }
    let free = cap - prot;
    let mut k = ((255 * u128::from(free)) / u128::from(cap)).min(MAX_ROOTS as u128) as usize;
    while k >= MIN_ROOTS {
        if let Some(l) = Layout::new(image_sectors, k) {
            if fits(&l) {
                return Ok(l);
            }
        }
        k -= 1;
    }
    Err(none())
}

/// An RS02 image found and its header decoded.
#[derive(Debug, Clone)]
pub struct Rs02 {
    /// The header.
    pub header: DvdHeader,
    /// The 4096 header bytes.
    raw: Vec<u8>,
    /// The layout the header implies.
    pub layout: Layout,
    /// Sector where the header was found.
    pub found_at: u64,
}

/// A valid RS02 header for a header found at sector `s`.
fn accept(b: &[u8], s: u64) -> Option<Rs02> {
    if b.len() < HEADER_LEN || &b[..12] != COOKIE || &b[12..16] != b"RS02" {
        return None;
    }
    let h = parse_header(b, "augmented").ok()?;
    let l = Layout::new(h.sectors, h.ecc_bytes as usize)?;
    if h.data_bytes as usize != l.data_layers
        || (h.sectors_added_by_ecc != 0 && h.sectors_added_by_ecc != l.added_sectors)
        || !l.is_header_sector(s)
    {
        return None;
    }
    Some(Rs02 {
        header: h,
        raw: b[..HEADER_LEN].to_vec(),
        layout: l,
        found_at: s,
    })
}

enum Probe {
    Found(Box<Rs02>),
    Unreadable,
    Other,
}

fn probe(f: &File, sectors: u64, s: u64) -> Probe {
    if s + 2 > sectors {
        return Probe::Unreadable;
    }
    let mut b = vec![0u8; HEADER_LEN];
    match read_full_at(f, &mut b, s * SB) {
        Ok(HEADER_LEN) => {}
        _ => return Probe::Unreadable,
    }
    if zero(&b[..SECTOR]) {
        return Probe::Unreadable;
    }
    match accept(&b, s) {
        Some(r) => Probe::Found(Box::new(r)),
        None => Probe::Other,
    }
}

/// Find the RS02 header of an image file of `len` bytes: the ISO volume size
/// (and +150), then the power-of-two search of section 3.5 (zero-filled
/// sectors count as unreadable), then, with `scan`, every sector.
pub fn find(f: &File, len: u64, scan: bool) -> Option<Rs02> {
    let sectors = len / SB;
    if let Some(n) = crate::augmented::iso_volume_blocks(f) {
        for c in [n, n + 150] {
            if let Probe::Found(r) = probe(f, sectors, c) {
                return Some(*r);
            }
        }
    }
    if sectors >= 2 {
        let mut seen: HashMap<u64, bool> = HashMap::new();
        let mut p = 63 - sectors.leading_zeros();
        'outer: while p >= MIN_P {
            let step = 1u64 << p;
            let mut pos = sectors / step * step;
            while pos > 0 {
                let readable = match seen.get(&pos) {
                    Some(&r) => r,
                    None => match probe(f, sectors, pos) {
                        Probe::Found(r) => return Some(*r),
                        Probe::Unreadable => {
                            seen.insert(pos, false);
                            false
                        }
                        Probe::Other => {
                            seen.insert(pos, true);
                            true
                        }
                    },
                };
                if readable {
                    p -= 1;
                    continue 'outer;
                }
                pos -= step;
            }
            p -= 1;
        }
    }
    if !scan {
        return None;
    }
    let mut buf = vec![0u8; 1 << 20];
    let mut off = 0u64;
    while off < len {
        let n = read_full_at(f, &mut buf, off).ok()?;
        if n == 0 {
            break;
        }
        for at in (0..n).step_by(SECTOR) {
            if n - at >= 16 && &buf[at..at + 12] == COOKIE && &buf[at + 12..at + 16] == b"RS02" {
                if let Probe::Found(r) = probe(f, sectors, (off + at as u64) / SB) {
                    return Some(*r);
                }
            }
        }
        off += n as u64;
    }
    None
}

/// Find the RS02 data in an image file.
pub fn detect(image: &Path, scan: bool) -> Result<Rs02, Error> {
    let (f, len) = open_input("image", image)?;
    find(&f, len, scan)
        .ok_or_else(|| Error::NotFound("no dvdisaster RS02 header in the image".into()))
}

/// Where sectors are read from and repaired sectors go.
enum Store<'a> {
    /// A file (the input for verify; the output copy or the image in place).
    File(&'a File),
    /// The input, with repaired sectors kept in memory.
    Overlay {
        base: &'a File,
        patches: Mutex<HashMap<u64, Vec<u8>>>,
    },
}

impl Store<'_> {
    /// Read sectors from `s`; returns the bytes the image holds there.
    fn read(&self, s: u64, buf: &mut [u8]) -> Result<usize, Error> {
        match self {
            Store::File(f) => read_full_at(f, buf, s * SB).map_err(io),
            Store::Overlay { base, patches } => {
                let mut got = read_full_at(base, buf, s * SB).map_err(io)?;
                let p = patches.lock().unwrap_or_else(|e| e.into_inner());
                if !p.is_empty() {
                    for (k, c) in buf.chunks_mut(SECTOR).enumerate() {
                        if let Some(d) = p.get(&(s + k as u64)) {
                            c.copy_from_slice(&d[..c.len()]);
                            got = got.max(k * SECTOR + c.len());
                        }
                    }
                }
                Ok(got)
            }
        }
    }

    /// Write whole sectors at `s`.
    fn write(&self, s: u64, data: &[u8]) -> Result<(), Error> {
        match self {
            Store::File(f) => write_full_at(f, data, s * SB)
                .map_err(|e| Error::Io(format!("cannot write the output: {e}"))),
            Store::Overlay { patches, .. } => {
                let mut p = patches.lock().unwrap_or_else(|e| e.into_inner());
                for (k, c) in data.chunks(SECTOR).enumerate() {
                    p.insert(s + k as u64, c.to_vec());
                }
                Ok(())
            }
        }
    }
}

/// Run `job(i)` for `i` in `0..jobs` on the workers; results in order.
fn par<T: Send>(
    ctl: &Control,
    jobs: u64,
    job: impl Fn(u64) -> Result<T, Error> + Sync,
) -> Result<Vec<T>, Error> {
    let next = AtomicU64::new(0);
    let out: Mutex<Vec<(u64, T)>> = Mutex::new(Vec::new());
    let res: Vec<Result<(), Error>> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..ctl.workers().min(jobs.max(1) as usize))
            .map(|_| {
                sc.spawn(|| -> Result<(), Error> {
                    loop {
                        ctl.check()?;
                        let j = next.fetch_add(1, Ordering::Relaxed);
                        if j >= jobs {
                            return Ok(());
                        }
                        let v = job(j)?;
                        out.lock().unwrap_or_else(|e| e.into_inner()).push((j, v));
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
    for r in res {
        r?;
    }
    let mut v = out.into_inner().unwrap_or_else(|e| e.into_inner());
    v.sort_by_key(|x| x.0);
    Ok(v.into_iter().map(|x| x.1).collect())
}

/// What is known about every sector of the image.
struct State {
    lay: Layout,
    row_start: Vec<u64>,
    /// CRC per ISO sector, valid where `known`.
    crc: Vec<u32>,
    known: Bitmap,
    /// Erasures, over all sectors of the augmented image.
    bad: Bitmap,
    /// ISO sectors that are readable but have no CRC.
    unknown: Bitmap,
    /// ISO sectors whose CRC differs (for reclassification).
    mismatched: Vec<u64>,
    /// All-zero parity sectors (erasures only when eccSum fails).
    suspects: Vec<u64>,
    damaged: u64,
    missing: u64,
    unread: u64,
    crc_md5_ok: Option<bool>,
    ecc_md5_ok: Option<bool>,
}

impl State {
    fn new(lay: Layout) -> State {
        State {
            lay,
            row_start: lay.crc_row_start(),
            crc: vec![0; lay.image_sectors as usize],
            known: Bitmap::new(lay.image_sectors),
            bad: Bitmap::new(lay.total_sectors()),
            unknown: Bitmap::new(lay.image_sectors),
            mismatched: Vec::new(),
            suspects: Vec::new(),
            damaged: 0,
            missing: 0,
            unread: 0,
            crc_md5_ok: None,
            ecc_md5_ok: None,
        }
    }

    /// CRC entry index of ISO sector `s`.
    fn entry(&self, s: u64) -> u64 {
        self.row_start[(s % self.lay.layer_size) as usize] + s / self.lay.layer_size
    }

    /// Read the CRC area from `store` and set the CRCs of every ISO sector whose
    /// CRC sector is not an erasure; row `first layer crc idx` also from the
    /// header copy.
    fn load_crcs(&mut self, r: &Rs02, store: &Store) -> Result<Vec<u8>, Error> {
        let lay = self.lay;
        let c0 = lay.image_sectors + 2;
        let mut area = vec![0u8; lay.crc_sectors as usize * SECTOR];
        let got = store.read(c0, &mut area)?;
        if got < area.len() {
            for c in (got / SECTOR) as u64..lay.crc_sectors {
                self.bad.set(c0 + c);
            }
        }
        for c in 0..lay.crc_sectors {
            if zero(&area[c as usize * SECTOR..(c as usize + 1) * SECTOR]) {
                self.bad.set(c0 + c);
            }
        }
        self.fill_crcs(&area, r);
        Ok(area)
    }

    fn fill_crcs(&mut self, area: &[u8], r: &Rs02) {
        let lay = self.lay;
        let ls = lay.layer_size;
        let c0 = lay.image_sectors + 2;
        self.known = Bitmap::new(lay.image_sectors);
        for y in 0..ls {
            let start = self.row_start[y as usize];
            for j in 0..lay.crc_count(y) {
                let s = j * ls + y;
                let e = start + j;
                if !self.bad.get(c0 + e / 512) {
                    self.crc[s as usize] = le32(area, 4 * e as usize);
                    self.known.set(s);
                }
            }
        }
        let f = lay.first_crc_row();
        let cnt = lay.crc_count(f);
        if cnt <= 512 {
            for j in 0..cnt {
                let s = j * ls + f;
                if !self.known.get(s) {
                    self.crc[s as usize] = le32(&r.raw, 2048 + 4 * j as usize);
                    self.known.set(s);
                }
            }
        }
    }
}

/// Scan the image: CRCs of the ISO sectors, CRC area, headers, parity.
fn scan(
    r: &Rs02,
    img: &File,
    len: u64,
    map: Option<&Mapfile>,
    ctl: &Control,
) -> Result<State, Error> {
    let lay = r.layout;
    let total = lay.total_sectors();
    let iso = lay.image_sectors;
    let mut st = State::new(lay);
    let map_bad = map.map(|m| erasures_from_mapfile(m, SB, total, total * SB, 0));
    let unreadable = |s: u64| (s + 1) * SB > len || map_bad.as_ref().is_some_and(|m| m.get(s));
    let store = Store::File(img);
    // CRC area.
    for c in 0..lay.crc_sectors {
        if unreadable(iso + 2 + c) {
            st.bad.set(iso + 2 + c);
        }
    }
    let area = st.load_crcs(r, &store)?;
    st.crc_md5_ok = ((iso + 2 + lay.crc_sectors) * SB <= len)
        .then(|| hexs(&Md5::digest(&area)) == r.header.crc_sum);
    let counter = Counter::new(*ctl, "scan", "bytes", total * SB);
    // ISO sectors, with per-CRC-sector statistics.
    let checked: Vec<AtomicU32> = (0..lay.crc_sectors).map(|_| AtomicU32::new(0)).collect();
    let wrong: Vec<AtomicU32> = (0..lay.crc_sectors).map(|_| AtomicU32::new(0)).collect();
    let flags = {
        let st = &st;
        par(ctl, iso.div_ceil(CHUNK), |j| {
            let a = j * CHUNK;
            let e = (a + CHUNK).min(iso);
            let mut buf = vec![0u8; ((e - a) * SB) as usize];
            store.read(a, &mut buf)?;
            let mut out = Vec::new();
            for s in a..e {
                let flag = if (s + 1) * SB > len {
                    1u8
                } else if map_bad.as_ref().is_some_and(|m| m.get(s)) {
                    2
                } else if st.known.get(s) {
                    let blk = &buf[((s - a) * SB) as usize..((s - a + 1) * SB) as usize];
                    let c = (st.entry(s) / 512) as usize;
                    let ok = crc32_dvdisaster(blk) == st.crc[s as usize];
                    if let (Some(k), Some(w)) = (checked.get(c), wrong.get(c)) {
                        k.fetch_add(1, Ordering::Relaxed);
                        if !ok {
                            w.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    if ok {
                        0
                    } else {
                        3
                    }
                } else {
                    4
                };
                if flag != 0 {
                    out.push((s, flag));
                }
            }
            counter.add(buf.len() as u64);
            Ok(out)
        })?
    };
    // A CRC sector most of whose checksums disagree with readable sectors is
    // itself damaged.
    let mut garbage = false;
    for c in 0..lay.crc_sectors {
        let k = checked[c as usize].load(Ordering::Relaxed);
        let w = wrong[c as usize].load(Ordering::Relaxed);
        if k >= 8 && 2 * w > k {
            st.bad.set(iso + 2 + c);
            garbage = true;
        }
    }
    if garbage {
        st.fill_crcs(&area, r);
    }
    for (s, flag) in flags.into_iter().flatten() {
        match flag {
            1 => st.missing += 1,
            2 => st.unread += 1,
            3 if !st.known.get(s) => {
                st.unknown.set(s);
                continue;
            }
            3 => {
                st.damaged += 1;
                st.mismatched.push(s);
            }
            _ => {
                st.unknown.set(s);
                continue;
            }
        }
        st.bad.set(s);
    }
    // Headers.
    for h in lay.header_sectors() {
        let mut b = vec![0u8; HEADER_LEN];
        let got = read_full_at(img, &mut b, h * SB).map_err(io)?;
        for k in 0..2u64 {
            let span = k as usize * SECTOR..(k as usize + 1) * SECTOR;
            if got < span.end || unreadable(h + k) || b[span.clone()] != r.raw[span] {
                st.bad.set(h + k);
            }
        }
    }
    counter.add((iso + 2 + lay.crc_sectors) * SB - iso * SB);
    // Parity, one layer per job (the layer MD5s need row order).
    let ls = lay.layer_size;
    let layers = par(ctl, lay.roots as u64, |q| {
        let q = q as usize;
        let mut md = Md5::new();
        let mut out = Vec::new();
        let mut r0 = 0;
        let mut buf = Vec::new();
        while r0 < ls {
            ctl.check()?;
            let r1 = (r0 + CHUNK / 2).min(ls);
            let a = lay.parity_sector(q, r0);
            let b = lay.parity_sector(q, r1 - 1);
            buf.resize(((b - a + 1) * SB) as usize, 0);
            read_full_at(img, &mut buf, a * SB).map_err(io)?;
            for row in r0..r1 {
                let s = lay.parity_sector(q, row);
                let o = ((s - a) * SB) as usize;
                let blk = &buf[o..o + SECTOR];
                md.update(blk);
                if (s + 1) * SB > len {
                    out.push((s, 1u8));
                } else if map_bad.as_ref().is_some_and(|m| m.get(s)) {
                    out.push((s, 2));
                } else if zero(blk) {
                    out.push((s, 5));
                }
            }
            counter.add((r1 - r0) * SB);
            r0 = r1;
        }
        Ok((<[u8; 16]>::from(md.finalize()), out))
    })?;
    counter.finish();
    let mut all = Md5::new();
    let mut present = true;
    for (d, out) in &layers {
        all.update(d);
        for &(s, f) in out {
            match f {
                5 => st.suspects.push(s),
                1 => {
                    present = false;
                    st.bad.set(s);
                }
                _ => st.bad.set(s),
            }
        }
    }
    st.ecc_md5_ok = present.then(|| hexs(&all.finalize()) == r.header.ecc_sum);
    if st.ecc_md5_ok != Some(true) {
        for &s in &st.suspects {
            st.bad.set(s);
        }
    }
    Ok(st)
}

/// MD5 of the ISO bytes.
fn image_md5(r: &Rs02, store: &Store) -> Result<String, Error> {
    let iso = r.layout.image_sectors;
    let last = match r.header.in_last {
        1..=2047 => u64::from(r.header.in_last),
        _ => SB,
    };
    let bytes = (iso - 1) * SB + last;
    let mut h = Md5::new();
    let mut buf = vec![0u8; 4 << 20];
    let mut at = 0u64;
    while at < bytes {
        let n = ((bytes - at).min(buf.len() as u64)) as usize;
        let s = at / SB;
        let whole = n.div_ceil(SECTOR) * SECTOR;
        let mut tmp = std::mem::take(&mut buf);
        if tmp.len() < whole {
            tmp.resize(whole, 0);
        }
        store.read(s, &mut tmp[..whole])?;
        h.update(&tmp[..n]);
        buf = tmp;
        at += n as u64;
    }
    Ok(hexs(&h.finalize()))
}

/// Erasures per layer row.
fn row_counts(st: &State) -> Vec<u16> {
    let mut rows = vec![0u16; st.lay.layer_size as usize];
    for s in st.bad.iter() {
        if let Some(r) = st.lay.row_of(s) {
            rows[r as usize] = rows[r as usize].saturating_add(1);
        }
    }
    rows
}

fn report(r: &Rs02, image: &Path, store: &Store, st: &State) -> Result<DvdVerifyReport, Error> {
    let lay = r.layout;
    let iso = lay.image_sectors;
    let m = lay.roots as u64;
    let rows = row_counts(st);
    let mut ranges: Vec<[u64; 2]> = Vec::new();
    let (mut bad, mut unrep, mut crc_bad, mut par_bad, mut hdr_bad) = (0u64, 0u64, 0, 0, 0);
    for s in st.bad.iter() {
        let row = lay.row_of(s);
        let lost = row.is_some_and(|y| u64::from(rows[y as usize]) > m);
        match lay.part(s) {
            Part::Image => match ranges.last_mut() {
                Some(x) if x[1] == s => x[1] += 1,
                _ => ranges.push([s, s + 1]),
            },
            Part::Crc(_) => crc_bad += 1,
            Part::Parity { .. } => par_bad += 1,
            _ => hdr_bad += 1,
        }
        bad += 1;
        unrep += u64::from(lost);
    }
    ranges.truncate(MAX_LISTED_RANGES);
    let image_bad = st.damaged + st.missing + st.unread;
    let unknown = st.unknown.count();
    let md5_ok = if image_bad == 0 {
        Some(image_md5(r, store)? == r.header.medium_sum)
    } else {
        None
    };
    // Lost headers are always repairable (one copy was found).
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
    let image_unrep = st
        .bad
        .iter()
        .filter(|&s| s < iso && u64::from(rows[(s % lay.layer_size) as usize]) > m)
        .count() as u64;
    Ok(DvdVerifyReport {
        header: r.header.clone(),
        image: image.display().to_string(),
        sectors: iso,
        good: iso - image_bad - unknown,
        damaged: st.damaged,
        missing: st.missing,
        unread: st.unread,
        unverified: unknown,
        damaged_ranges: ranges,
        damaged_rows: rows.iter().filter(|&&v| v > 0).count() as u64,
        unrepairable_rows: rows.iter().filter(|&&v| u64::from(v) > m).count() as u64,
        repairable: image_bad - image_unrep,
        unrepairable: image_unrep,
        crc_sectors_damaged: crc_bad,
        md5_ok,
        ecc_md5_ok: st.ecc_md5_ok,
        status,
        rs02_layout: Some(lay),
        parity_sectors_damaged: Some(par_bad),
        header_sectors_damaged: Some(hdr_bad),
        crc_md5_ok: st.crc_md5_ok,
    })
}

/// Open an image and find its RS02 data.
fn open(image: &Path, scan: bool) -> Result<(Rs02, File, u64), Error> {
    let (f, len) = open_input("image", image)?;
    let r = find(&f, len, scan).ok_or_else(|| {
        Error::NotFound(format!(
            "no dvdisaster RS02 header in {}{}",
            image.display(),
            if scan { "" } else { " (try --scan)" }
        ))
    })?;
    Ok((r, f, len))
}

/// Verify an RS02 augmented image.
pub fn verify(
    image: &Path,
    map: Option<&Mapfile>,
    scan_all: bool,
    ctl: &Control,
) -> Result<DvdVerifyReport, Error> {
    let (r, f, len) = open(image, scan_all)?;
    let st = scan(&r, &f, len, map, ctl)?;
    report(&r, image, &Store::File(&f), &st)
}

/// The data layers' sectors of rows `[r0, r0 + rows)`, layer-major, as the
/// encoder sees them: the first header and everything past the protected
/// sectors are zero.
fn read_batch(
    lay: &Layout,
    store: &Store,
    r0: u64,
    rows: usize,
    data: &mut [u8],
) -> Result<(), Error> {
    let ls = lay.layer_size;
    let prot = lay.protected_sectors;
    let iso = lay.image_sectors;
    for j in 0..lay.data_layers {
        let dst = &mut data[j * rows * SECTOR..(j + 1) * rows * SECTOR];
        let s0 = j as u64 * ls + r0;
        let valid = prot.saturating_sub(s0).min(rows as u64) as usize;
        dst[valid * SECTOR..].fill(0);
        if valid > 0 {
            store.read(s0, &mut dst[..valid * SECTOR])?;
        }
        for h in [iso, iso + 1] {
            if h >= s0 && h < s0 + valid as u64 {
                let o = ((h - s0) * SB) as usize;
                dst[o..o + SECTOR].fill(0);
            }
        }
    }
    Ok(())
}

/// Encode every row; `emit(r0, rows, parity)` gets the parity of rows
/// `[r0, r0 + rows)`, row-major (`m` sectors per row), in row order.
fn encode_all(
    lay: &Layout,
    store: &Store,
    ctl: &Control,
    phase: &'static str,
    mut emit: impl FnMut(u64, usize, &[u8]) -> Result<(), Error>,
) -> Result<(), Error> {
    let n = lay.data_layers;
    let m = lay.roots;
    let code = Code::new(n, m).ok_or_else(|| Error::Invalid("bad code".into()))?;
    let ls = lay.layer_size;
    let batch = (BATCH_BYTES / (n * SECTOR)).clamp(1, ls as usize);
    let mut data = vec![0u8; n * batch * SECTOR];
    let mut parity = vec![0u8; m * batch * SECTOR];
    let counter = Counter::new(*ctl, phase, "rows", ls);
    let mut r0 = 0u64;
    while r0 < ls {
        ctl.check()?;
        let rows = (batch as u64).min(ls - r0) as usize;
        read_batch(lay, store, r0, rows, &mut data[..n * rows * SECTOR])?;
        let pbuf = &mut parity[..m * rows * SECTOR];
        pbuf.fill(0);
        let workers = ctl.workers().min(rows).max(1);
        let per = rows.div_ceil(workers);
        let data = &data;
        let code = &code;
        std::thread::scope(|sc| {
            for (w, chunk) in pbuf.chunks_mut(per * m * SECTOR).enumerate() {
                sc.spawn(move || {
                    for (t, par) in chunk.chunks_mut(m * SECTOR).enumerate() {
                        let row = w * per + t;
                        for j in 0..n {
                            let o = (j * rows + row) * SECTOR;
                            code.encode_add(j, &data[o..o + SECTOR], par);
                        }
                    }
                });
            }
        });
        emit(r0, rows, pbuf)?;
        counter.add(rows as u64);
        r0 += rows as u64;
    }
    counter.finish();
    Ok(())
}

/// Write the parity of rows `[r0, r0 + rows)` (row-major) to its sectors,
/// merging runs of adjacent sectors; `keep(s, blk)` may skip a sector.
fn write_parity(
    lay: &Layout,
    store: &Store,
    r0: u64,
    rows: usize,
    parity: &[u8],
    mut keep: impl FnMut(u64, &[u8]) -> bool,
) -> Result<(), Error> {
    let m = lay.roots;
    let mut run: Vec<u8> = Vec::new();
    let mut start = 0u64;
    for q in 0..m {
        for t in 0..rows {
            let s = lay.parity_sector(q, r0 + t as u64);
            let blk = &parity[(t * m + q) * SECTOR..(t * m + q + 1) * SECTOR];
            if !keep(s, blk) {
                continue;
            }
            if !run.is_empty() && start + (run.len() / SECTOR) as u64 != s {
                store.write(start, &run)?;
                run.clear();
            }
            if run.is_empty() {
                start = s;
            }
            run.extend_from_slice(blk);
        }
    }
    if !run.is_empty() {
        store.write(start, &run)?;
    }
    Ok(())
}

/// Repair an RS02 augmented image (`out`: a new file, in place, or collect the
/// repaired ISO sectors in the report).
pub fn repair(
    image: &Path,
    map: Option<&Mapfile>,
    out: &RepairOutput,
    scan_all: bool,
    ctl: &Control,
) -> Result<DvdRepairReport, Error> {
    let (r, img, len) = open(image, scan_all)?;
    let mut st = scan(&r, &img, len, map, ctl)?;
    let before = report(&r, image, &Store::File(&img), &st)?;
    let lay = r.layout;
    let total = lay.total_sectors();
    let iso = lay.image_sectors;
    let mut newfile = None;
    let rw;
    let store = match out {
        RepairOutput::NewFile { path, overwrite } => {
            let nf = NewFile::create(path, *overwrite)?;
            crate::io::file_digest(&img, 0, len, Some(&nf.file), ctl)?;
            if len < total * SB {
                nf.file.set_len(total * SB).map_err(io)?;
            }
            rw = nf.file.try_clone().map_err(io)?;
            newfile = Some(nf);
            Store::File(&rw)
        }
        RepairOutput::InPlace => {
            rw = OpenOptions::new()
                .read(true)
                .write(true)
                .open(image)
                .map_err(|e| {
                    Error::Io(format!("cannot open {} for writing: {e}", image.display()))
                })?;
            Store::File(&rw)
        }
        RepairOutput::Collect => Store::Overlay {
            base: &img,
            patches: Mutex::new(HashMap::new()),
        },
    };
    let code =
        Code::new(lay.data_layers, lay.roots).ok_or_else(|| Error::Invalid("bad code".into()))?;
    let mut reasons: HashMap<u64, &'static str> = HashMap::new();
    let mut repaired_image = 0u64;
    let mut repaired_area = 0u64;
    for _round in 0..16 {
        let rows: Vec<u64> = {
            let mut has = Bitmap::new(lay.layer_size);
            for s in st.bad.iter() {
                if let Some(y) = lay.row_of(s) {
                    has.set(y);
                }
            }
            has.iter().collect()
        };
        if rows.is_empty() {
            break;
        }
        let counter = Counter::new(*ctl, "repair", "rows", rows.len() as u64);
        let results = {
            let st = &st;
            let (store, code, rows, counter) = (&store, &code, &rows, &counter);
            par(ctl, rows.len() as u64, move |i| {
                let res = repair_row(&lay, st, store, code, rows[i as usize]);
                counter.add(1);
                res
            })?
        };
        counter.finish();
        let mut progress = false;
        let mut crc_restored = false;
        for (i, res) in results.into_iter().enumerate() {
            match res {
                Ok(fixed) => {
                    for s in fixed {
                        st.bad.clear(s);
                        reasons.remove(&s);
                        progress = true;
                        match lay.part(s) {
                            Part::Image => repaired_image += 1,
                            Part::Crc(_) => {
                                crc_restored = true;
                                repaired_area += 1;
                            }
                            _ => repaired_area += 1,
                        }
                    }
                }
                Err(why) => {
                    let y = rows[i];
                    for j in 0..lay.data_layers as u64 {
                        let s = j * lay.layer_size + y;
                        if s < iso && st.bad.get(s) {
                            reasons.insert(s, why);
                        }
                    }
                }
            }
        }
        if crc_restored {
            // The restored CRC sectors make more ISO sectors checkable.
            let area = {
                let mut a = vec![0u8; lay.crc_sectors as usize * SECTOR];
                store.read(iso + 2, &mut a)?;
                a
            };
            st.fill_crcs(&area, &r);
            let now: Vec<u64> = st.unknown.iter().filter(|&s| st.known.get(s)).collect();
            let mut blk = vec![0u8; SECTOR];
            for s in now {
                st.unknown.clear(s);
                store.read(s, &mut blk)?;
                if crc32_dvdisaster(&blk) != st.crc[s as usize] {
                    st.bad.set(s);
                    st.damaged += 1;
                    progress = true;
                }
            }
        }
        if !progress {
            break;
        }
    }
    // Headers, from the copy that was found.
    for h in lay.header_sectors() {
        for k in 0..2u64 {
            if st.bad.get(h + k) {
                store.write(
                    h + k,
                    &r.raw[k as usize * SECTOR..(k as usize + 1) * SECTOR],
                )?;
                st.bad.clear(h + k);
                repaired_area += 1;
            }
        }
    }
    // Parity that still fails: re-encode it once the protected data is whole.
    let data_whole = !st.bad.iter().any(|s| s < lay.protected_sectors);
    let parity_bad = st.bad.iter().any(|s| s >= lay.protected_sectors);
    if data_whole && (parity_bad || st.ecc_md5_ok == Some(false)) {
        let mut buf = vec![0u8; SECTOR];
        let mut rewritten = 0u64;
        encode_all(&lay, &store, ctl, "re-encode", |r0, rows, p| {
            let mut changed = Vec::new();
            for q in 0..lay.roots {
                for t in 0..rows {
                    let s = lay.parity_sector(q, r0 + t as u64);
                    store.read(s, &mut buf)?;
                    let at = (t * lay.roots + q) * SECTOR;
                    if buf[..] != p[at..at + SECTOR] {
                        changed.push(s);
                    }
                }
            }
            rewritten += changed.len() as u64;
            changed.sort_unstable();
            write_parity(&lay, &store, r0, rows, p, |s, _| {
                changed.binary_search(&s).is_ok()
            })
        })?;
        for s in lay.protected_sectors..total {
            st.bad.clear(s);
        }
        repaired_area += rewritten;
    }
    let bad_image = before.damaged + before.missing + before.unread;
    let left: Vec<u64> = st.bad.iter().take_while(|&s| s < iso).collect();
    let unrepaired = left.len() as u64;
    let mut failures: Vec<Failure> = Vec::new();
    for &s in &left {
        let why = reasons.get(&s).copied().unwrap_or("too-many-erasures");
        match failures.last_mut() {
            Some(f) if f.blocks[1] == s && f.reason == why => f.blocks[1] += 1,
            _ => failures.push(Failure {
                blocks: [s, s + 1],
                reason: why,
            }),
        }
    }
    failures.truncate(MAX_LISTED_RANGES);
    let md5_ok = if unrepaired == 0 && repaired_image > 0 {
        Some(image_md5(&r, &store)? == r.header.medium_sum)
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
    let mut blocks = Vec::new();
    let output = match (out, newfile) {
        (RepairOutput::NewFile { path, .. }, Some(nf)) => {
            nf.commit()?;
            path.display().to_string()
        }
        (RepairOutput::Collect, _) => {
            if let Store::Overlay { patches, .. } = &store {
                let p = patches.lock().unwrap_or_else(|e| e.into_inner());
                blocks = p
                    .iter()
                    .filter(|(&s, _)| s < iso)
                    .map(|(&s, d)| (s, d.clone()))
                    .collect();
                blocks.sort_by_key(|b| b.0);
            }
            String::new()
        }
        _ => {
            if let Store::File(f) = &store {
                f.sync_all().map_err(io)?;
            }
            image.display().to_string()
        }
    };
    let status = if bad_image == 0 && repaired_area == 0 {
        "nothing-to-do"
    } else if unrepaired == 0 && st.bad.count() == 0 {
        "repaired"
    } else if repaired_image + repaired_area > 0 {
        "partly-repaired"
    } else {
        "failed"
    };
    Ok(DvdRepairReport {
        before,
        output,
        repaired: repaired_image,
        unrepaired,
        failures,
        md5_ok,
        status,
        ecc_area_repaired: Some(repaired_area),
        blocks,
    })
}

/// Decode one row; returns the sectors rebuilt (all confirmed) or why not.
fn repair_row(
    lay: &Layout,
    st: &State,
    store: &Store,
    code: &Code,
    y: u64,
) -> Result<Result<Vec<u64>, &'static str>, Error> {
    let n = lay.data_layers;
    let m = lay.roots;
    let ls = lay.layer_size;
    let iso = lay.image_sectors;
    let mut row = vec![0u8; 255 * SECTOR];
    let mut erased = Vec::new();
    // (position, sector) of every symbol stored in the image.
    let mut sectors: Vec<(usize, u64)> = Vec::with_capacity(255);
    for j in 0..n {
        let s = j as u64 * ls + y;
        if s >= lay.protected_sectors || s == iso || s == iso + 1 {
            continue;
        }
        sectors.push((j, s));
    }
    for q in 0..m {
        sectors.push((n + q, lay.parity_sector(q, y)));
    }
    for &(t, s) in &sectors {
        if st.bad.get(s) {
            erased.push(t);
        } else {
            store.read(s, &mut row[t * SECTOR..(t + 1) * SECTOR])?;
        }
    }
    let orig = row.clone();
    let unknown_in_row = sectors.iter().any(|&(_, s)| s < iso && st.unknown.get(s));
    let attempt = |erased: &[usize], row: &mut Vec<u8>| -> Result<(), &'static str> {
        let solver = code.solver(erased, 4).ok_or("too-many-erasures")?;
        if !code.solve(&solver, row, SECTOR) {
            return Err("inconsistent");
        }
        let mut crc_checked = false;
        for &t in erased {
            if t >= n {
                continue;
            }
            let s = t as u64 * ls + y;
            if s < iso && st.known.get(s) {
                if crc32_dvdisaster(&row[t * SECTOR..(t + 1) * SECTOR]) != st.crc[s as usize] {
                    return Err("checksum-mismatch");
                }
                crc_checked = true;
            }
        }
        if solver.checks() == 0 && !crc_checked && unknown_in_row {
            return Err("unconfirmed");
        }
        Ok(())
    };
    let mut used = erased.clone();
    let mut res = attempt(&erased, &mut row);
    if res == Err("inconsistent") && erased.len() + 2 <= m {
        // More damage than located: garbled parity or CRC sectors, or ISO
        // sectors without CRC. A garbled sector is wrong in (nearly) every byte
        // column, so locating the errors in a few columns finds them all.
        let mut extra: Vec<usize> = Vec::new();
        let mut word = vec![0u8; 255];
        let mut seen = 0;
        for x in 0..SECTOR {
            for (t, w) in word.iter_mut().enumerate() {
                *w = orig[t * SECTOR + x];
            }
            if code.check(&word, 1, m) {
                continue;
            }
            match code.locate(&word, &erased) {
                Some(p) => {
                    for t in p {
                        if !extra.contains(&t) {
                            extra.push(t);
                        }
                    }
                }
                None => break,
            }
            seen += 1;
            if seen == 8 || extra.len() >= m {
                break;
            }
        }
        if extra.len() > erased.len() && extra.len() < m {
            row.copy_from_slice(&orig);
            if attempt(&extra, &mut row).is_ok() {
                used = extra;
                res = Ok(());
            }
        }
    }
    if let Err(why) = res {
        return Ok(Err(why));
    }
    let mut fixed = Vec::new();
    for &(t, s) in &sectors {
        if used.contains(&t) {
            store.write(s, &row[t * SECTOR..(t + 1) * SECTOR])?;
            fixed.push(s);
        }
    }
    Ok(Ok(fixed))
}

/// What [`create`] made.
#[derive(Debug, Clone, Serialize)]
pub struct CreateReport {
    /// The augmented image.
    pub output: String,
    /// `RS02`.
    pub method: &'static str,
    /// The layout.
    pub layout: Layout,
    /// Redundancy in percent.
    pub redundancy_percent: f64,
    /// Sectors of the augmented image.
    pub output_sectors: u64,
    /// The medium capacity the layout was fitted to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capacity_sectors: Option<u64>,
    /// MD5 of the image (mediumSum).
    pub image_md5: String,
    /// Wall-clock seconds.
    pub seconds: f64,
    /// Worker threads.
    pub threads: usize,
}

/// Write `out`: `image` augmented with RS02 data (section 3.8). The image must
/// be whole 2048-byte sectors and carry no RS02 data already.
pub fn create(
    image: &Path,
    out: &Path,
    plan_by: Plan,
    overwrite: bool,
    ctl: &Control,
) -> Result<CreateReport, Error> {
    let t0 = Instant::now();
    let (img, len) = open_input("image", image)?;
    if len % SB != 0 || len < 17 * SB {
        return Err(Error::Invalid(format!(
            "{} is not an ISO image of whole 2048-byte sectors (at least 17)",
            image.display()
        )));
    }
    if find(&img, len, false).is_some() {
        return Err(Error::Invalid(format!(
            "{} already carries RS02 data; strip it to its original size first",
            image.display()
        )));
    }
    let iso = len / SB;
    let lay = plan(iso, plan_by)?;
    let nf = NewFile::create(out, overwrite)?;
    let f = &nf.file;
    // Copy the image, with its MD5 and sector CRCs.
    let mut crcs = vec![0u32; iso as usize];
    let mut md = Md5::new();
    let mut fp = [0u8; 16];
    let counter = Counter::new(*ctl, "copy", "bytes", len);
    let mut buf = vec![0u8; 4 << 20];
    let mut at = 0u64;
    while at < len {
        ctl.check()?;
        let n = ((len - at).min(buf.len() as u64)) as usize;
        let got = read_full_at(&img, &mut buf[..n], at).map_err(io)?;
        if got < n {
            return Err(Error::Io("the image changed while it was read".into()));
        }
        md.update(&buf[..n]);
        let s0 = at / SB;
        for (k, blk) in buf[..n].as_chunks::<SECTOR>().0.iter().enumerate() {
            let s = s0 + k as u64;
            crcs[s as usize] = crc32_dvdisaster(blk);
            if s == 16 {
                fp = Md5::digest(blk).into();
            }
        }
        write_full_at(f, &buf[..n], at).map_err(io)?;
        counter.add(n as u64);
        at += n as u64;
    }
    counter.finish();
    let medium_sum: [u8; 16] = md.finalize().into();
    // CRC area (section 3.7).
    let ls = lay.layer_size;
    let fr = lay.first_crc_row();
    let mut area = Vec::with_capacity(lay.crc_sectors as usize * SECTOR);
    for t in 1..=ls {
        let y = (fr + t) % ls;
        for j in 0..lay.crc_count(y) {
            area.extend_from_slice(&crcs[(j * ls + y) as usize].to_le_bytes());
        }
    }
    while area.len() < lay.crc_sectors as usize * SECTOR {
        area.extend_from_slice(b"GPL\0");
    }
    let crc_sum: [u8; 16] = Md5::digest(&area).into();
    write_full_at(f, &area, (iso + 2) * SB).map_err(io)?;
    f.set_len(lay.total_sectors() * SB).map_err(io)?;
    // Parity, with the layer MD5s.
    let store = Store::File(f);
    let mut layer_md5: Vec<Md5> = (0..lay.roots).map(|_| Md5::new()).collect();
    encode_all(&lay, &store, ctl, "encode", |r0, rows, p| {
        for t in 0..rows {
            for (q, h) in layer_md5.iter_mut().enumerate() {
                h.update(&p[(t * lay.roots + q) * SECTOR..(t * lay.roots + q + 1) * SECTOR]);
            }
        }
        write_parity(&lay, &store, r0, rows, p, |_, _| true)
    })?;
    let mut all = Md5::new();
    for h in layer_md5 {
        all.update(h.finalize());
    }
    let ecc_sum: [u8; 16] = all.finalize().into();
    // Header (appendix A) and its copies.
    let mut h = vec![0u8; HEADER_LEN];
    h[..12].copy_from_slice(COOKIE);
    h[12..16].copy_from_slice(b"RS02");
    h[20..36].copy_from_slice(&fp);
    h[36..52].copy_from_slice(&medium_sum);
    h[52..68].copy_from_slice(&ecc_sum);
    h[68..76].copy_from_slice(&iso.to_le_bytes());
    h[76..80].copy_from_slice(&(lay.data_layers as u32).to_le_bytes());
    h[80..84].copy_from_slice(&(lay.roots as u32).to_le_bytes());
    h[84..88].copy_from_slice(&VERSION_FIELD.to_le_bytes());
    h[88..92].copy_from_slice(&VERSION_FIELD.to_le_bytes());
    h[92..96].copy_from_slice(&16u32.to_le_bytes());
    h[100..116].copy_from_slice(&crc_sum);
    h[116..120].copy_from_slice(&2048u32.to_le_bytes());
    h[128..136].copy_from_slice(&lay.added_sectors.to_le_bytes());
    for j in 0..lay.crc_count(fr).min(512) {
        let at = 2048 + 4 * j as usize;
        h[at..at + 4].copy_from_slice(&crcs[(j * ls + fr) as usize].to_le_bytes());
    }
    h[96..100].copy_from_slice(&SELF_CRC_SEED.to_le_bytes());
    let c = crc32_dvdisaster(&h);
    h[96..100].copy_from_slice(&c.to_le_bytes());
    for s in lay.header_sectors() {
        write_full_at(f, &h, s * SB).map_err(io)?;
    }
    ctl.check()?;
    nf.commit()?;
    Ok(CreateReport {
        output: out.display().to_string(),
        method: "RS02",
        layout: lay,
        redundancy_percent: lay.redundancy_percent(),
        output_sectors: lay.total_sectors(),
        capacity_sectors: plan_by.capacity,
        image_md5: hexs(&medium_sum),
        seconds: t0.elapsed().as_secs_f64(),
        threads: ctl.workers(),
    })
}

/// Human-readable create report.
pub fn render_create(r: &CreateReport) -> String {
    let l = &r.layout;
    let mut s = String::new();
    let mut line = |k: &str, v: String| s.push_str(&format!("{:<22}{v}\n", format!("{k}:")));
    line("output", r.output.clone());
    line("format", "dvdisaster RS02 (augmented image)".into());
    line(
        "image",
        format!("{} sectors, md5 {}", l.image_sectors, r.image_md5),
    );
    line(
        "redundancy",
        format!("{} roots, {:.1} %", l.roots, r.redundancy_percent),
    );
    line(
        "layers",
        format!(
            "{} data + {} parity, {} sectors each",
            l.data_layers, l.roots, l.layer_size
        ),
    );
    line(
        "added",
        format!(
            "{} sectors ({} CRC, {} parity, {} header copies)",
            l.added_sectors,
            l.crc_sectors,
            l.ecc_sectors,
            l.copies + 1
        ),
    );
    match r.capacity_sectors {
        Some(c) => line(
            "image size",
            format!("{} sectors of {c} on the medium", r.output_sectors),
        ),
        None => line("image size", format!("{} sectors", r.output_sectors)),
    }
    line("time", format!("{:.2} s, {} threads", r.seconds, r.threads));
    s
}
