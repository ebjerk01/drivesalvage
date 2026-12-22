// SPDX-License-Identifier: GPL-3.0-or-later
//! JPEG: marker walk, and a sequential Huffman decoder that works MCU by MCU so
//! it can say exactly which MCU rows survive a hole.
//!
//! # Provenance
//!
//! Written from ITU-T T.81 (09/92) only: the marker codes and segment syntax
//! (B.1, B.2.2-B.2.4, B.3, B.4, Table B.1), the frame / MCU geometry (A.1.1,
//! A.2), Huffman table generation and decoding (C.2, F.2.2.3 DECODE with
//! MINCODE / MAXCODE / VALPTR), RECEIVE / EXTEND (F.2.2.1, F.2.2.4), byte
//! stuffing and restart markers (B.1.1.5, F.1.2.3, E.1.4), the inverse DCT
//! formula (A.3.3), the zig-zag order (Figure A.6) and progressive DC first
//! scans (G.1.2.1); from JFIF 1.02 (the YCbCr to RGB equations) and Adobe
//! Technical Note 5116 (APP14 colour transform flag). The IDCT is the direct
//! separable floating-point form of the A.3.3 equation. No decoder source
//! code (libjpeg, libjpeg-turbo, stb, image-rs, ...) was read.
//!
//! # What is decoded
//!
//! Baseline (SOF0) and extended sequential (SOF1, 8 and 12 bit) Huffman
//! frames, interleaved and non-interleaved scans, any sampling factors (the
//! report names 4:4:4, 4:2:2, 4:2:0 and 4:1:1), restart intervals. A minimum
//! coded unit (MCU) is accepted only if decoding it raised no error and none of
//! the bytes holding its bits is unrescued; the first MCU that fails ends the
//! run, and with restart markers decoding starts again at the first restart
//! marker after the failure. The interval index after a hole is fixed from the
//! marker's number modulo 8, the byte distance, and, when the rest of the scan
//! decodes to its end, by counting back from the end of the scan.
//!
//! Progressive (SOF2) frames: the scans are listed with whether they are
//! complete before the damage; the DC first scans are decoded for a 1:8
//! (blocky) preview. Lossless, hierarchical and arithmetic-coded frames are
//! reported, not decoded.

use serde::Serialize;

use crate::canvas::Canvas;
use crate::{AnalyzeOptions, Details, Holes, Outcome, Usable, MAX_DIMENSION, MAX_PIXELS};

/// One scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScanInfo {
    /// Component identifiers in the scan.
    pub components: Vec<u8>,
    /// Spectral selection start.
    pub ss: u8,
    /// Spectral selection end.
    pub se: u8,
    /// Successive approximation high bit.
    pub ah: u8,
    /// Successive approximation low bit.
    pub al: u8,
    /// File offset of the SOS marker.
    pub offset: u64,
    /// One past the last entropy-coded byte.
    pub end: u64,
    /// Whether no byte of the scan (header and data) is damaged.
    pub complete: bool,
}

/// Decoding restarted after damage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Resync {
    /// File offset of the restart marker decoding resumed at.
    pub offset: u64,
    /// Its number (RST0..RST7).
    pub marker: u8,
    /// First MCU (or block, in a non-interleaved scan) decoded from there.
    pub unit: u64,
    /// Units decoded from there.
    pub units: u64,
    /// Whether `unit` is an estimate (the hole may hide a multiple of eight
    /// restart intervals more or less).
    pub estimated: bool,
}

/// JPEG findings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JpegInfo {
    /// Coding process: `baseline`, `extended sequential`, `progressive`,
    /// `lossless`, ... (`unknown` when no frame header was read).
    pub process: String,
    /// Sample precision in bits.
    pub precision: u8,
    /// Components (1 grey, 3 YCbCr or RGB, 4 CMYK / YCCK).
    pub components: u8,
    /// Sampling factors, e.g. `4:2:0 (2x2,1x1,1x1)`.
    pub sampling: String,
    /// MCU size in pixels.
    pub mcu_width: u32,
    /// MCU size in pixels.
    pub mcu_height: u32,
    /// MCUs per MCU row.
    pub mcus_per_row: u64,
    /// Restart interval in MCUs (0: no restart markers).
    pub restart_interval: u32,
    /// JFIF APP0 present.
    pub jfif: bool,
    /// Exif APP1 present.
    pub exif: bool,
    /// Adobe APP14 colour transform, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adobe_transform: Option<u8>,
    /// Scans in file order.
    pub scans: Vec<ScanInfo>,
    /// Where decoding started again after damage.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub resyncs: Vec<Resync>,
    /// The first decoding problem: damage or a decode error, with its offset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_failure: Option<String>,
    /// An EOI marker was found.
    pub eoi: bool,
}

impl JpegInfo {
    fn empty() -> Self {
        JpegInfo {
            process: "unknown".into(),
            precision: 0,
            components: 0,
            sampling: String::new(),
            mcu_width: 0,
            mcu_height: 0,
            mcus_per_row: 0,
            restart_interval: 0,
            jfif: false,
            exif: false,
            adobe_transform: None,
            scans: Vec::new(),
            resyncs: Vec::new(),
            first_failure: None,
            eoi: false,
        }
    }
}

/// Zig-zag index -> natural (row-major) index, generated from Figure A.6:
/// anti-diagonals walked alternately up and down.
fn zigzag() -> [usize; 64] {
    let mut z = [0usize; 64];
    let mut k = 0;
    for s in 0..15usize {
        let lo = s.saturating_sub(7);
        let hi = s.min(7);
        let rows: Vec<usize> = if s % 2 == 0 {
            (lo..=hi).rev().collect()
        } else {
            (lo..=hi).collect()
        };
        for r in rows {
            z[k] = r * 8 + (s - r);
            k += 1;
        }
    }
    z
}

/// `c[x][u] = C(u) cos((2x+1) u pi / 16)`, C(0) = 1/sqrt(2).
fn idct_table() -> [[f32; 8]; 8] {
    let mut t = [[0f32; 8]; 8];
    for (x, row) in t.iter_mut().enumerate() {
        for (u, v) in row.iter_mut().enumerate() {
            let c = if u == 0 {
                std::f64::consts::FRAC_1_SQRT_2
            } else {
                1.0
            };
            *v = (c * (((2 * x + 1) * u) as f64 * std::f64::consts::PI / 16.0).cos()) as f32;
        }
    }
    t
}

/// Inverse DCT of dequantised coefficients (natural order) into 8x8 samples
/// with level shift and clamping (A.3.1, A.3.3); 12-bit output is scaled to 8.
fn idct(coef: &[i32; 64], t: &[[f32; 8]; 8], precision: u8, out: &mut [u8; 64]) {
    let mut tmp = [0f32; 64];
    // tmp[v][x] = sum_u S[v][u] c[x][u]
    for v in 0..8 {
        for x in 0..8 {
            let mut s = 0f32;
            for u in 0..8 {
                s += coef[v * 8 + u] as f32 * t[x][u];
            }
            tmp[v * 8 + x] = s;
        }
    }
    let (shift, max) = if precision == 12 {
        (2048f32, 4095f32)
    } else {
        (128f32, 255f32)
    };
    for y in 0..8 {
        for x in 0..8 {
            let mut s = 0f32;
            for v in 0..8 {
                s += t[y][v] * tmp[v * 8 + x];
            }
            let val = (s / 4.0 + shift).round().clamp(0.0, max);
            out[y * 8 + x] = if precision == 12 {
                (val as u32 >> 4) as u8
            } else {
                val as u8
            };
        }
    }
}

/// A Huffman table in the F.2.2.3 form.
#[derive(Debug, Clone)]
struct Huff {
    maxcode: [i32; 17],
    mincode: [i32; 17],
    valptr: [i32; 17],
    vals: Vec<u8>,
}

impl Huff {
    /// From BITS (16 counts) and HUFFVAL (C.2 code generation).
    fn new(counts: &[u8], vals: &[u8]) -> Option<Huff> {
        let mut h = Huff {
            maxcode: [-1; 17],
            mincode: [0; 17],
            valptr: [0; 17],
            vals: vals.to_vec(),
        };
        let mut code = 0i32;
        let mut k = 0i32;
        for l in 1..=16 {
            let n = i32::from(counts[l - 1]);
            if n > 0 {
                h.valptr[l] = k;
                h.mincode[l] = code;
                code += n;
                k += n;
                h.maxcode[l] = code - 1;
                if code > (1 << l) {
                    return None;
                }
            }
            code <<= 1;
        }
        if k as usize != vals.len() {
            return None;
        }
        Some(h)
    }

    fn decode(&self, b: &mut Bits) -> Result<u8, Fail> {
        let mut code = b.bit()? as i32;
        for l in 1..=16 {
            if code <= self.maxcode[l] {
                let i = self.valptr[l] + code - self.mincode[l];
                return self.vals.get(i as usize).copied().ok_or(Fail::Code);
            }
            code = (code << 1) | b.bit()? as i32;
        }
        Err(Fail::Code)
    }
}

/// Why a unit did not decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fail {
    /// A marker where entropy-coded data was expected.
    Marker(usize),
    /// The data ended.
    End,
    /// An invalid Huffman code or coefficient.
    Code,
}

/// Bit reader over entropy-coded data (B.1.1.5: 0xFF 0x00 is a data 0xFF).
#[derive(Debug, Clone)]
struct Bits<'a> {
    d: &'a [u8],
    end: usize,
    /// Next byte to load.
    pos: usize,
    /// Index of the byte holding the current bits.
    cur_at: usize,
    cur: u8,
    left: u8,
}

impl<'a> Bits<'a> {
    fn new(d: &'a [u8], pos: usize, end: usize) -> Self {
        Bits {
            d,
            end: end.min(d.len()),
            pos,
            cur_at: pos,
            cur: 0,
            left: 0,
        }
    }

    fn bit(&mut self) -> Result<u32, Fail> {
        if self.left == 0 {
            if self.pos >= self.end {
                return Err(Fail::End);
            }
            let b = self.d[self.pos];
            self.cur_at = self.pos;
            if b == 0xFF {
                match self.d.get(self.pos + 1) {
                    Some(0) if self.pos + 1 < self.end => self.pos += 2,
                    Some(_) => return Err(Fail::Marker(self.pos)),
                    None => return Err(Fail::End),
                }
            } else {
                self.pos += 1;
            }
            self.cur = b;
            self.left = 8;
        }
        self.left -= 1;
        Ok(u32::from(self.cur >> self.left) & 1)
    }

    fn bits(&mut self, n: u8) -> Result<i32, Fail> {
        let mut v = 0i32;
        for _ in 0..n {
            v = (v << 1) | self.bit()? as i32;
        }
        Ok(v)
    }

    /// RECEIVE + EXTEND (F.2.2.1).
    fn extend(&mut self, s: u8) -> Result<i32, Fail> {
        if s == 0 {
            return Ok(0);
        }
        if s > 16 {
            return Err(Fail::Code);
        }
        let v = self.bits(s)?;
        Ok(if v < (1 << (s - 1)) {
            v - (1 << s) + 1
        } else {
            v
        })
    }

    /// Index of the byte the next bit comes from.
    fn next_byte(&self) -> usize {
        if self.left > 0 {
            self.cur_at
        } else {
            self.pos
        }
    }

    /// One past the last byte consumed (a stuffed 0x00 included).
    fn consumed_end(&self) -> usize {
        if self.left > 0 {
            self.pos
        } else {
            self.pos.max(self.cur_at)
        }
    }

    /// Drop the rest of the current byte (before a marker).
    fn align(&mut self) {
        self.left = 0;
    }
}

#[derive(Debug, Clone)]
struct Comp {
    id: u8,
    h: usize,
    v: usize,
    tq: usize,
    /// Blocks per line / column covering whole MCUs.
    bw: usize,
    bh: usize,
    /// Blocks per line / column of a non-interleaved scan (A.2.2).
    nw: usize,
    nh: usize,
    plane: Vec<u8>,
    done: Vec<bool>,
}

#[derive(Debug, Clone)]
struct Frame {
    sof: u8,
    precision: u8,
    width: usize,
    height: usize,
    hmax: usize,
    vmax: usize,
    mcux: usize,
    mcuy: usize,
    comps: Vec<Comp>,
    /// Offset of the 2-byte height field in the file.
    height_at: usize,
}

impl Frame {
    fn progressive(&self) -> bool {
        matches!(self.sof, 0xC2 | 0xC6 | 0xCA | 0xCE)
    }

    fn sequential_huffman(&self) -> bool {
        matches!(self.sof, 0xC0 | 0xC1)
    }
}

fn process_name(sof: u8) -> &'static str {
    match sof {
        0xC0 => "baseline",
        0xC1 => "extended sequential",
        0xC2 => "progressive",
        0xC3 => "lossless",
        0xC5 => "differential sequential (hierarchical)",
        0xC6 => "differential progressive (hierarchical)",
        0xC7 => "differential lossless (hierarchical)",
        0xC9 => "extended sequential, arithmetic coding",
        0xCA => "progressive, arithmetic coding",
        0xCB => "lossless, arithmetic coding",
        0xCD..=0xCF => "hierarchical, arithmetic coding",
        _ => "unknown",
    }
}

fn sampling_name(comps: &[Comp]) -> String {
    let f: Vec<String> = comps.iter().map(|c| format!("{}x{}", c.h, c.v)).collect();
    let f = f.join(",");
    if comps.len() == 3 && comps[1].h == comps[2].h && comps[1].v == comps[2].v {
        let (y, c) = (&comps[0], &comps[1]);
        let name = match (
            y.h / c.h.max(1),
            y.v / c.v.max(1),
            y.h % c.h.max(1) + y.v % c.v.max(1),
        ) {
            (1, 1, 0) => Some("4:4:4"),
            (2, 1, 0) => Some("4:2:2"),
            (2, 2, 0) => Some("4:2:0"),
            (4, 1, 0) => Some("4:1:1"),
            (1, 2, 0) => Some("4:4:0"),
            _ => None,
        };
        if let Some(n) = name {
            return format!("{n} ({f})");
        }
    }
    if comps.len() == 1 {
        return format!("grey ({f})");
    }
    f
}

struct ScanComp {
    ci: usize,
    td: usize,
    ta: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Sequential: DC + AC.
    Sequential,
    /// Progressive DC first scan.
    DcFirst(u8),
}

/// A run of units decoded from one start position.
#[derive(Debug, Clone)]
struct Seg {
    start: usize,
    first: u64,
    units: u64,
    estimated: bool,
    marker: Option<u8>,
    /// Ended at a non-restart marker (the end of the scan) without failing.
    reached_end: bool,
}

/// How a segment run ended.
struct RunEnd {
    units: u64,
    /// Byte where the failure was found (for the resync search).
    stop: usize,
    reached_end: bool,
    failure: Option<String>,
    /// Bit position after the last unit completing an MCU row (unit count,
    /// byte holding the bits, bits left in it).
    row_ends: Vec<(u64, usize, u8)>,
}

struct Decoder<'a> {
    d: &'a [u8],
    holes: &'a Holes,
    zz: [usize; 64],
    idct: [[f32; 8]; 8],
    q: [Option<[u16; 64]>; 4],
    dc: [Option<Huff>; 4],
    ac: [Option<Huff>; 4],
    ri: u64,
    frame: Option<Frame>,
    planes: bool,
}

impl Decoder<'_> {
    fn unit_blocks(&self, sc: &[ScanComp], u: u64) -> Vec<(usize, usize, usize)> {
        // (component index, block row, block column)
        let f = self.frame.as_ref().expect("frame");
        let mut v = Vec::new();
        if sc.len() == 1 {
            let c = &f.comps[sc[0].ci];
            let nw = c.nw.max(1) as u64;
            v.push((sc[0].ci, (u / nw) as usize, (u % nw) as usize));
        } else {
            let mx = (u % f.mcux as u64) as usize;
            let my = (u / f.mcux as u64) as usize;
            for s in sc {
                let c = &f.comps[s.ci];
                for by in 0..c.v {
                    for bx in 0..c.h {
                        v.push((s.ci, my * c.v + by, mx * c.h + bx));
                    }
                }
            }
        }
        v
    }

    fn total_units(&self, sc: &[ScanComp]) -> u64 {
        let f = self.frame.as_ref().expect("frame");
        if sc.len() == 1 {
            let c = &f.comps[sc[0].ci];
            c.nw as u64 * c.nh as u64
        } else {
            f.mcux as u64 * f.mcuy as u64
        }
    }

    /// Units per MCU row of the scan.
    fn units_per_row(&self, sc: &[ScanComp]) -> u64 {
        let f = self.frame.as_ref().expect("frame");
        if sc.len() == 1 {
            let c = &f.comps[sc[0].ci];
            c.nw as u64 * c.v as u64
        } else {
            f.mcux as u64
        }
    }

    /// Decode one unit's blocks into `out` (dequantised, natural order).
    fn unit(
        &self,
        b: &mut Bits,
        sc: &[ScanComp],
        mode: Mode,
        preds: &mut [i32],
        blocks: &[(usize, usize, usize)],
        out: &mut Vec<[i32; 64]>,
    ) -> Result<(), Fail> {
        out.clear();
        let f = self.frame.as_ref().expect("frame");
        for &(ci, _, _) in blocks {
            let si = sc.iter().position(|s| s.ci == ci).ok_or(Fail::Code)?;
            let s = &sc[si];
            let q = self.q[f.comps[ci].tq].as_ref().ok_or(Fail::Code)?;
            let dc = self.dc[s.td].as_ref().ok_or(Fail::Code)?;
            let mut coef = [0i32; 64];
            let t = dc.decode(b)?;
            if t > 15 {
                return Err(Fail::Code);
            }
            let diff = b.extend(t)?;
            preds[si] = preds[si].wrapping_add(diff);
            match mode {
                Mode::DcFirst(al) => {
                    coef[0] = (preds[si] << al.min(13)).wrapping_mul(i32::from(q[0]));
                }
                Mode::Sequential => {
                    coef[0] = preds[si].wrapping_mul(i32::from(q[0]));
                    let ac = self.ac[s.ta].as_ref().ok_or(Fail::Code)?;
                    let mut k = 1usize;
                    while k < 64 {
                        let rs = ac.decode(b)?;
                        let r = usize::from(rs >> 4);
                        let sz = rs & 15;
                        if sz == 0 {
                            if r == 15 {
                                k += 16;
                                continue;
                            }
                            break;
                        }
                        k += r;
                        if k > 63 {
                            return Err(Fail::Code);
                        }
                        let v = b.extend(sz)?;
                        coef[self.zz[k]] = v.wrapping_mul(i32::from(q[k]));
                        k += 1;
                    }
                    if k > 64 {
                        return Err(Fail::Code);
                    }
                }
            }
            out.push(coef);
        }
        Ok(())
    }

    /// Store decoded blocks into the planes.
    fn commit(&mut self, blocks: &[(usize, usize, usize)], coefs: &[[i32; 64]], mode: Mode) {
        let planes = self.planes;
        let idct_t = self.idct;
        let f = self.frame.as_mut().expect("frame");
        let precision = f.precision;
        for (&(ci, by, bx), coef) in blocks.iter().zip(coefs) {
            let c = &mut f.comps[ci];
            if by >= c.bh || bx >= c.bw {
                continue;
            }
            c.done[by * c.bw + bx] = true;
            if !planes {
                continue;
            }
            let mut px = [0u8; 64];
            match mode {
                Mode::Sequential => idct(coef, &idct_t, precision, &mut px),
                Mode::DcFirst(_) => {
                    let (shift, max) = if precision == 12 {
                        (2048.0, 4095.0)
                    } else {
                        (128.0, 255.0)
                    };
                    let v = (f64::from(coef[0]) / 8.0 + shift).round().clamp(0.0, max);
                    let v = if precision == 12 {
                        (v as u32 >> 4) as u8
                    } else {
                        v as u8
                    };
                    px = [v; 64];
                }
            }
            let pw = c.bw * 8;
            for y in 0..8 {
                let row = (by * 8 + y) * pw + bx * 8;
                c.plane[row..row + 8].copy_from_slice(&px[y * 8..y * 8 + 8]);
            }
        }
    }

    /// Expect restart marker `n` (mod 8) at the reader position, skipping fill
    /// bytes. `Ok(true)`: found and consumed; `Ok(false)`: a non-restart marker
    /// (end of scan); `Err`: something else.
    fn restart(&self, b: &mut Bits, n: u8) -> Result<bool, usize> {
        b.align();
        let mut p = b.pos;
        while p + 1 < b.end && self.d[p] == 0xFF && self.d[p + 1] == 0xFF {
            p += 1;
        }
        if p + 1 >= self.d.len() || self.d[p] != 0xFF {
            return Err(p);
        }
        let m = self.d[p + 1];
        if self.holes.overlaps(p, p + 2) {
            return Err(p);
        }
        match m {
            0xD0..=0xD7 if m - 0xD0 == n % 8 => {
                b.pos = p + 2;
                Ok(true)
            }
            0xD0..=0xD7 | 0x00 => Err(p),
            _ => Ok(false),
        }
    }

    /// Decode from `start` with unit `first` until failure, the end of the
    /// scan, or `cap` units.
    #[allow(clippy::too_many_arguments)]
    fn run(
        &mut self,
        sc: &[ScanComp],
        mode: Mode,
        start: usize,
        end: usize,
        first: u64,
        cap: u64,
        write: bool,
    ) -> RunEnd {
        let mut b = Bits::new(self.d, start, end);
        let mut preds = vec![0i32; sc.len()];
        let per_row = self.units_per_row(sc).max(1);
        let mut coefs = Vec::new();
        let mut n = 0u64;
        let mut row_ends = Vec::new();
        let fail = |why: String, at: usize, n: u64, row_ends: Vec<_>| RunEnd {
            units: n,
            stop: at,
            reached_end: false,
            failure: Some(why),
            row_ends,
        };
        while n < cap {
            let u = first + n;
            if self.ri > 0 && n > 0 && u.is_multiple_of(self.ri) {
                match self.restart(&mut b, ((u / self.ri - 1) % 8) as u8) {
                    Ok(true) => preds.iter_mut().for_each(|p| *p = 0),
                    Ok(false) => {
                        return RunEnd {
                            units: n,
                            stop: b.pos,
                            reached_end: true,
                            failure: None,
                            row_ends,
                        }
                    }
                    Err(at) => {
                        return fail(
                            format!("restart marker missing or damaged at byte {at}"),
                            at,
                            n,
                            row_ends,
                        )
                    }
                }
            }
            let blocks = self.unit_blocks(sc, u);
            let at = b.next_byte();
            match self.unit(&mut b, sc, mode, &mut preds, &blocks, &mut coefs) {
                Ok(()) => {}
                Err(Fail::Marker(p)) => {
                    if self.holes.overlaps(at, p + 2) {
                        return fail(format!("damaged bytes from byte {at}"), at, n, row_ends);
                    }
                    let m = self.d.get(p + 1).copied().unwrap_or(0);
                    if !(0xD0..=0xD7).contains(&m) && at >= p.saturating_sub(1) {
                        // Only fill bits were left: the scan ended here.
                        return RunEnd {
                            units: n,
                            stop: p,
                            reached_end: true,
                            failure: None,
                            row_ends,
                        };
                    }
                    return fail(
                        format!("marker 0xFF{m:02X} inside MCU {u} at byte {p}"),
                        p,
                        n,
                        row_ends,
                    );
                }
                Err(Fail::End) => {
                    return fail(
                        format!("data ends inside MCU {u}"),
                        b.consumed_end(),
                        n,
                        row_ends,
                    )
                }
                Err(Fail::Code) => {
                    let e = b.consumed_end();
                    let why = if self.holes.overlaps(at, e.max(at + 1)) {
                        format!(
                            "damaged bytes from byte {}",
                            self.holes.next_from(at).unwrap_or(at)
                        )
                    } else {
                        format!("invalid entropy-coded data in MCU {u} near byte {e}")
                    };
                    return fail(why, at, n, row_ends);
                }
            }
            let e = b.consumed_end();
            if self.holes.overlaps(at, e) {
                return fail(
                    format!(
                        "damaged bytes from byte {}",
                        self.holes.next_from(at).unwrap_or(at)
                    ),
                    at,
                    n,
                    row_ends,
                );
            }
            if write {
                self.commit(&blocks, &coefs, mode);
            }
            n += 1;
            if (first + n).is_multiple_of(per_row) && first == 0 {
                row_ends.push((n, b.cur_at, b.left));
            }
        }
        RunEnd {
            units: n,
            stop: b.pos,
            reached_end: false,
            failure: None,
            row_ends,
        }
    }

    /// Next restart marker at or after `from` whose bytes are rescued.
    fn find_rst(&self, from: usize, end: usize) -> Option<(usize, u8)> {
        let mut p = from;
        while p + 1 < end.min(self.d.len()) {
            p = self.holes.skip(p);
            if p + 1 >= end.min(self.d.len()) {
                break;
            }
            if self.d[p] == 0xFF
                && (0xD0..=0xD7).contains(&self.d[p + 1])
                && !self.holes.overlaps(p, p + 2)
            {
                return Some((p, self.d[p + 1] - 0xD0));
            }
            p += 1;
        }
        None
    }

    /// Decode one scan: find the segments (dry run), fix their unit numbers,
    /// then decode them into the planes.
    fn scan(
        &mut self,
        sc: &[ScanComp],
        mode: Mode,
        start: usize,
        end: usize,
        info: &mut JpegInfo,
    ) -> Option<(u64, usize, u8)> {
        let total = self.total_units(sc);
        let mut segs: Vec<Seg> = Vec::new();
        let mut pos = start;
        let mut first = 0u64;
        let mut marker = None;
        let mut estimated = false;
        let mut prefix_end = None;
        let ri = self.ri;
        let n_int = if ri > 0 { total.div_ceil(ri) } else { 1 };
        // Average bytes per restart interval, for placing a resync.
        let avg = ((end - start) as f64 / n_int.max(1) as f64).max(1.0);
        let mut prev_end = 0u64;
        for _ in 0..100_000 {
            // A resynchronised segment's position is provisional, so its dry
            // run is not cut at `total - first`: it goes on to the end of the
            // scan (or the next failure) and is placed afterwards.
            let cap = total.saturating_sub(prev_end);
            let r = self.run(sc, mode, pos, end, first, cap, false);
            if segs.is_empty() {
                prefix_end = Some(r.row_ends);
                if let Some(f) = &r.failure {
                    if info.first_failure.is_none() {
                        info.first_failure = Some(f.clone());
                    }
                }
            }
            segs.push(Seg {
                start: pos,
                first,
                units: r.units,
                estimated,
                marker,
                reached_end: r.reached_end,
            });
            let next = first + r.units;
            prev_end = next;
            if next >= total || r.failure.is_none() || ri == 0 {
                break;
            }
            let Some((p, m)) = self.find_rst(r.stop.max(pos + 1), end) else {
                break;
            };
            // The interval holding the failed unit; the marker found starts
            // an interval j > cur with (j - 1) mod 8 == m. Of those, take the
            // one nearest the byte position's share of the scan.
            let cur = next / ri;
            let mut j = cur + 1;
            while (j - 1) % 8 != u64::from(m) {
                j += 1;
            }
            let est = (p - start) as f64 / avg;
            while (j + 8) as f64 <= est + 4.0 {
                j += 8;
            }
            estimated = p.saturating_sub(r.stop) as f64 > 3.5 * avg;
            if j >= n_int {
                break;
            }
            first = j * ri;
            pos = p + 2;
            marker = Some(m);
        }
        // A segment that decoded to the end of the scan is placed by counting
        // back from the end.
        let k = segs.len();
        if k > 1 {
            let prev_end = segs[k - 2].first + segs[k - 2].units;
            let last = &mut segs[k - 1];
            if last.reached_end || last.first + last.units >= total {
                let anchored = total.saturating_sub(last.units);
                let ok_mod = ri == 0
                    || last.marker.is_none_or(|m| {
                        anchored.is_multiple_of(ri) && ((anchored / ri) + 7) % 8 == u64::from(m)
                    });
                if anchored >= prev_end && ok_mod {
                    last.first = anchored;
                    last.estimated = false;
                }
            }
        }
        // Decode for real. A segment whose estimated place overlaps the one
        // before is dropped rather than drawn twice.
        let mut done_end = 0u64;
        for s in &segs {
            if s.units == 0 || s.first < done_end {
                continue;
            }
            let units = s.units.min(total.saturating_sub(s.first));
            done_end = s.first + units;
            self.run(sc, mode, s.start, end, s.first, units, true);
            if let Some(m) = s.marker {
                info.resyncs.push(Resync {
                    offset: s.start.saturating_sub(2) as u64,
                    marker: m,
                    unit: s.first,
                    units,
                    estimated: s.estimated,
                });
            }
        }
        prefix_end.and_then(|v| v.last().copied())
    }
}

fn be16(d: &[u8], p: usize) -> Option<usize> {
    Some(usize::from(*d.get(p)?) << 8 | usize::from(*d.get(p + 1)?))
}

/// End of the entropy-coded data starting at `p`: the next marker that is not
/// a restart marker, or the end of the file.
fn entropy_end(d: &[u8], mut p: usize) -> usize {
    while p + 1 < d.len() {
        if d[p] == 0xFF {
            match d[p + 1] {
                0x00 | 0xD0..=0xD7 | 0xFF => {}
                _ => return p,
            }
        }
        p += 1;
    }
    d.len()
}

/// Markers that start a header segment we know.
fn known_marker(m: u8) -> bool {
    matches!(m, 0xC0..=0xCF | 0xDA..=0xDF | 0xE0..=0xEF | 0xFE | 0xD9)
}

/// Look for the next plausible marker after a damaged length field.
fn resync_marker(d: &[u8], holes: &Holes, from: usize) -> Option<usize> {
    let mut p = from;
    while p + 3 < d.len() {
        p = holes.skip(p);
        if p + 3 >= d.len() {
            break;
        }
        if d[p] == 0xFF && known_marker(d[p + 1]) && !holes.overlaps(p, p + 4) {
            let len = be16(d, p + 2).unwrap_or(0);
            if d[p + 1] == 0xD9 || (len >= 2 && p + 2 + len <= d.len()) {
                return Some(p);
            }
        }
        p += 1;
    }
    None
}

/// Analyse a JPEG file.
pub(crate) fn analyze(d: &[u8], holes: &Holes, opts: &AnalyzeOptions) -> Outcome {
    let mut info = JpegInfo::empty();
    let mut notes = Vec::new();
    let mut dec = Decoder {
        d,
        holes,
        zz: zigzag(),
        idct: idct_table(),
        q: [None; 4],
        dc: [None, None, None, None],
        ac: [None, None, None, None],
        ri: 0,
        frame: None,
        planes: opts.preview,
    };
    let mut header_failure: Option<String> = None;
    let mut first_scan_rows: Option<(u64, usize, u8)> = None;
    let mut first_scan_done = false;
    let mut pos = 2usize;
    let mut steps = 0;
    let mut decodable = true;
    while pos < d.len() && steps < 100_000 {
        steps += 1;
        if holes.overlaps(pos, pos + 4) {
            match resync_marker(d, holes, pos) {
                Some(p) => {
                    notes.push(format!(
                        "bytes {pos}..{p} of the header are damaged; marker walk resumed at byte {p}"
                    ));
                    pos = p;
                    continue;
                }
                None => {
                    header_failure.get_or_insert(format!(
                        "marker structure damaged at byte {pos}; nothing after it could be found"
                    ));
                    break;
                }
            }
        }
        if d[pos] != 0xFF {
            // Garbage between segments: look for the next marker.
            match d[pos..].iter().position(|&b| b == 0xFF) {
                Some(i) => {
                    notes.push(format!("{i} unexpected byte(s) at byte {pos} skipped"));
                    pos += i;
                    continue;
                }
                None => break,
            }
        }
        let Some(&m) = d.get(pos + 1) else { break };
        match m {
            0xFF => {
                pos += 1;
                continue;
            }
            0xD9 => {
                info.eoi = true;
                break;
            }
            0xD8 => {
                notes.push(format!("second SOI at byte {pos}; stopped"));
                break;
            }
            0x01 | 0xD0..=0xD7 => {
                pos += 2;
                continue;
            }
            0x00 => {
                pos += 2;
                continue;
            }
            _ => {}
        }
        let Some(len) = be16(d, pos + 2) else { break };
        if len < 2 || pos + 2 + len > d.len() {
            header_failure.get_or_insert(format!("segment 0xFF{m:02X} at byte {pos} is truncated"));
            break;
        }
        let seg = &d[pos + 4..pos + 2 + len];
        let seg_end = pos + 2 + len;
        if holes.overlaps(pos, seg_end) {
            match m {
                0xE0..=0xEF | 0xFE => {
                    notes.push(format!(
                        "{} segment at byte {pos} is damaged (metadata only; skipped)",
                        if m == 0xFE {
                            "COM".to_string()
                        } else {
                            format!("APP{}", m - 0xE0)
                        }
                    ));
                    pos = seg_end;
                    continue;
                }
                _ => {
                    header_failure.get_or_insert(format!(
                        "header segment 0xFF{m:02X} at byte {pos} is damaged"
                    ));
                    decodable = false;
                    // Keep walking for the scan list.
                    if m != 0xDA {
                        pos = seg_end;
                        continue;
                    }
                }
            }
        }
        match m {
            0xE0 if seg.starts_with(b"JFIF\0") => info.jfif = true,
            0xE1 if seg.starts_with(b"Exif\0") => info.exif = true,
            0xEE if seg.starts_with(b"Adobe") && seg.len() >= 12 => {
                info.adobe_transform = Some(seg[11])
            }
            0xDB => {
                let mut p = 0;
                while p < seg.len() {
                    let pq = seg[p] >> 4;
                    let tq = usize::from(seg[p] & 15);
                    let n = if pq == 0 { 64 } else { 128 };
                    if tq > 3 || pq > 1 || p + 1 + n > seg.len() {
                        header_failure.get_or_insert(format!("invalid DQT at byte {pos}"));
                        decodable = false;
                        break;
                    }
                    let mut t = [0u16; 64];
                    for (k, v) in t.iter_mut().enumerate() {
                        *v = if pq == 0 {
                            u16::from(seg[p + 1 + k])
                        } else {
                            (u16::from(seg[p + 1 + 2 * k]) << 8) | u16::from(seg[p + 2 + 2 * k])
                        };
                    }
                    dec.q[tq] = Some(t);
                    p += 1 + n;
                }
            }
            0xC4 => {
                let mut p = 0;
                while p + 17 <= seg.len() {
                    let tc = seg[p] >> 4;
                    let th = usize::from(seg[p] & 15);
                    let counts = &seg[p + 1..p + 17];
                    let n: usize = counts.iter().map(|&c| usize::from(c)).sum();
                    if tc > 1 || th > 3 || p + 17 + n > seg.len() || n > 256 {
                        header_failure.get_or_insert(format!("invalid DHT at byte {pos}"));
                        decodable = false;
                        break;
                    }
                    let h = Huff::new(counts, &seg[p + 17..p + 17 + n]);
                    if h.is_none() {
                        header_failure
                            .get_or_insert(format!("invalid Huffman table at byte {pos}"));
                        decodable = false;
                    }
                    if tc == 0 {
                        dec.dc[th] = h;
                    } else {
                        dec.ac[th] = h;
                    }
                    p += 17 + n;
                }
            }
            0xDD if seg.len() >= 2 => dec.ri = be16(seg, 0).unwrap_or(0) as u64,
            0xC0..=0xCF if m != 0xC4 && m != 0xC8 && m != 0xCC => {
                if dec.frame.is_some() {
                    notes.push(format!("second frame header at byte {pos} ignored"));
                } else {
                    match frame(m, seg, pos + 5, opts.preview) {
                        Ok(f) => {
                            info.process = process_name(m).into();
                            info.precision = f.precision;
                            info.components = f.comps.len() as u8;
                            info.sampling = sampling_name(&f.comps);
                            info.mcu_width = (f.hmax * 8) as u32;
                            info.mcu_height = (f.vmax * 8) as u32;
                            info.mcus_per_row = f.mcux as u64;
                            dec.frame = Some(f);
                        }
                        Err(e) => {
                            info.process = process_name(m).into();
                            header_failure.get_or_insert(e);
                            decodable = false;
                        }
                    }
                }
            }
            0xDA => {
                let data_start = seg_end;
                let end = entropy_end(d, data_start);
                let ns = usize::from(*seg.first().unwrap_or(&0));
                let mut comps = Vec::new();
                let mut sc = Vec::new();
                let mut ok = (1..=4).contains(&ns) && seg.len() >= 1 + 2 * ns + 3;
                if ok {
                    for i in 0..ns {
                        let id = seg[1 + 2 * i];
                        let t = seg[2 + 2 * i];
                        comps.push(id);
                        match dec
                            .frame
                            .as_ref()
                            .and_then(|f| f.comps.iter().position(|c| c.id == id))
                        {
                            Some(ci) => sc.push(ScanComp {
                                ci,
                                td: usize::from(t >> 4).min(3),
                                ta: usize::from(t & 15).min(3),
                            }),
                            None => ok = false,
                        }
                    }
                }
                let (ss, se, a) = if seg.len() >= 1 + 2 * ns + 3 {
                    let o = 1 + 2 * ns;
                    (seg[o], seg[o + 1], seg[o + 2])
                } else {
                    (0, 0, 0)
                };
                let complete = !holes.overlaps(pos, end);
                info.scans.push(ScanInfo {
                    components: comps,
                    ss,
                    se,
                    ah: a >> 4,
                    al: a & 15,
                    offset: pos as u64,
                    end: end as u64,
                    complete,
                });
                if !ok {
                    header_failure.get_or_insert(format!("invalid scan header at byte {pos}"));
                    decodable = false;
                }
                let first = !first_scan_done;
                first_scan_done = true;
                if decodable && ok {
                    if let Some(f) = &dec.frame {
                        let mode = if f.sequential_huffman() {
                            Some(Mode::Sequential)
                        } else if f.progressive()
                            && f.sof == 0xC2
                            && ss == 0
                            && se == 0
                            && a >> 4 == 0
                        {
                            Some(Mode::DcFirst(a & 15))
                        } else {
                            None
                        };
                        if let Some(mode) = mode {
                            let r = dec.scan(&sc, mode, data_start, end, &mut info);
                            if first {
                                first_scan_rows = r;
                            }
                        }
                    }
                }
                pos = end;
                continue;
            }
            _ => {}
        }
        pos = seg_end;
    }

    let Some(f) = dec.frame.take() else {
        let mut o = Outcome::failed(
            header_failure
                .clone()
                .unwrap_or_else(|| "no frame header (SOF) found".into()),
            Details::None,
        );
        info.first_failure = info.first_failure.take().or(header_failure);
        o.notes = notes;
        o.details = Details::Jpeg(info);
        return o;
    };
    if let Some(h) = &header_failure {
        if info.first_failure.is_none() {
            info.first_failure = Some(h.clone());
        }
    }
    info.restart_interval = dec.ri as u32;
    let (w, h) = (f.width as u32, f.height as u32);
    let decoded_any = !f.comps.is_empty() && f.comps.iter().any(|c| c.done.iter().any(|&b| b));

    // MCU rows complete: every block of every component in the row decoded.
    let rows_ok: Vec<bool> = (0..f.mcuy)
        .map(|r| {
            !f.comps.is_empty()
                && f.comps.iter().all(|c| {
                    // The blocks inside the image (A.2.2); padding blocks of
                    // the MCU grid do not count.
                    (r * c.v..((r + 1) * c.v).min(c.nh)).all(|by| {
                        (0..c.nw).all(|bx| c.done.get(by * c.bw + bx).copied().unwrap_or(false))
                    })
                })
        })
        .collect();
    let before = rows_ok.iter().take_while(|&&b| b).count() as u64;
    let mut o = Outcome::failed(String::new(), Details::None);
    o.width = Some(w);
    o.height = Some(h);

    if f.sequential_huffman() {
        let usable = Usable::new("mcu_rows", f.mcuy as u64, before, &rows_ok);
        o.summary = format!(
            "{} JPEG {w}x{h}, {}: {} of {} MCU rows decode ({}%); {} before the first damage{}",
            info.process,
            info.sampling,
            usable.decoded,
            usable.total,
            usable.percent,
            before,
            if info.resyncs.is_empty() {
                String::new()
            } else {
                format!(", {} resync(s) at restart markers", info.resyncs.len())
            }
        );
        o.usable = Some(usable);
    } else if f.progressive() {
        let total = info.scans.len() as u64;
        let good = info.scans.iter().take_while(|s| s.complete).count() as u64;
        o.summary =
            format!(
            "progressive JPEG {w}x{h}, {}: {good} of {total} scans complete before the damage{}",
            info.sampling,
            if decoded_any { "; DC (1:8) preview" } else { "" }
        );
        o.usable = Some(Usable::simple("scans", total, good));
        if !info.eoi {
            notes.push("no EOI found: later scans may be missing entirely".into());
        }
    } else {
        o.summary = format!(
            "{} JPEG {w}x{h}: not decoded (unsupported coding process)",
            info.process
        );
    }
    if let Some(h) = &header_failure {
        o.summary.push_str(&format!("; {h}"));
    }

    if opts.preview && decoded_any {
        o.preview = preview(
            &f,
            &rows_ok,
            info.adobe_transform,
            opts.preview_side,
            &mut notes,
        );
    }

    if opts.partial {
        o.partial = partial(d, holes, &f, &info, first_scan_rows, before);
    }
    o.notes = notes;
    o.details = Details::Jpeg(info);
    o
}

/// Parse a frame header (B.2.2) and allocate the planes.
fn frame(sof: u8, s: &[u8], height_at: usize, planes: bool) -> Result<Frame, String> {
    if s.len() < 6 {
        return Err("frame header too short".into());
    }
    let precision = s[0];
    let height = be16(s, 1).unwrap_or(0);
    let width = be16(s, 3).unwrap_or(0);
    let nf = usize::from(s[5]);
    if nf == 0 || nf > 4 || s.len() < 6 + 3 * nf {
        return Err(format!("frame header has {nf} components"));
    }
    if height == 0 {
        return Err("frame height 0 (defined later by a DNL marker): not supported".into());
    }
    if width == 0 {
        return Err("frame width 0".into());
    }
    if precision != 8 && precision != 12 && matches!(sof, 0xC0..=0xC2) {
        return Err(format!("sample precision {precision} is not 8 or 12"));
    }
    let mut comps = Vec::new();
    for i in 0..nf {
        let b = &s[6 + 3 * i..9 + 3 * i];
        let (h, v) = (usize::from(b[1] >> 4), usize::from(b[1] & 15));
        if !(1..=4).contains(&h) || !(1..=4).contains(&v) || b[2] > 3 {
            return Err(format!("component {} has invalid sampling or table", b[0]));
        }
        comps.push(Comp {
            id: b[0],
            h,
            v,
            tq: usize::from(b[2]),
            bw: 0,
            bh: 0,
            nw: 0,
            nh: 0,
            plane: Vec::new(),
            done: Vec::new(),
        });
    }
    let hmax = comps.iter().map(|c| c.h).max().unwrap_or(1);
    let vmax = comps.iter().map(|c| c.v).max().unwrap_or(1);
    if width as u32 > MAX_DIMENSION
        || height as u32 > MAX_DIMENSION
        || (width as u64 * height as u64) > MAX_PIXELS
    {
        return Err(format!(
            "{width}x{height} is larger than the {MAX_DIMENSION}x{MAX_DIMENSION} / {} Mpixel decode limit",
            MAX_PIXELS / 1_000_000
        ));
    }
    let mcux = width.div_ceil(8 * hmax);
    let mcuy = height.div_ceil(8 * vmax);
    for c in &mut comps {
        c.bw = mcux * c.h;
        c.bh = mcuy * c.v;
        c.nw = (width * c.h).div_ceil(hmax).div_ceil(8);
        c.nh = (height * c.v).div_ceil(vmax).div_ceil(8);
        c.done = vec![false; c.bw * c.bh];
        if planes {
            c.plane = vec![128; c.bw * 8 * c.bh * 8];
        }
    }
    Ok(Frame {
        sof,
        precision,
        width,
        height,
        hmax,
        vmax,
        mcux,
        mcuy,
        comps,
        height_at,
    })
}

fn clamp8(v: f32) -> u8 {
    v.round().clamp(0.0, 255.0) as u8
}

/// The preview: planes upsampled (nearest) and converted to RGB; the pixel
/// rows of MCU rows that did not decode completely stay grey.
fn preview(
    f: &Frame,
    rows_ok: &[bool],
    adobe: Option<u8>,
    side: u32,
    notes: &mut Vec<String>,
) -> Option<Vec<u8>> {
    let mut cv = Canvas::new(f.width as u32, f.height as u32, side)?;
    let ycc = match f.comps.len() {
        3 => adobe != Some(0),
        _ => false,
    };
    if f.comps.len() == 4 {
        notes.push(
            "4-component (CMYK / YCCK) JPEG: preview shows the first component as grey".into(),
        );
    }
    let mut row = vec![0u8; f.width * 3];
    for y in 0..f.height {
        if !rows_ok.get(y / (8 * f.vmax)).copied().unwrap_or(false) {
            continue;
        }
        let sample = |c: &Comp, x: usize| -> u8 {
            let sx = x * c.h / f.hmax;
            let sy = y * c.v / f.vmax;
            c.plane.get(sy * c.bw * 8 + sx).copied().unwrap_or(128)
        };
        for x in 0..f.width {
            let px = if f.comps.len() == 3 {
                let (a, b, c) = (
                    sample(&f.comps[0], x),
                    sample(&f.comps[1], x),
                    sample(&f.comps[2], x),
                );
                if ycc {
                    let (y, cb, cr) = (f32::from(a), f32::from(b) - 128.0, f32::from(c) - 128.0);
                    [
                        clamp8(y + 1.402 * cr),
                        clamp8(y - 0.344_14 * cb - 0.714_14 * cr),
                        clamp8(y + 1.772 * cb),
                    ]
                } else {
                    [a, b, c]
                }
            } else {
                let g = sample(&f.comps[0], x);
                [g, g, g]
            };
            row[x * 3..x * 3 + 3].copy_from_slice(&px);
        }
        cv.row(y as u32, &row);
    }
    Some(cv.to_png())
}

/// The partial copy: for a single-scan sequential file, everything up to the
/// end of the last complete MCU row before the damage, padded with 1-bits,
/// with the frame height reduced to those rows and EOI appended. For other
/// files: the complete scans before the damage plus EOI.
fn partial(
    d: &[u8],
    holes: &Holes,
    f: &Frame,
    info: &JpegInfo,
    row_end: Option<(u64, usize, u8)>,
    rows_before: u64,
) -> Option<(Vec<u8>, String)> {
    let first_bad = holes.first()?;
    let scan0 = info.scans.first()?;
    let single = info.scans.len() == 1
        || !info
            .scans
            .iter()
            .skip(1)
            .any(|s| s.offset as usize <= first_bad);
    if f.sequential_huffman() && single && !scan0.complete {
        let (_, at, left) = row_end?;
        if rows_before == 0 {
            return None;
        }
        let mut out = d[..at].to_vec();
        if left > 0 {
            let mask = (1u8 << left) - 1;
            let b = d[at] | mask;
            out.push(b);
            if b == 0xFF {
                out.push(0);
            }
        } else {
            out.push(d[at]);
            if d[at] == 0xFF {
                out.push(0);
            }
        }
        out.extend_from_slice(&[0xFF, 0xD9]);
        let rows = ((rows_before as usize) * f.vmax * 8).min(f.height);
        if f.height_at + 2 <= out.len() {
            out[f.height_at] = (rows >> 8) as u8;
            out[f.height_at + 1] = rows as u8;
        }
        return Some((
            out,
            format!(
                "the first {rows_before} MCU row(s) ({rows} pixel rows): the file up to the last \
                 complete MCU row before the damage, the last byte padded with 1-bits, the frame \
                 height set to {rows} and an EOI marker appended"
            ),
        ));
    }
    // Whole scans before the damage.
    let good: Vec<&ScanInfo> = info.scans.iter().take_while(|s| s.complete).collect();
    let last = good.last()?;
    if last.end as usize >= d.len() || (info.scans.len() == good.len() && info.eoi) {
        // All scans complete: the damage is elsewhere (metadata or trailing data).
        return None;
    }
    let mut out = d[..last.end as usize].to_vec();
    out.extend_from_slice(&[0xFF, 0xD9]);
    Some((
        out,
        format!(
            "the first {} complete scan(s) of {} and an EOI marker",
            good.len(),
            info.scans.len()
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{damage, jpeg_encode, jpeg_encode_mcus, JpegSpec};
    use crate::{analyze as run, AnalyzeOptions, Format, Span};

    fn img(w: usize, h: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            for x in 0..w {
                v.extend_from_slice(&[
                    (x * 255 / w.max(1)) as u8,
                    (y * 255 / h.max(1)) as u8,
                    ((x + y) % 64 * 4) as u8,
                ]);
            }
        }
        v
    }

    #[test]
    fn zigzag_matches_figure_a6_start_and_end() {
        let z = zigzag();
        assert_eq!(&z[..10], &[0, 1, 8, 16, 9, 2, 3, 10, 17, 24]);
        assert_eq!(z[63], 63);
        let mut s = z.to_vec();
        s.sort_unstable();
        assert_eq!(s, (0..64).collect::<Vec<_>>());
    }

    #[test]
    fn undamaged_grey_and_colour_decode_fully_and_match_the_source() {
        for (spec, w, h) in [
            (JpegSpec::grey(), 37, 21),
            (JpegSpec::color420(), 50, 34),
            (JpegSpec::color444(), 17, 9),
            (JpegSpec::color422(), 40, 16),
        ] {
            let src = img(w, h);
            let j = jpeg_encode(w, h, &src, &spec);
            let s = run(
                "a.jpg",
                &j,
                &[],
                &AnalyzeOptions {
                    preview_side: 4096,
                    ..Default::default()
                },
            );
            let a = &s.analysis;
            assert_eq!(a.format, Format::Jpeg);
            let u = a.usable.as_ref().unwrap();
            assert_eq!(u.decoded, u.total, "{spec:?}: {}", a.summary);
            assert_eq!(u.percent, 100.0);
            assert!(s.partial.is_none());
            let (pw, ph, px) = crate::png::decode_full(&s.preview.unwrap()).unwrap();
            assert_eq!((pw as usize, ph as usize), (w, h));
            // Lossy, so compare loosely: mean absolute error over channels.
            let channels = if spec.components == 1 { 1 } else { 3 };
            let mut err = 0u64;
            for i in 0..w * h {
                for c in 0..channels {
                    let want = if channels == 1 {
                        let p = &src[i * 3..i * 3 + 3];
                        ((299 * u32::from(p[0]) + 587 * u32::from(p[1]) + 114 * u32::from(p[2]))
                            / 1000) as i32
                    } else {
                        i32::from(src[i * 3 + c])
                    };
                    err += (want - i32::from(px[i * 3 + c])).unsigned_abs() as u64;
                }
            }
            let mae = err as f64 / (w * h * channels) as f64;
            assert!(mae < 6.0, "{spec:?}: mean abs error {mae}");
        }
    }

    #[test]
    fn damage_stops_at_the_first_touched_mcu_row() {
        // 4:2:0, 64x64: MCUs are 16x16, 4 per row, 4 rows.
        let (w, h) = (64, 64);
        let (j, p) = jpeg_encode_mcus(w, h, &img(w, h), &JpegSpec::color420());
        assert_eq!(p.len(), 16);
        // Damage inside MCU 9 (row 2).
        let at = p[9].0 + 1;
        let (dj, holes) = damage(&j, at, at + 2);
        let s = run("a.jpg", &dj, &holes, &AnalyzeOptions::default());
        let u = s.analysis.usable.clone().unwrap();
        assert_eq!(
            (u.total, u.before_damage, u.decoded),
            (4, 2, 2),
            "{}",
            s.analysis.summary
        );
        assert_eq!(u.lost, vec![crate::UnitRange { first: 2, end: 4 }]);
        // The preview: rows 32.. are grey.
        let (_, _, px) = crate::png::decode_full(s.preview.as_ref().unwrap()).unwrap();
        assert!(px[40 * 64 * 3..].iter().all(|&v| v == 128));
        assert!(px[..10 * 64 * 3].iter().any(|&v| v != 128));
        // The partial copy: 32 rows, decodes fully by itself.
        let part = s.partial.unwrap();
        let s2 = run("p.jpg", &part, &[], &AnalyzeOptions::default());
        assert_eq!(s2.analysis.height, Some(32));
        let u2 = s2.analysis.usable.unwrap();
        assert_eq!((u2.total, u2.decoded), (2, 2), "{}", s2.analysis.summary);
        assert!(s.analysis.partial.unwrap().method.contains("2 MCU row"));
    }

    #[test]
    fn restart_markers_resync_after_a_hole() {
        // Grey 64x80: 8x8 MCUs, 8 per row, 10 rows; restart every 8 MCUs (one row).
        let (w, h) = (64, 80);
        let spec = JpegSpec {
            restart: 8,
            ..JpegSpec::grey()
        };
        let (j, p) = jpeg_encode_mcus(w, h, &img(w, h), &spec);
        assert_eq!(p.len(), 80);
        // Hole from inside row 3 to inside row 5.
        let (dj, holes) = damage(&j, p[3 * 8 + 2].0, p[5 * 8 + 3].0);
        let s = run("a.jpg", &dj, &holes, &AnalyzeOptions::default());
        let u = s.analysis.usable.clone().unwrap();
        assert_eq!(
            (u.total, u.before_damage, u.decoded),
            (10, 3, 7),
            "{}",
            s.analysis.summary
        );
        assert_eq!(u.lost, vec![crate::UnitRange { first: 3, end: 6 }]);
        let Details::Jpeg(info) = &s.analysis.details else {
            panic!()
        };
        assert_eq!(info.resyncs.len(), 1);
        assert_eq!(info.resyncs[0].unit, 48);
        assert!(!info.resyncs[0].estimated);
        // Rows 6.. decode again: preview rows 48.. are not grey.
        let (_, _, px) = crate::png::decode_full(s.preview.as_ref().unwrap()).unwrap();
        assert!(px[30 * 64 * 3..46 * 64 * 3].iter().all(|&v| v == 128));
        assert!(px[50 * 64 * 3..].iter().any(|&v| v != 128));
    }

    #[test]
    fn resync_far_away_uses_the_end_of_the_scan() {
        // 20 one-row intervals; a hole spanning more than 8 intervals.
        let (w, h) = (32, 160);
        let spec = JpegSpec {
            restart: 4,
            ..JpegSpec::grey()
        };
        let (j, p) = jpeg_encode_mcus(w, h, &img(w, h), &spec);
        let (dj, holes) = damage(&j, p[4 + 1].0, p[4 * 12 + 2].0);
        let s = run("a.jpg", &dj, &holes, &AnalyzeOptions::default());
        let u = s.analysis.usable.clone().unwrap();
        assert_eq!(
            (u.total, u.before_damage, u.decoded),
            (20, 1, 8),
            "{}",
            s.analysis.summary
        );
        assert_eq!(u.lost, vec![crate::UnitRange { first: 1, end: 13 }]);
    }

    #[test]
    fn resync_is_placed_exactly_even_when_bytes_mislead() {
        // Busy top half, flat bottom: the top intervals are much longer than
        // average, so the byte position over-estimates the interval index.
        let (w, h) = (64, 128);
        let mut g = crate::testkit::Rng(9);
        let src: Vec<u8> = (0..w * h * 3)
            .map(|i| {
                if i < w * h * 3 / 2 {
                    g.next() as u8
                } else {
                    90
                }
            })
            .collect();
        let spec = JpegSpec {
            restart: 1,
            ..JpegSpec::grey()
        };
        let (j, p) = jpeg_encode_mcus(w, h, &src, &spec);
        let clean = run("a.jpg", &j, &[], &AnalyzeOptions::default());
        let (_, _, want) = crate::png::decode_full(clean.preview.as_ref().unwrap()).unwrap();
        // Hole over MCUs 18..=29 (rows 2 and 3, 12 intervals).
        let (dj, holes) = damage(&j, p[18].0 + 1, p[30].0 - 2);
        let s = run("a.jpg", &dj, &holes, &AnalyzeOptions::default());
        let u = s.analysis.usable.clone().unwrap();
        assert_eq!(
            u.lost,
            vec![crate::UnitRange { first: 2, end: 4 }],
            "{}",
            s.analysis.summary
        );
        let Details::Jpeg(info) = &s.analysis.details else {
            panic!()
        };
        assert_eq!(info.resyncs[0].unit, 30);
        assert!(!info.resyncs[0].estimated);
        let (_, _, got) = crate::png::decode_full(s.preview.as_ref().unwrap()).unwrap();
        assert_eq!(got[32 * w * 3..], want[32 * w * 3..]);
        assert_eq!(got[..16 * w * 3], want[..16 * w * 3]);
    }

    #[test]
    fn damaged_app_segment_is_skipped() {
        let (w, h) = (16, 16);
        let spec = JpegSpec {
            app1: 300,
            ..JpegSpec::grey()
        };
        let j = jpeg_encode(w, h, &img(w, h), &spec);
        // The APP1 payload starts after SOI (2) + APP0 (18) + marker/length (4).
        let (dj, holes) = damage(&j, 40, 200);
        let s = run("a.jpg", &dj, &holes, &AnalyzeOptions::default());
        let u = s.analysis.usable.unwrap();
        assert_eq!(u.decoded, u.total, "{}", s.analysis.summary);
        assert!(
            s.analysis.notes.iter().any(|n| n.contains("APP1")),
            "{:?}",
            s.analysis.notes
        );
        assert!(s.partial.is_none());
    }

    #[test]
    fn damaged_tables_mean_nothing_decodes() {
        let j = jpeg_encode(16, 16, &img(16, 16), &JpegSpec::grey());
        let dqt = j.windows(2).position(|w| w == [0xFF, 0xDB]).unwrap();
        let (dj, holes) = damage(&j, dqt + 10, dqt + 20);
        let s = run("a.jpg", &dj, &holes, &AnalyzeOptions::default());
        assert_eq!(s.analysis.usable.unwrap().decoded, 0);
        assert!(
            s.analysis.summary.contains("damaged"),
            "{}",
            s.analysis.summary
        );
        assert!(s.preview.is_none());
    }

    #[test]
    fn progressive_dc_scan_gives_a_preview() {
        let (w, h) = (48, 32);
        let j = crate::testkit::jpeg_progressive_dc(w, h, &img(w, h));
        let s = run("a.jpg", &j, &[], &AnalyzeOptions::default());
        assert_eq!(s.analysis.usable.as_ref().unwrap().unit, "scans");
        assert!(s.preview.is_some(), "{}", s.analysis.summary);
        let Details::Jpeg(info) = &s.analysis.details else {
            panic!()
        };
        assert_eq!(info.process, "progressive");
        assert_eq!(info.scans.len(), 2);
        // Damage the second scan: one complete scan, partial = it + EOI.
        let off = info.scans[1].offset as usize + 11;
        let (dj, holes) = damage(&j, off, off + 1);
        let s = run("a.jpg", &dj, &holes, &AnalyzeOptions::default());
        let u = s.analysis.usable.unwrap();
        assert_eq!((u.total, u.before_damage), (2, 1));
        let part = s.partial.unwrap();
        assert_eq!(&part[part.len() - 2..], &[0xFF, 0xD9]);
    }

    #[test]
    fn fuzz_never_panics() {
        let seeds = vec![
            jpeg_encode(40, 24, &img(40, 24), &JpegSpec::color420()),
            jpeg_encode(
                24,
                24,
                &img(24, 24),
                &JpegSpec {
                    restart: 2,
                    ..JpegSpec::grey()
                },
            ),
            crate::testkit::jpeg_progressive_dc(24, 16, &img(24, 16)),
        ];
        let mut rng = crate::testkit::Rng(0x5eed);
        for seed in &seeds {
            for n in 0..seed.len() {
                let _ = run("t.jpg", &seed[..n], &[], &AnalyzeOptions::default());
            }
            for _ in 0..300 {
                let mut d = seed.clone();
                for _ in 0..1 + rng.next() % 4 {
                    let i = (rng.next() as usize) % d.len();
                    d[i] ^= 1 << (rng.next() % 8);
                }
                let a = (rng.next() as usize) % d.len();
                let b = (a + (rng.next() as usize) % 64).min(d.len());
                let _ = run("t.jpg", &d, &[], &AnalyzeOptions::default());
                let _ = run(
                    "t.jpg",
                    &d,
                    &[Span::new(a as u64, b as u64)],
                    &AnalyzeOptions::default(),
                );
            }
        }
        for _ in 0..200 {
            let n = (rng.next() % 2000) as usize;
            let mut d: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
            if d.len() > 3 {
                d[..3].copy_from_slice(&[0xFF, 0xD8, 0xFF]);
            }
            let _ = run("t.jpg", &d, &[], &AnalyzeOptions::default());
        }
    }
}
