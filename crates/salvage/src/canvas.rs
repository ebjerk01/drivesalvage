// SPDX-License-Identifier: GPL-3.0-or-later
//! Preview images: a box-filter downscaling canvas that decoders feed one
//! source row at a time, and a minimal PNG writer for the result.
//!
//! Provenance: original code. PNG layout (signature, IHDR, IDAT holding a zlib
//! stream of filter-type-0 scanlines, IEND) and the CRC-32 (ISO 3309
//! polynomial, reflected, Annex D of the PNG specification describes the
//! algorithm) are from the W3C PNG specification, second edition, clauses 5, 9,
//! 10 and 11. Compression is miniz_oxide's zlib deflate.
//!
//! The canvas keeps only the downscaled grid, so its memory is bounded by the
//! preview size whatever the source dimensions. Rows never fed stay grey (128),
//! which is how lost rows show.

/// Grey value of rows that were not decoded.
pub const GREY: u8 = 128;

/// A downscaling RGB canvas.
#[derive(Debug, Clone)]
pub struct Canvas {
    width: u32,
    height: u32,
    scale: u32,
    ow: u32,
    oh: u32,
    acc: Vec<u32>,
    rows: Vec<u32>,
}

impl Canvas {
    /// A canvas for a `width` x `height` source whose longest side becomes at
    /// most `side` pixels (integer box factor). `None` for an empty source.
    pub fn new(width: u32, height: u32, side: u32) -> Option<Canvas> {
        if width == 0 || height == 0 {
            return None;
        }
        let side = side.max(1);
        let scale = width.max(height).div_ceil(side).max(1);
        let ow = width.div_ceil(scale);
        let oh = height.div_ceil(scale);
        Some(Canvas {
            width,
            height,
            scale,
            ow,
            oh,
            acc: vec![0; ow as usize * oh as usize * 3],
            rows: vec![0; oh as usize],
        })
    }

    /// Source width.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Source height.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Preview dimensions.
    pub fn out_size(&self) -> (u32, u32) {
        (self.ow, self.oh)
    }

    /// Add source row `y`: `rgb` holds `3 * width` bytes (shorter rows are
    /// padded grey). Each row should be added once.
    pub fn row(&mut self, y: u32, rgb: &[u8]) {
        if y >= self.height {
            return;
        }
        let oy = (y / self.scale) as usize;
        self.rows[oy] += 1;
        let base = oy * self.ow as usize * 3;
        for x in 0..self.width as usize {
            let ox = x / self.scale as usize;
            for c in 0..3 {
                let v = rgb.get(x * 3 + c).copied().unwrap_or(GREY);
                self.acc[base + ox * 3 + c] += u32::from(v);
            }
        }
    }

    /// The averaged RGB pixels; cells with no source rows are grey.
    pub fn pixels(&self) -> Vec<u8> {
        let (ow, oh, s) = (self.ow as usize, self.oh as usize, self.scale as usize);
        let mut out = vec![GREY; ow * oh * 3];
        for oy in 0..oh {
            let rows = self.rows[oy] as usize;
            if rows == 0 {
                continue;
            }
            for ox in 0..ow {
                let cols = (self.width as usize - ox * s).min(s);
                let n = (rows * cols) as u32;
                for c in 0..3 {
                    let i = (oy * ow + ox) * 3 + c;
                    // Rows not fed count as grey in a partly fed cell.
                    let missing =
                        (s.min(self.height as usize - oy * s).saturating_sub(rows) * cols) as u32;
                    let sum = self.acc[i] + missing * u32::from(GREY);
                    out[i] = ((sum + (n + missing) / 2) / (n + missing)) as u8;
                }
            }
        }
        out
    }

    /// Encode as PNG.
    pub fn to_png(&self) -> Vec<u8> {
        encode_png(self.ow, self.oh, 2, &self.pixels())
    }
}

fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    for (n, e) in t.iter_mut().enumerate() {
        let mut c = n as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
        *e = c;
    }
    t
}

/// CRC-32 as used by PNG chunks (and zip, gzip).
pub fn crc32(parts: &[&[u8]]) -> u32 {
    use std::sync::OnceLock;
    static T: OnceLock<[u32; 256]> = OnceLock::new();
    let t = T.get_or_init(crc_table);
    let mut c = 0xFFFF_FFFFu32;
    for p in parts {
        for &b in *p {
            c = t[((c ^ u32::from(b)) & 0xFF) as usize] ^ (c >> 8);
        }
    }
    c ^ 0xFFFF_FFFF
}

/// Append a PNG chunk.
pub fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc32(&[kind, data]).to_be_bytes());
}

/// A PNG of 8-bit samples: colour type 0 (grey) or 2 (RGB); `pixels` holds
/// `width * height * channels` bytes.
pub fn encode_png(width: u32, height: u32, color_type: u8, pixels: &[u8]) -> Vec<u8> {
    let ch = if color_type == 2 { 3 } else { 1 };
    let stride = width as usize * ch;
    let mut raw = Vec::with_capacity((stride + 1) * height as usize);
    for y in 0..height as usize {
        raw.push(0);
        let row = pixels.get(y * stride..(y + 1) * stride).unwrap_or(&[]);
        raw.extend_from_slice(row);
        raw.resize((y + 1) * (stride + 1), 0);
    }
    encode_png_raw(width, height, 8, color_type, &[], &raw)
}

/// A PNG from already filtered scanlines (`raw`: filter byte + data per row),
/// with extra chunks (PLTE, tRNS, ...) placed before IDAT.
pub fn encode_png_raw(
    width: u32,
    height: u32,
    bit_depth: u8,
    color_type: u8,
    extra: &[([u8; 4], Vec<u8>)],
    raw: &[u8],
) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&crate::png::SIGNATURE);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[bit_depth, color_type, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    for (k, d) in extra {
        chunk(&mut out, k, d);
    }
    let z = miniz_oxide::deflate::compress_to_vec_zlib(raw, 6);
    for part in z.chunks(1 << 20) {
        chunk(&mut out, b"IDAT", part);
    }
    if z.is_empty() {
        chunk(&mut out, b"IDAT", &[]);
    }
    chunk(&mut out, b"IEND", &[]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_of_known_string() {
        // The CRC-32 check value ("123456789").
        assert_eq!(crc32(&[b"123456789"]), 0xCBF4_3926);
        assert_eq!(crc32(&[b"1234", b"56789"]), 0xCBF4_3926);
    }

    #[test]
    fn canvas_downscales_and_greys_missing_rows() {
        let mut c = Canvas::new(4, 4, 2).unwrap();
        assert_eq!(c.out_size(), (2, 2));
        c.row(0, &[200; 12]);
        c.row(1, &[100; 12]);
        let p = c.pixels();
        assert_eq!(&p[..6], &[150; 6]);
        assert_eq!(&p[6..], &[GREY; 6]);
        // Half-fed cell: one row of 0, one missing row counted grey.
        let mut c = Canvas::new(2, 2, 1).unwrap();
        c.row(0, &[0; 6]);
        assert_eq!(c.pixels(), vec![64; 3]);
        assert!(Canvas::new(0, 5, 10).is_none());
        // Odd sizes: the last column cell is narrower.
        let mut c = Canvas::new(3, 1, 2).unwrap();
        c.row(0, &[10, 10, 10, 20, 20, 20, 90, 90, 90]);
        assert_eq!(c.pixels(), vec![15, 15, 15, 90, 90, 90]);
    }

    #[test]
    fn png_round_trips_through_our_reader() {
        let px: Vec<u8> = (0..5 * 3 * 3).map(|i| (i * 7) as u8).collect();
        let png = encode_png(5, 3, 2, &px);
        let img = crate::png::decode_full(&png).unwrap();
        assert_eq!((img.0, img.1), (5, 3));
        assert_eq!(img.2, px);
    }
}
