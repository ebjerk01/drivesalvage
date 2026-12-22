// SPDX-License-Identifier: GPL-3.0-or-later
//! Generators for test inputs: a small baseline JPEG encoder, PNG and GIF
//! writers, MPEG audio frames and MPEG program stream packs. Used by this
//! crate's tests and by the CLI tests; not meant for production output.
//!
//! Provenance: original code written from the same public specifications as
//! the readers (ITU-T T.81 A.3.3 forward DCT, F.1.2 Huffman encoding of DC
//! differences and AC run/size symbols, B.1.1.5 byte stuffing, E.1.4 restart
//! markers; JFIF 1.02 RGB to YCbCr; W3C PNG 2nd ed. clause 9 filters;
//! GIF89a appendix F variable-length LZW; ISO/IEC 11172-3 2.4.1.3 and 13818-1
//! 2.5.3.3 headers). The Huffman tables are flat canonical tables built here,
//! not the example tables of T.81 Annex K.

use crate::Span;

/// Deterministic xorshift64 generator.
#[derive(Debug, Clone)]
pub struct Rng(pub u64);

impl Rng {
    /// Next value.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> u64 {
        let mut x = self.0.max(1);
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

/// `data` with bytes `[a, b)` zeroed, and that range as a hole list.
pub fn damage(data: &[u8], a: usize, b: usize) -> (Vec<u8>, Vec<Span>) {
    let mut d = data.to_vec();
    let b = b.min(d.len());
    let a = a.min(b);
    d[a..b].fill(0);
    (d, vec![Span::new(a as u64, b as u64)])
}

/// What [`jpeg_encode`] writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JpegSpec {
    /// 1 (grey) or 3 (YCbCr).
    pub components: u8,
    /// Luma sampling factors (chroma is 1x1).
    pub h: u8,
    /// Luma sampling factors (chroma is 1x1).
    pub v: u8,
    /// Restart interval in MCUs (0: none).
    pub restart: u16,
    /// Size of an Exif-like APP1 segment payload (0: none).
    pub app1: usize,
    /// Quantiser step for every coefficient.
    pub q: u8,
}

impl JpegSpec {
    /// Greyscale.
    pub fn grey() -> Self {
        JpegSpec {
            components: 1,
            h: 1,
            v: 1,
            restart: 0,
            app1: 0,
            q: 2,
        }
    }
    /// YCbCr 4:2:0.
    pub fn color420() -> Self {
        JpegSpec {
            components: 3,
            h: 2,
            v: 2,
            ..Self::grey()
        }
    }
    /// YCbCr 4:2:2.
    pub fn color422() -> Self {
        JpegSpec {
            components: 3,
            h: 2,
            v: 1,
            ..Self::grey()
        }
    }
    /// YCbCr 4:4:4.
    pub fn color444() -> Self {
        JpegSpec {
            components: 3,
            ..Self::grey()
        }
    }
}

struct BitW {
    out: Vec<u8>,
    acc: u32,
    n: u8,
}

impl BitW {
    fn put(&mut self, v: u32, len: u8) {
        for i in (0..len).rev() {
            self.acc = (self.acc << 1) | ((v >> i) & 1);
            self.n += 1;
            if self.n == 8 {
                let b = self.acc as u8;
                self.out.push(b);
                if b == 0xFF {
                    self.out.push(0);
                }
                self.acc = 0;
                self.n = 0;
            }
        }
    }

    /// Pad to a byte boundary with 1-bits (F.1.2.3).
    fn pad(&mut self) {
        while self.n != 0 {
            self.put(1, 1);
        }
    }
}

/// Category (SSSS) and the low bits of a value (F.1.2.1.1).
fn category(v: i32) -> (u8, u32) {
    let a = v.unsigned_abs();
    let s = 32 - a.leading_zeros();
    let bits = if v < 0 {
        (v - 1) as u32 & ((1u32 << s) - 1)
    } else {
        v as u32
    };
    (s as u8, bits)
}

fn fdct(block: &[f32; 64]) -> [f32; 64] {
    let mut c = [[0f32; 8]; 8];
    for (x, row) in c.iter_mut().enumerate() {
        for (u, v) in row.iter_mut().enumerate() {
            let k = if u == 0 {
                std::f64::consts::FRAC_1_SQRT_2
            } else {
                1.0
            };
            *v = (k * (((2 * x + 1) * u) as f64 * std::f64::consts::PI / 16.0).cos()) as f32;
        }
    }
    let mut out = [0f32; 64];
    for v in 0..8 {
        for u in 0..8 {
            let mut s = 0f32;
            for y in 0..8 {
                for x in 0..8 {
                    s += c[y][v] * c[x][u] * block[y * 8 + x];
                }
            }
            out[v * 8 + u] = s / 4.0;
        }
    }
    out
}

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

/// Flat canonical Huffman tables: DC symbols 0..=11 with 4-bit codes, AC
/// symbols (EOB, ZRL, run/size for sizes 1..=10) with 8-bit codes.
struct Tables {
    dc_counts: [u8; 16],
    dc_vals: Vec<u8>,
    ac_counts: [u8; 16],
    ac_vals: Vec<u8>,
}

impl Tables {
    fn new() -> Self {
        let mut dc_counts = [0u8; 16];
        dc_counts[3] = 12;
        let mut ac_vals = vec![0x00, 0xF0];
        for r in 0..16u8 {
            for s in 1..=10u8 {
                ac_vals.push(r << 4 | s);
            }
        }
        let mut ac_counts = [0u8; 16];
        ac_counts[7] = ac_vals.len() as u8;
        Tables {
            dc_counts,
            dc_vals: (0..12).collect(),
            ac_counts,
            ac_vals,
        }
    }

    fn dc(&self, s: u8) -> (u32, u8) {
        (u32::from(s), 4)
    }

    fn ac(&self, sym: u8) -> (u32, u8) {
        let i = self.ac_vals.iter().position(|&v| v == sym).expect("symbol");
        (i as u32, 8)
    }

    fn dht(&self) -> Vec<u8> {
        let mut s = vec![0x00];
        s.extend_from_slice(&self.dc_counts);
        s.extend_from_slice(&self.dc_vals);
        s.push(0x10);
        s.extend_from_slice(&self.ac_counts);
        s.extend_from_slice(&self.ac_vals);
        s
    }
}

fn segment(out: &mut Vec<u8>, marker: u8, payload: &[u8]) {
    out.extend_from_slice(&[0xFF, marker]);
    out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
    out.extend_from_slice(payload);
}

/// Component sample planes (padded to whole MCUs by edge replication).
/// Sample planes, (plane width, horizontal factor) per component, MCUs per
/// row and per column.
type Planes = (Vec<Vec<f32>>, Vec<(usize, usize)>, usize, usize);

fn planes(w: usize, h: usize, rgb: &[u8], spec: &JpegSpec) -> Planes {
    let (hm, vm) = (usize::from(spec.h), usize::from(spec.v));
    let mcux = w.div_ceil(8 * hm);
    let mcuy = h.div_ceil(8 * vm);
    let px = |x: usize, y: usize| -> [f32; 3] {
        let i = (y.min(h - 1) * w + x.min(w - 1)) * 3;
        [
            f32::from(rgb[i]),
            f32::from(rgb[i + 1]),
            f32::from(rgb[i + 2]),
        ]
    };
    let mut out = Vec::new();
    let mut dims = Vec::new();
    let n = usize::from(spec.components);
    for c in 0..n {
        let (ch, cv) = if c == 0 { (hm, vm) } else { (1, 1) };
        let pw = mcux * ch * 8;
        let ph = mcuy * cv * 8;
        let (sx, sy) = (hm / ch, vm / cv);
        let mut p = vec![0f32; pw * ph];
        for y in 0..ph {
            for x in 0..pw {
                let mut acc = 0f32;
                for dy in 0..sy {
                    for dx in 0..sx {
                        let [r, g, b] = px(x * sx + dx, y * sy + dy);
                        acc += match (n, c) {
                            (1, _) | (_, 0) => 0.299 * r + 0.587 * g + 0.114 * b,
                            (_, 1) => -0.168_736 * r - 0.331_264 * g + 0.5 * b + 128.0,
                            _ => 0.5 * r - 0.418_688 * g - 0.081_312 * b + 128.0,
                        };
                    }
                }
                p[y * pw + x] = acc / (sx * sy) as f32;
            }
        }
        out.push(p);
        dims.push((pw, ch));
        let _ = cv;
    }
    (out, dims, mcux, mcuy)
}

/// Encode `rgb` (`w * h * 3` bytes) as a baseline JPEG.
pub fn jpeg_encode(w: usize, h: usize, rgb: &[u8], spec: &JpegSpec) -> Vec<u8> {
    jpeg_encode_mcus(w, h, rgb, spec).0
}

/// Encode, and return the file offset of the byte holding the first bit of
/// every MCU (with its bit offset, 0 = most significant).
pub fn jpeg_encode_mcus(
    w: usize,
    h: usize,
    rgb: &[u8],
    spec: &JpegSpec,
) -> (Vec<u8>, Vec<(usize, u8)>) {
    let t = Tables::new();
    let zz = zigzag();
    let mut out = vec![0xFF, 0xD8];
    segment(&mut out, 0xE0, b"JFIF\0\x01\x02\0\0\x01\0\x01\0\0");
    if spec.app1 > 0 {
        let mut p = b"Exif\0\0".to_vec();
        p.extend((0..spec.app1).map(|i| (i % 200) as u8 + 1));
        segment(&mut out, 0xE1, &p);
    }
    let mut dqt = vec![0x00];
    dqt.extend(std::iter::repeat_n(spec.q.max(1), 64));
    segment(&mut out, 0xDB, &dqt);
    let n = usize::from(spec.components);
    let mut sof = vec![8];
    sof.extend_from_slice(&(h as u16).to_be_bytes());
    sof.extend_from_slice(&(w as u16).to_be_bytes());
    sof.push(n as u8);
    for c in 0..n {
        let hv = if c == 0 { spec.h << 4 | spec.v } else { 0x11 };
        sof.extend_from_slice(&[c as u8 + 1, if n == 1 { 0x11 } else { hv }, 0]);
    }
    segment(&mut out, 0xC0, &sof);
    segment(&mut out, 0xC4, &t.dht());
    if spec.restart > 0 {
        segment(&mut out, 0xDD, &spec.restart.to_be_bytes());
    }
    let mut sos = vec![n as u8];
    for c in 0..n {
        sos.extend_from_slice(&[c as u8 + 1, 0x00]);
    }
    sos.extend_from_slice(&[0, 63, 0]);
    segment(&mut out, 0xDA, &sos);

    let spec1 = if n == 1 {
        JpegSpec {
            h: 1,
            v: 1,
            ..*spec
        }
    } else {
        *spec
    };
    let (pl, dims, mut mcux, mut mcuy) = planes(w, h, rgb, &spec1);
    if n == 1 {
        mcux = w.div_ceil(8);
        mcuy = h.div_ceil(8);
    }
    let mut bw = BitW { out, acc: 0, n: 0 };
    let mut preds = vec![0i32; n];
    let mut starts = Vec::new();
    let q = f32::from(spec.q.max(1));
    let total = mcux * mcuy;
    for m in 0..total {
        if spec.restart > 0 && m > 0 && m % usize::from(spec.restart) == 0 {
            bw.pad();
            let k = (m / usize::from(spec.restart) - 1) % 8;
            bw.out.extend_from_slice(&[0xFF, 0xD0 + k as u8]);
            preds.iter_mut().for_each(|p| *p = 0);
        }
        starts.push((bw.out.len(), bw.n));
        let (mx, my) = (m % mcux, m / mcux);
        for c in 0..n {
            let (pw, ch) = dims[c];
            let cv = if c == 0 { usize::from(spec1.v) } else { 1 };
            for by in 0..cv {
                for bx in 0..ch {
                    let (x0, y0) = ((mx * ch + bx) * 8, (my * cv + by) * 8);
                    let mut blk = [0f32; 64];
                    for y in 0..8 {
                        for x in 0..8 {
                            blk[y * 8 + x] = pl[c][(y0 + y) * pw + x0 + x] - 128.0;
                        }
                    }
                    let f = fdct(&blk);
                    let qz: Vec<i32> = (0..64).map(|k| (f[zz[k]] / q).round() as i32).collect();
                    let diff = qz[0] - preds[c];
                    preds[c] = qz[0];
                    let (s, bits) = category(diff);
                    let (code, len) = t.dc(s);
                    bw.put(code, len);
                    bw.put(bits, s);
                    let mut run = 0;
                    for (k, &v) in qz.iter().enumerate().skip(1) {
                        if v == 0 {
                            run += 1;
                            continue;
                        }
                        while run > 15 {
                            let (code, len) = t.ac(0xF0);
                            bw.put(code, len);
                            run -= 16;
                        }
                        let (s, bits) = category(v.clamp(-1023, 1023));
                        let (code, len) = t.ac((run as u8) << 4 | s);
                        bw.put(code, len);
                        bw.put(bits, s);
                        run = 0;
                        let _ = k;
                    }
                    if run > 0 {
                        let (code, len) = t.ac(0x00);
                        bw.put(code, len);
                    }
                }
            }
        }
    }
    bw.pad();
    let mut out = bw.out;
    out.extend_from_slice(&[0xFF, 0xD9]);
    (out, starts)
}

/// A progressive JPEG (YCbCr 4:4:4): a DC first scan of all components, then
/// an AC first scan of the luma in which every block is empty (EOB).
pub fn jpeg_progressive_dc(w: usize, h: usize, rgb: &[u8]) -> Vec<u8> {
    let spec = JpegSpec::color444();
    let t = Tables::new();
    let mut out = vec![0xFF, 0xD8];
    segment(&mut out, 0xE0, b"JFIF\0\x01\x02\0\0\x01\0\x01\0\0");
    let mut dqt = vec![0x00];
    dqt.extend(std::iter::repeat_n(4u8, 64));
    segment(&mut out, 0xDB, &dqt);
    let mut sof = vec![8];
    sof.extend_from_slice(&(h as u16).to_be_bytes());
    sof.extend_from_slice(&(w as u16).to_be_bytes());
    sof.push(3);
    for c in 0..3u8 {
        sof.extend_from_slice(&[c + 1, 0x11, 0]);
    }
    segment(&mut out, 0xC2, &sof);
    segment(&mut out, 0xC4, &t.dht());
    segment(&mut out, 0xDA, &[3, 1, 0, 2, 0, 3, 0, 0, 0, 0]);
    let (pl, dims, mcux, mcuy) = planes(w, h, rgb, &spec);
    let mut bw = BitW { out, acc: 0, n: 0 };
    let mut preds = [0i32; 3];
    for m in 0..mcux * mcuy {
        let (mx, my) = (m % mcux, m / mcux);
        for c in 0..3 {
            let pw = dims[c].0;
            let mut s = 0f32;
            for y in 0..8 {
                for x in 0..8 {
                    s += pl[c][(my * 8 + y) * pw + mx * 8 + x] - 128.0;
                }
            }
            // DC = sum / 8 (A.3.3 with u = v = 0), quantised by 4.
            let dc = (s / 8.0 / 4.0).round() as i32;
            let (sz, bits) = category(dc - preds[c]);
            preds[c] = dc;
            let (code, len) = t.dc(sz);
            bw.put(code, len);
            bw.put(bits, sz);
        }
    }
    bw.pad();
    let mut out = bw.out;
    // AC table 1: one symbol (EOB0) with the 1-bit code 0.
    let mut dht = vec![0x11, 1];
    dht.extend_from_slice(&[0; 15]);
    dht.push(0x00);
    segment(&mut out, 0xC4, &dht);
    segment(&mut out, 0xDA, &[1, 1, 0x01, 1, 63, 0]);
    let mut bw = BitW { out, acc: 0, n: 0 };
    for _ in 0..w.div_ceil(8) * h.div_ceil(8) {
        bw.put(0, 1);
    }
    bw.pad();
    let mut out = bw.out;
    out.extend_from_slice(&[0xFF, 0xD9]);
    out
}

/// Bytes per pixel row of a PNG image (without the filter byte).
pub fn png_row_bytes(width: u32, bit_depth: u8, color_type: u8) -> usize {
    let ch = match color_type {
        2 => 3,
        4 => 2,
        6 => 4,
        _ => 1,
    };
    (width as usize * ch * usize::from(bit_depth)).div_ceil(8)
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = i16::from(a) + i16::from(b) - i16::from(c);
    let (pa, pb, pc) = (
        (p - i16::from(a)).abs(),
        (p - i16::from(b)).abs(),
        (p - i16::from(c)).abs(),
    );
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// A PNG from unfiltered scanlines `rows` (`height * row_bytes`), each row
/// filtered with filter type `row % 5`, IDAT split into `idat` byte chunks.
pub fn png_encode(
    width: u32,
    height: u32,
    bit_depth: u8,
    color_type: u8,
    rows: &[u8],
    plte: Option<&[u8]>,
    idat: usize,
) -> Vec<u8> {
    let rb = png_row_bytes(width, bit_depth, color_type);
    let bpp = (png_row_bytes(1, bit_depth, color_type)).max(1);
    let mut raw = Vec::new();
    let zero = vec![0u8; rb];
    for y in 0..height as usize {
        let cur = &rows[y * rb..(y + 1) * rb];
        let prev = if y == 0 {
            &zero[..]
        } else {
            &rows[(y - 1) * rb..y * rb]
        };
        let f = (y % 5) as u8;
        raw.push(f);
        for i in 0..rb {
            let a = if i >= bpp { cur[i - bpp] } else { 0 };
            let b = prev[i];
            let c = if i >= bpp { prev[i - bpp] } else { 0 };
            let pred = match f {
                0 => 0,
                1 => a,
                2 => b,
                3 => ((u16::from(a) + u16::from(b)) / 2) as u8,
                _ => paeth(a, b, c),
            };
            raw.push(cur[i].wrapping_sub(pred));
        }
    }
    let mut out = crate::png::SIGNATURE.to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[bit_depth, color_type, 0, 0, 0]);
    crate::canvas::chunk(&mut out, b"IHDR", &ihdr);
    if let Some(p) = plte {
        crate::canvas::chunk(&mut out, b"PLTE", p);
    }
    let z = miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6);
    for part in z.chunks(idat.max(1)) {
        crate::canvas::chunk(&mut out, b"IDAT", part);
    }
    crate::canvas::chunk(&mut out, b"IEND", &[]);
    out
}

/// A GIF89a with one frame of `pixels` (palette indices, `w * h`), a
/// `colors`-entry global palette, LZW codes written literally with a clear
/// code every 64 codes; `frames` copies of the frame.
pub fn gif_encode(w: u16, h: u16, pixels: &[u8], colors: usize, frames: usize) -> Vec<u8> {
    let bits = (colors.max(2).next_power_of_two().trailing_zeros()).clamp(1, 8) as u8;
    let mut out = b"GIF89a".to_vec();
    out.extend_from_slice(&w.to_le_bytes());
    out.extend_from_slice(&h.to_le_bytes());
    out.extend_from_slice(&[0x80 | (bits - 1), 0, 0]);
    for i in 0..(1usize << bits) {
        out.extend_from_slice(&[(i * 37) as u8, (i * 91) as u8, (i * 13) as u8]);
    }
    for _ in 0..frames {
        // Graphic control extension.
        out.extend_from_slice(&[0x21, 0xF9, 4, 0, 10, 0, 0, 0]);
        out.push(0x2C);
        out.extend_from_slice(&[0, 0, 0, 0]);
        out.extend_from_slice(&w.to_le_bytes());
        out.extend_from_slice(&h.to_le_bytes());
        out.push(0);
        let min = bits.max(2);
        out.push(min);
        let clear = 1u32 << min;
        let mut width = u32::from(min) + 1;
        let mut next = clear + 2;
        let mut data = Vec::new();
        let (mut acc, mut n) = (0u32, 0u32);
        let mut put = |code: u32, width: u32, data: &mut Vec<u8>| {
            acc |= code << n;
            n += width;
            while n >= 8 {
                data.push(acc as u8);
                acc >>= 8;
                n -= 8;
            }
        };
        // Every code after the first one following a clear code makes the
        // decoder add a table entry; the code width grows when the next free
        // entry reaches 2^width (verified against ImageMagick output).
        for (i, &p) in pixels.iter().enumerate() {
            if i % 64 == 0 {
                put(clear, width, &mut data);
                width = u32::from(min) + 1;
                next = clear + 2;
            }
            put(u32::from(p) & (clear - 1), width, &mut data);
            if i % 64 != 0 && next < 4096 {
                next += 1;
                if next == 1 << width && width < 12 {
                    width += 1;
                }
            }
        }
        put(clear + 1, width, &mut data);
        if n > 0 {
            data.push(acc as u8);
        }
        for c in data.chunks(255) {
            out.push(c.len() as u8);
            out.extend_from_slice(c);
        }
        out.push(0);
    }
    out.push(0x3B);
    out
}

/// `n` MPEG-1 layer III frames, 128 kbit/s, 44.1 kHz (417 or 418 bytes), after
/// an ID3v2 tag of `id3` payload bytes (0: none).
pub fn mp3_frames(n: usize, id3: usize) -> Vec<u8> {
    let mut out = Vec::new();
    if id3 > 0 {
        out.extend_from_slice(b"ID3\x03\x00\x00");
        let s = id3 as u32;
        out.extend_from_slice(&[
            (s >> 21 & 0x7F) as u8,
            (s >> 14 & 0x7F) as u8,
            (s >> 7 & 0x7F) as u8,
            (s & 0x7F) as u8,
        ]);
        out.extend(std::iter::repeat_n(0x20, id3));
    }
    for i in 0..n {
        // Pad every third frame so 44.1 kHz averages out.
        let pad = i % 3 == 2;
        let len = 417 + usize::from(pad);
        out.extend_from_slice(&[0xFF, 0xFB, 0x90 | if pad { 2 } else { 0 }, 0x44]);
        out.extend((0..len - 4).map(|k| (k * 7 + i) as u8 & 0x7F));
    }
    out
}

/// `n` MPEG-2 (or MPEG-1) program stream packs of `size` bytes, each a pack
/// header and one video PES packet, then an end code.
pub fn mpeg_ps(n: usize, size: usize, mpeg2: bool) -> Vec<u8> {
    let mut out = Vec::new();
    for i in 0..n {
        let start = out.len();
        out.extend_from_slice(&[0, 0, 1, 0xBA]);
        if mpeg2 {
            out.extend_from_slice(&[0x44, 0, 4, 0, 4, 1, 0x01, 0x89, 0xC3, 0xF8]);
        } else {
            out.extend_from_slice(&[0x21, 0, 1, 0, 1, 0x80, 0x1B, 0x83]);
        }
        let body = size - (out.len() - start) - 6;
        out.extend_from_slice(&[0, 0, 1, 0xE0]);
        out.extend_from_slice(&(body as u16).to_be_bytes());
        out.extend((0..body).map(|k| ((k + i) % 250) as u8 + 3));
    }
    out.extend_from_slice(&[0, 0, 1, 0xB9]);
    out
}
