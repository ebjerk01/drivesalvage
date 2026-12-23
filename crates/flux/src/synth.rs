// SPDX-License-Identifier: GPL-3.0-or-later
//! Synthetic disks: the fixture generator of the tests.
//!
//! Sector data to MFM/FM/Amiga/GCR cells ([`ibm_track`], [`amiga_track`],
//! [`apple2_track`], [`apple2_13_track`], [`mac_track`], [`c64_track`]),
//! cells to flux with drive speed error, slow speed drift, timing jitter
//! and weak (random on every revolution) areas ([`cells_to_flux`]), and
//! writers for every input format: [`write_scp`], [`write_kryoflux`],
//! [`write_hfe`], [`write_g64`], [`write_imd`], [`write_td0`]. These are deliberately
//! simple (no copy-protection tricks); they exist so that
//! `decode(encode(x)) == x` and the damage cases can be tested without
//! third-party images.
//!
//! Provenance: original code, the inverse of the readers and decoders (and
//! the same documents: ECMA-70/125, ECMA-59, the Amiga Hardware Reference
//! Manual, *Beneath Apple DOS*, the D64/G64 notes, the Macintosh GCR
//! sources named in `mac`, the SCP 2.5, KryoFlux stream rev. 1.1 and HFE
//! documents, the IMD and Teledisk notes). Pseudo-random numbers: SplitMix64 (Steele,
//! Lea, Flood, OOPSLA 2014).

use std::ops::Range;

use crate::crc;
use crate::kryoflux::{DEFAULT_ICK, DEFAULT_SCK};
use crate::lzhuf;
use crate::secimg::SecTrack;
use crate::td0::header_crc;
use crate::track::{Encoding, FluxTrack};
use crate::vote::SectorStatus;

/// SplitMix64.
#[derive(Debug, Clone)]
pub struct Rng(pub u64);

impl Rng {
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    /// Uniform in [0, 1).
    pub fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
    pub fn bytes(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next_u64() as u8).collect()
    }
}

/// One track of cells and the cell ranges that read differently every
/// revolution.
#[derive(Debug, Clone, Default)]
pub struct CellTrack {
    pub cells: Vec<u8>,
    pub weak: Vec<Range<usize>>,
}

/// Cell writer for MFM and FM.
struct Cw {
    cells: Vec<u8>,
    prev: u8,
    fm: bool,
}

impl Cw {
    fn bit(&mut self, d: u8) {
        let clock = if self.fm {
            1
        } else {
            u8::from(self.prev == 0 && d == 0)
        };
        self.cells.push(clock);
        self.cells.push(d);
        self.prev = d;
    }
    fn byte(&mut self, b: u8) {
        for k in (0..8).rev() {
            self.bit((b >> k) & 1);
        }
    }
    fn bytes(&mut self, b: &[u8]) {
        for &x in b {
            self.byte(x);
        }
    }
    fn fill(&mut self, b: u8, n: usize) {
        for _ in 0..n {
            self.byte(b);
        }
    }
    fn raw(&mut self, w: u16) {
        for k in (0..16).rev() {
            self.cells.push(((w >> k) & 1) as u8);
        }
        self.prev = (w & 1) as u8;
    }
}

/// A sector to write, with optional damage.
#[derive(Debug, Clone, Default)]
pub struct SynthSector {
    pub cyl: u8,
    pub head: u8,
    pub sector: u8,
    pub size_code: u8,
    pub data: Vec<u8>,
    pub deleted: bool,
    /// Store a wrong data CRC.
    pub bad_crc: bool,
    /// Store a wrong ID CRC.
    pub bad_id: bool,
    /// Write the ID only.
    pub no_data: bool,
    /// These data bytes read randomly on each revolution.
    pub weak: Option<Range<usize>>,
    /// Compute the data CRC over these bytes instead of `data` (a sector
    /// read with bit errors).
    pub crc_of: Option<Vec<u8>>,
    /// Tag bytes (Macintosh GCR: 12; missing ones are zero).
    pub tags: Vec<u8>,
}

/// Cells per revolution for a data rate and speed.
pub fn cells_per_rev(rate_kbps: f64, rpm: f64) -> usize {
    (2.0 * rate_kbps * 1000.0 * 60.0 / rpm) as usize
}

/// An IBM MFM or FM track (System 34 / 3740 layout) of `total` cells.
pub fn ibm_track(enc: Encoding, sectors: &[SynthSector], gap3: usize, total: usize) -> CellTrack {
    let fm = enc == Encoding::IbmFm;
    let mut w = Cw {
        cells: Vec::with_capacity(total),
        prev: 0,
        fm,
    };
    let mut weak = Vec::new();
    let (gap, sync) = if fm { (0xFF, 6) } else { (0x4E, 12) };
    if fm {
        w.fill(gap, 40);
        w.fill(0, sync);
        w.raw(crate::fm::mark_cells(0xFC, 0xD7));
        w.fill(gap, 26);
    } else {
        w.fill(gap, 80);
        w.fill(0, sync);
        for _ in 0..3 {
            w.raw(0x5224);
        }
        w.byte(0xFC);
        w.fill(gap, 50);
    }
    for s in sectors {
        let mark = |w: &mut Cw, m: u8| {
            if fm {
                w.raw(crate::fm::mark_cells(m, 0xC7));
            } else {
                for _ in 0..3 {
                    w.raw(0x4489);
                }
                w.byte(m);
            }
        };
        let field_crc = |m: u8, f: &[u8]| {
            if fm {
                crc::fm_field(m, f)
            } else {
                crc::mfm_field(m, f)
            }
        };
        w.fill(0, sync);
        mark(&mut w, 0xFE);
        let id = [s.cyl, s.head, s.sector, s.size_code];
        w.bytes(&id);
        let mut c = field_crc(0xFE, &id);
        if s.bad_id {
            c ^= 0x0101;
        }
        w.bytes(&c.to_be_bytes());
        w.fill(gap, if fm { 11 } else { 22 });
        if !s.no_data {
            w.fill(0, sync);
            let m = if s.deleted { 0xF8 } else { 0xFB };
            mark(&mut w, m);
            let start = w.cells.len();
            w.bytes(&s.data);
            if let Some(r) = &s.weak {
                let a = start + 16 * r.start.min(s.data.len());
                let b = start + 16 * r.end.min(s.data.len());
                weak.push(a..b);
            }
            let mut c = field_crc(m, s.crc_of.as_deref().unwrap_or(&s.data));
            if s.bad_crc {
                c ^= 0x8001;
            }
            w.bytes(&c.to_be_bytes());
        }
        w.fill(gap, gap3);
    }
    while w.cells.len() + 16 <= total {
        w.byte(gap);
    }
    CellTrack {
        cells: w.cells,
        weak,
    }
}

/// An AmigaDOS track: `data` holds 11 or 22 sectors of 512 bytes; sectors
/// in `bad` get a wrong data checksum, sectors in `weak` read randomly.
pub fn amiga_track(
    cyl: u8,
    head: u8,
    data: &[u8],
    bad: &[u8],
    weak: &[u8],
    total: usize,
) -> CellTrack {
    let n = (data.len() / 512) as u8;
    let mut w = Cw {
        cells: Vec::with_capacity(total),
        prev: 0,
        fm: false,
    };
    let mut weak_r = Vec::new();
    let longs = |b: &[u8]| -> Vec<u32> {
        b.chunks(4)
            .map(|c| u32::from_be_bytes([c[0], c[1], c[2], c[3]]))
            .collect()
    };
    let block = |w: &mut Cw, ls: &[u32]| {
        for &l in ls {
            for k in 0..16 {
                w.bit(((l >> (31 - 2 * k)) & 1) as u8);
            }
        }
        for &l in ls {
            for k in 0..16 {
                w.bit(((l >> (30 - 2 * k)) & 1) as u8);
            }
        }
    };
    let track = cyl * 2 + head;
    for s in 0..n {
        w.fill(0, 2);
        w.raw(0x4489);
        w.raw(0x4489);
        let info = 0xFF00_0000u32 | u32::from(track) << 16 | u32::from(s) << 8 | u32::from(n - s);
        let label = [0u8; 16];
        let mut hdr = info.to_be_bytes().to_vec();
        hdr.extend_from_slice(&label);
        let hsum = crate::amiga::checksum(&hdr);
        let sd = &data[usize::from(s) * 512..usize::from(s) * 512 + 512];
        let mut dsum = crate::amiga::checksum(sd);
        if bad.contains(&s) {
            dsum ^= 0x0101;
        }
        block(&mut w, &[info]);
        block(&mut w, &longs(&label));
        block(&mut w, &[hsum]);
        block(&mut w, &[dsum]);
        let start = w.cells.len();
        block(&mut w, &longs(sd));
        if weak.contains(&s) {
            weak_r.push(start + 1000..start + 1200);
        }
    }
    while w.cells.len() + 16 <= total {
        w.byte(0);
    }
    CellTrack {
        cells: w.cells,
        weak: weak_r,
    }
}

/// An Apple II 6-and-2 track: `sectors` are the 256-byte contents of
/// physical sectors 0-15; sectors in `bad` get a wrong checksum.
pub fn apple2_track(
    track: u8,
    sectors: &[Vec<u8>],
    volume: u8,
    bad: &[u8],
    total: usize,
) -> CellTrack {
    let mut cells = Vec::with_capacity(total);
    let nib = |cells: &mut Vec<u8>, b: u8| {
        for k in (0..8).rev() {
            cells.push((b >> k) & 1);
        }
    };
    let sync = |cells: &mut Vec<u8>, n: usize| {
        for _ in 0..n {
            for k in (0..8).rev() {
                cells.push((0xFFu8 >> k) & 1);
            }
            cells.extend_from_slice(&[0, 0]);
        }
    };
    let table = crate::apple2::write_table();
    sync(&mut cells, 48);
    for (p, data) in sectors.iter().enumerate() {
        let sec = p as u8;
        for b in [0xD5, 0xAA, 0x96] {
            nib(&mut cells, b);
        }
        for v in [volume, track, sec, volume ^ track ^ sec] {
            nib(&mut cells, (v >> 1) | 0xAA);
            nib(&mut cells, v | 0xAA);
        }
        for b in [0xDE, 0xAA, 0xEB] {
            nib(&mut cells, b);
        }
        sync(&mut cells, 6);
        for b in [0xD5, 0xAA, 0xAD] {
            nib(&mut cells, b);
        }
        let mut w = crate::apple2::encode_values(data);
        if bad.contains(&sec) {
            w[342] ^= 1;
        }
        for v in w {
            nib(&mut cells, table[usize::from(v)]);
        }
        for b in [0xDE, 0xAA, 0xEB] {
            nib(&mut cells, b);
        }
        sync(&mut cells, 16);
    }
    while cells.len() + 10 <= total {
        sync(&mut cells, 1);
    }
    CellTrack {
        cells,
        weak: Vec::new(),
    }
}

/// Append the cells of disk nibbles (Apple II and Macintosh: 8 cells each,
/// first bit first).
fn nibble_cells(cells: &mut Vec<u8>, b: &[u8]) {
    for &x in b {
        for k in (0..8).rev() {
            cells.push((x >> k) & 1);
        }
    }
}

/// Append `n` self-sync bytes (FF and two zero cells).
fn self_sync(cells: &mut Vec<u8>, n: usize) {
    for _ in 0..n {
        nibble_cells(cells, &[0xFF]);
        cells.extend_from_slice(&[0, 0]);
    }
}

/// An Apple II 5-and-3 (DOS 3.2) track: `sectors` are the 256-byte
/// contents of sectors 0-12 in the order written; sectors in `bad` get a
/// wrong checksum.
pub fn apple2_13_track(
    track: u8,
    sectors: &[(u8, Vec<u8>)],
    volume: u8,
    bad: &[u8],
    total: usize,
) -> CellTrack {
    let mut cells = Vec::with_capacity(total);
    let table = crate::dos32::write_table();
    self_sync(&mut cells, 48);
    for (sec, data) in sectors {
        let sec = *sec;
        nibble_cells(&mut cells, &[0xD5, 0xAA, 0xB5]);
        for v in [volume, track, sec, volume ^ track ^ sec] {
            nibble_cells(&mut cells, &[(v >> 1) | 0xAA, v | 0xAA]);
        }
        nibble_cells(&mut cells, &[0xDE, 0xAA, 0xEB]);
        self_sync(&mut cells, 6);
        nibble_cells(&mut cells, &[0xD5, 0xAA, 0xAD]);
        let mut w = crate::dos32::encode_values(data);
        if bad.contains(&sec) {
            w[410] ^= 1;
        }
        let nib: Vec<u8> = w.iter().map(|&v| table[usize::from(v & 0x1F)]).collect();
        nibble_cells(&mut cells, &nib);
        nibble_cells(&mut cells, &[0xDE, 0xAA, 0xEB]);
        self_sync(&mut cells, 14);
    }
    while cells.len() + 10 <= total {
        self_sync(&mut cells, 1);
    }
    CellTrack {
        cells,
        weak: Vec::new(),
    }
}

/// A Macintosh GCR track. `sectors` are in the order written (see
/// [`crate::mac::interleave`]); `cyl` and `head` come from each sector;
/// `bad_crc`, `bad_id`, `no_data`, `weak` and `crc_of` damage it as for
/// IBM tracks.
pub fn mac_track(sectors: &[SynthSector], format: u8, total: usize) -> CellTrack {
    let mut cells = Vec::with_capacity(total);
    let mut weak = Vec::new();
    self_sync(&mut cells, 64);
    for s in sectors {
        nibble_cells(&mut cells, &[0xD5, 0xAA, 0x96]);
        let mut a = crate::mac::address(s.cyl, s.head, s.sector, format);
        if s.bad_id {
            a[4] ^= 1;
        }
        nibble_cells(&mut cells, &crate::mac::to_nibbles(&a));
        nibble_cells(&mut cells, &[0xDE, 0xAA, 0xFF]);
        self_sync(&mut cells, 5);
        if !s.no_data {
            nibble_cells(&mut cells, &[0xD5, 0xAA, 0xAD]);
            nibble_cells(&mut cells, &crate::mac::to_nibbles(&[s.sector]));
            let field = |d: &[u8]| {
                let mut f = s.tags.clone();
                f.resize(crate::mac::TAGS, 0);
                f.extend_from_slice(d);
                f.resize(crate::mac::FIELD, 0);
                f
            };
            let mut w = crate::mac::encode(&field(&s.data));
            if let Some(other) = &s.crc_of {
                let c = crate::mac::encode(&field(other));
                let n = w.len();
                w[n - 4..].copy_from_slice(&c[n - 4..]);
            }
            if s.bad_crc {
                let n = w.len();
                w[n - 1] ^= 1;
            }
            let start = cells.len();
            nibble_cells(&mut cells, &crate::mac::to_nibbles(&w));
            if let Some(r) = &s.weak {
                // Roughly: 4 nibbles carry 3 bytes, after the 12 tags.
                let at = |b: usize| start + (b + 12) * 4 / 3 * 8;
                weak.push(at(r.start.min(512))..at(r.end.min(512)));
            }
            nibble_cells(&mut cells, &[0xDE, 0xAA, 0xFF]);
        }
        self_sync(&mut cells, 12);
    }
    while cells.len() + 10 <= total {
        self_sync(&mut cells, 1);
    }
    CellTrack { cells, weak }
}

/// Cells of one revolution of a Macintosh track at its zone speed.
pub fn mac_cells_per_rev(cyl: u16) -> usize {
    let zone = usize::from((cyl / 16).min(4) as u8);
    (60e9 / crate::mac::ZONE_RPM[zone] / crate::mac::CELL_NS) as usize
}

/// A Commodore 1541 track. The track number is each sector's `cyl` + 1;
/// `id` is the disk ID (ID byte 1, ID byte 2); `bad_crc`, `bad_id`,
/// `no_data`, `weak` and `crc_of` damage a sector as for IBM tracks.
pub fn c64_track(sectors: &[SynthSector], id: [u8; 2], total: usize) -> CellTrack {
    let mut cells = Vec::with_capacity(total);
    let mut weak = Vec::new();
    let raw = |cells: &mut Vec<u8>, b: u8, n: usize| {
        for _ in 0..n {
            nibble_cells(cells, &[b]);
        }
    };
    raw(&mut cells, 0x55, 16);
    for s in sectors {
        let track = s.cyl + 1;
        raw(&mut cells, 0xFF, 5);
        let mut h = crate::c64::header_block(track, s.sector, id);
        if s.bad_id {
            h[1] ^= 0x10;
        }
        crate::c64::encode_cells(&h, &mut cells);
        raw(&mut cells, 0x55, 9);
        if !s.no_data {
            raw(&mut cells, 0xFF, 5);
            let mut b = crate::c64::data_block(&s.data, s.crc_of.as_deref().unwrap_or(&s.data));
            if s.bad_crc {
                b[257] ^= 0x40;
            }
            let start = cells.len();
            crate::c64::encode_cells(&b, &mut cells);
            if let Some(r) = &s.weak {
                weak.push(start + 10 * (1 + r.start.min(256))..start + 10 * (1 + r.end.min(256)));
            }
        }
        raw(&mut cells, 0x55, 8);
    }
    while cells.len() + 8 <= total {
        raw(&mut cells, 0x55, 1);
    }
    CellTrack { cells, weak }
}

/// Cells of one revolution of a 1541 track (300 rpm) at its zone's rate.
pub fn c64_cells_per_rev(track: u8) -> usize {
    (200e6 / crate::c64::zone_cell_ns(crate::c64::zone(track))) as usize
}

/// A G64 image: `tracks` are (half track index, cells of one revolution,
/// speed zone).
pub fn write_g64(tracks: &[(u8, Vec<u8>, u8)]) -> Vec<u8> {
    let n = 84usize;
    let packed: Vec<(u8, Vec<u8>, u8)> = tracks
        .iter()
        .map(|(h, cells, z)| {
            let b = cells
                .chunks(8)
                .map(|c| {
                    let mut v = c.iter().fold(0u8, |a, &x| (a << 1) | (x & 1));
                    v <<= 8 - c.len();
                    v
                })
                .collect();
            (*h, b, *z)
        })
        .collect();
    let max = packed
        .iter()
        .map(|t| t.1.len())
        .max()
        .unwrap_or(0)
        .max(7928);
    let mut d = Vec::new();
    d.extend_from_slice(b"GCR-1541");
    d.push(0);
    d.push(n as u8);
    d.extend_from_slice(&(max as u16).to_le_bytes());
    d.resize(12 + 8 * n, 0);
    for (h, b, z) in &packed {
        let h = usize::from(*h);
        if h >= n {
            continue;
        }
        let off = d.len() as u32;
        d[12 + 4 * h..16 + 4 * h].copy_from_slice(&off.to_le_bytes());
        d[12 + 4 * n + 4 * h..16 + 4 * n + 4 * h].copy_from_slice(&u32::from(*z).to_le_bytes());
        d.extend_from_slice(&(b.len() as u16).to_le_bytes());
        d.extend_from_slice(b);
        d.resize(d.len() + (max - b.len()), 0x55);
    }
    d
}

/// Imperfections of a simulated drive.
#[derive(Debug, Clone, Copy)]
pub struct Noise {
    /// Uniform timing jitter, as a fraction of a cell (+-).
    pub jitter: f64,
    /// Speed wobble amplitude over a revolution (fraction).
    pub drift: f64,
    /// Constant speed error (1.02 = 2 % slow).
    pub speed: f64,
    pub seed: u64,
}

impl Default for Noise {
    fn default() -> Noise {
        Noise {
            jitter: 0.0,
            drift: 0.0,
            speed: 1.0,
            seed: 1,
        }
    }
}

/// Flux for `revs` revolutions of a cell track, starting at the index.
pub fn cells_to_flux(
    t: &CellTrack,
    cell_ns: f64,
    revs: usize,
    noise: &Noise,
    cyl: u8,
    head: u8,
) -> FluxTrack {
    let mut rng = Rng(noise.seed ^ (u64::from(cyl) << 8 | u64::from(head)));
    let mut f = FluxTrack {
        cyl,
        head,
        ..Default::default()
    };
    let n = t.cells.len().max(1);
    let mut since = 0.0f64;
    for _ in 0..revs {
        f.index.push(f.flux_ns.len());
        let mut rev = 0.0f64;
        let mut last_weak_one = false;
        for (i, &c) in t.cells.iter().enumerate() {
            let phase = i as f64 / n as f64 * std::f64::consts::TAU;
            let dt = cell_ns * noise.speed * (1.0 + noise.drift * phase.sin());
            since += dt;
            rev += dt;
            let weak = t.weak.iter().any(|r| r.contains(&i));
            let one = if weak {
                // Random transitions, at least one cell apart.
                let v = !last_weak_one && rng.unit() < 0.4;
                last_weak_one = v;
                v
            } else {
                c == 1
            };
            if one {
                let j = (rng.unit() * 2.0 - 1.0) * noise.jitter * cell_ns;
                let v = (since + j).max(1.0);
                f.flux_ns.push(v.round() as u32);
                since -= v;
            }
        }
        f.rev_ns.push(rev);
    }
    f
}

/// A SuperCard Pro image of the tracks (25 ns resolution, index-aligned
/// revolutions as in each track's `index`).
pub fn write_scp(tracks: &[FluxTrack]) -> Vec<u8> {
    let revs = tracks
        .iter()
        .map(|t| t.index.len())
        .min()
        .unwrap_or(1)
        .clamp(1, 255);
    let mut d = vec![0u8; 0x10 + 168 * 4];
    d[..3].copy_from_slice(b"SCP");
    d[3] = 0x25;
    d[4] = 0x80;
    d[5] = revs as u8;
    let idx = |t: &FluxTrack| usize::from(t.cyl) * 2 + usize::from(t.head);
    d[6] = tracks.iter().map(idx).min().unwrap_or(0) as u8;
    d[7] = tracks.iter().map(idx).max().unwrap_or(0) as u8;
    d[8] = 0x01; // index aligned
    for t in tracks {
        let off = d.len();
        let i = idx(t);
        if i >= 168 {
            continue;
        }
        d[0x10 + 4 * i..0x14 + 4 * i].copy_from_slice(&(off as u32).to_le_bytes());
        d.extend_from_slice(b"TRK");
        d.push(i as u8);
        let hdr = d.len();
        d.resize(hdr + 12 * revs, 0);
        for r in 0..revs {
            let a = t.index[r];
            let b = t.index.get(r + 1).copied().unwrap_or(t.flux_ns.len());
            let data_off = d.len() - off;
            let mut count = 0u32;
            for &ns in &t.flux_ns[a..b] {
                let mut ticks = (f64::from(ns) / 25.0).round().max(1.0) as u64;
                while ticks >= 65536 {
                    d.extend_from_slice(&[0, 0]);
                    count += 1;
                    ticks -= 65536;
                }
                if ticks == 0 {
                    ticks = 1;
                }
                d.extend_from_slice(&(ticks as u16).to_be_bytes());
                count += 1;
            }
            let rt = t.rev_ns.get(r).copied().unwrap_or(0.0) / 25.0;
            let h = hdr + 12 * r;
            d[h..h + 4].copy_from_slice(&(rt as u32).to_le_bytes());
            d[h + 4..h + 8].copy_from_slice(&count.to_le_bytes());
            d[h + 8..h + 12].copy_from_slice(&(data_off as u32).to_le_bytes());
        }
    }
    let sum = d[0x10..]
        .iter()
        .fold(0u32, |a, &b| a.wrapping_add(u32::from(b)));
    d[0x0C..0x10].copy_from_slice(&sum.to_le_bytes());
    d
}

/// A KryoFlux stream file of one track.
pub fn write_kryoflux(t: &FluxTrack) -> Vec<u8> {
    let mut d = Vec::new();
    let info =
        format!("name=drivesalvage synth, version=0, sck={DEFAULT_SCK}, ick={DEFAULT_ICK}\0");
    d.extend_from_slice(&[0x0D, 0x04]);
    d.extend_from_slice(&(info.len() as u16).to_le_bytes());
    d.extend_from_slice(info.as_bytes());
    let mut sp = 0u32;
    let mut time_ns = 0.0f64;
    let mut next_index = t.index.iter().peekable();
    for (i, &ns) in t.flux_ns.iter().enumerate() {
        while next_index.peek().is_some_and(|&&p| p == i) {
            next_index.next();
            let ick = (time_ns * DEFAULT_ICK / 1e9) as u32;
            d.extend_from_slice(&[0x0D, 0x02, 12, 0]);
            d.extend_from_slice(&sp.to_le_bytes());
            d.extend_from_slice(&0u32.to_le_bytes());
            d.extend_from_slice(&ick.to_le_bytes());
        }
        if i % 5000 == 4999 {
            d.extend_from_slice(&[0x0D, 0x01, 8, 0]);
            d.extend_from_slice(&sp.to_le_bytes());
            d.extend_from_slice(&1u32.to_le_bytes());
        }
        time_ns += f64::from(ns);
        let mut v = (f64::from(ns) * DEFAULT_SCK / 1e9).round().max(1.0) as u64;
        while v > 0xFFFF {
            d.push(0x0B);
            sp += 1;
            v -= 0x10000;
        }
        let v = v as u32;
        if (0x0E..=0xFF).contains(&v) {
            d.push(v as u8);
            sp += 1;
        } else if v < 0x800 {
            d.push((v >> 8) as u8);
            d.push(v as u8);
            sp += 2;
        } else {
            d.extend_from_slice(&[0x0C, (v >> 8) as u8, v as u8]);
            sp += 3;
        }
    }
    // A final index after the last revolution.
    let ick = (time_ns * DEFAULT_ICK / 1e9) as u32;
    d.extend_from_slice(&[0x0D, 0x02, 12, 0]);
    d.extend_from_slice(&sp.to_le_bytes());
    d.extend_from_slice(&0u32.to_le_bytes());
    d.extend_from_slice(&ick.to_le_bytes());
    d.extend_from_slice(&[0x0D, 0x03, 8, 0]);
    d.extend_from_slice(&sp.to_le_bytes());
    d.extend_from_slice(&0u32.to_le_bytes());
    d.extend_from_slice(&[0x0D, 0x0D, 0x0D, 0x0D]);
    d
}

/// An HFE v1 image: `tracks[cyl][head]` cells (one revolution each).
pub fn write_hfe(tracks: &[Vec<Vec<u8>>], bitrate_kbps: u16, rpm: u16, encoding: u8) -> Vec<u8> {
    let sides = tracks.iter().map(Vec::len).max().unwrap_or(1).clamp(1, 2) as u8;
    let mut d = vec![0xFFu8; 1024];
    d[..8].copy_from_slice(b"HXCPICFE");
    d[8] = 0;
    d[9] = tracks.len() as u8;
    d[10] = sides;
    d[11] = encoding;
    d[12..14].copy_from_slice(&bitrate_kbps.to_le_bytes());
    d[14..16].copy_from_slice(&rpm.to_le_bytes());
    d[16] = 0x07;
    d[17] = 0x01;
    d[18..20].copy_from_slice(&1u16.to_le_bytes());
    d[20] = 0x00;
    d[21] = 0xFF;
    let to_bytes = |cells: &[u8]| -> Vec<u8> {
        cells
            .chunks(8)
            .map(|c| {
                c.iter()
                    .enumerate()
                    .fold(0u8, |b, (k, &x)| b | ((x & 1) << k))
            })
            .collect()
    };
    let mut list = Vec::new();
    for t in tracks {
        let s0 = t.first().map(|c| to_bytes(c)).unwrap_or_default();
        let s1 = t.get(1).map(|c| to_bytes(c)).unwrap_or_default();
        let per = s0.len().max(s1.len());
        let off = d.len() / 512;
        let blocks = per.div_ceil(256);
        for b in 0..blocks {
            for side in [&s0, &s1] {
                let mut chunk = side
                    .get(b * 256..((b + 1) * 256).min(side.len()))
                    .unwrap_or(&[])
                    .to_vec();
                chunk.resize(256, 0x55);
                d.extend_from_slice(&chunk);
            }
        }
        list.push((off as u16, (per * 2) as u16));
    }
    for (i, (off, len)) in list.iter().enumerate() {
        d[512 + 4 * i..514 + 4 * i].copy_from_slice(&off.to_le_bytes());
        d[514 + 4 * i..516 + 4 * i].copy_from_slice(&len.to_le_bytes());
    }
    d
}

/// An ImageDisk file of the tracks.
pub fn write_imd(tracks: &[SecTrack], comment: &str) -> Vec<u8> {
    let mut d = format!("IMD 1.18: 23/12/2026 12:00:00\r\n{comment}").into_bytes();
    d.push(0x1A);
    for t in tracks {
        let fm = t.encoding == Encoding::IbmFm;
        let rate = t.rate_kbps.unwrap_or(250.0);
        let mode = match (fm, rate as u32) {
            (true, 500) => 0,
            (true, 300) => 1,
            (true, _) => 2,
            (false, 500) => 3,
            (false, 300) => 4,
            (false, _) => 5,
        };
        let code = t.sectors.first().map_or(2, |s| s.size_code);
        let cmap = t.sectors.iter().any(|s| s.cyl != t.cyl);
        let hmap = t.sectors.iter().any(|s| s.head != t.head);
        d.extend_from_slice(&[
            mode,
            t.cyl,
            t.head | if cmap { 0x80 } else { 0 } | if hmap { 0x40 } else { 0 },
            t.sectors.len() as u8,
            code,
        ]);
        d.extend(t.sectors.iter().map(|s| s.sector));
        if cmap {
            d.extend(t.sectors.iter().map(|s| s.cyl));
        }
        if hmap {
            d.extend(t.sectors.iter().map(|s| s.head));
        }
        for s in &t.sectors {
            if s.status == SectorStatus::NoData {
                d.push(0);
                continue;
            }
            let same = s.data.iter().all(|&b| b == s.data[0]);
            let mut typ = if same { 2 } else { 1 };
            if s.deleted {
                typ += 2;
            }
            if s.status == SectorStatus::Bad {
                typ += 4;
            }
            d.push(typ);
            if same {
                d.push(s.data[0]);
            } else {
                d.extend_from_slice(&s.data);
            }
        }
    }
    d
}

/// A Teledisk file of the tracks, plain or with advanced compression.
pub fn write_td0(tracks: &[SecTrack], advanced: bool, comment: Option<&str>) -> Vec<u8> {
    let fm_disk = tracks.iter().all(|t| t.encoding == Encoding::IbmFm);
    let rate = tracks.first().and_then(|t| t.rate_kbps).unwrap_or(250.0);
    let sides = if tracks.iter().any(|t| t.head == 1) {
        2
    } else {
        1
    };
    let mut h = vec![
        if advanced { b't' } else { b'T' },
        if advanced { b'd' } else { b'D' },
        0,
        0,
        21,
        match rate as u32 {
            500 => 2,
            300 => 1,
            _ => 0,
        } | if fm_disk { 0x80 } else { 0 },
        2,
        if comment.is_some() { 0x80 } else { 0 },
        0,
        sides,
    ];
    let c = header_crc(&h);
    h.extend_from_slice(&c.to_le_bytes());
    let mut b = Vec::new();
    if let Some(text) = comment {
        let t = text.replace('\n', "\0");
        b.extend_from_slice(&[0, 0]);
        b.extend_from_slice(&(t.len() as u16).to_le_bytes());
        b.extend_from_slice(&[126, 11, 23, 12, 0, 0]);
        b.extend_from_slice(t.as_bytes());
    }
    for (ti, t) in tracks.iter().enumerate() {
        let fm = t.encoding == Encoding::IbmFm && !fm_disk;
        b.extend_from_slice(&[
            t.sectors.len() as u8,
            t.cyl,
            t.head | if fm { 0x80 } else { 0 },
            0,
        ]);
        for (si, s) in t.sectors.iter().enumerate() {
            let mut flags = 0u8;
            if s.status == SectorStatus::Bad {
                flags |= 0x02;
            }
            if s.deleted {
                flags |= 0x04;
            }
            if s.status == SectorStatus::NoData {
                flags |= 0x20;
            }
            b.extend_from_slice(&[s.cyl, s.head, s.sector, s.size_code, flags, 0]);
            if flags & 0x20 != 0 {
                continue;
            }
            let pattern = s.data.len() >= 2 && s.data.chunks(2).all(|c| c == &s.data[..2]);
            let blk: Vec<u8> = if pattern {
                let mut v = vec![1];
                v.extend_from_slice(&((s.data.len() / 2) as u16).to_le_bytes());
                v.extend_from_slice(&s.data[..2]);
                v
            } else if (ti + si) % 2 == 0 {
                // Method 2: alternate literal runs of 64 and a 2-byte repeat.
                let mut v = vec![2];
                for chunk in s.data.chunks(64) {
                    v.push(0);
                    v.push(chunk.len() as u8);
                    v.extend_from_slice(chunk);
                }
                v
            } else {
                let mut v = vec![0];
                v.extend_from_slice(&s.data);
                v
            };
            b.extend_from_slice(&(blk.len() as u16).to_le_bytes());
            b.extend_from_slice(&blk);
        }
    }
    b.push(0xFF);
    if advanced {
        h.extend_from_slice(&lzhuf::compress(&b));
    } else {
        h.extend_from_slice(&b);
    }
    h
}
