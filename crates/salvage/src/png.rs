// SPDX-License-Identifier: GPL-3.0-or-later
//! PNG: chunk walk with CRC check, the IDAT zlib stream inflated up to the
//! first damaged byte, scanlines unfiltered.
//!
//! Provenance: written from the W3C PNG specification, second edition
//! (clause 5 datastream structure and CRC, 11.2.2 IHDR with the allowed bit
//! depth / colour type combinations, 11.2.3 PLTE, 9 filtering with the five
//! filter types and the Paeth predictor, 8.2 Adam7 interlace, 10 zlib
//! compression). Inflate is miniz_oxide's streaming decoder. No PNG decoder
//! source (libpng, lodepng, image-rs, ...) was read.
//!
//! A deflate stream cannot be resumed after a hole (back-references and the
//! Huffman state depend on everything before), so only the rows before the
//! first damaged IDAT byte decode. Every byte inflate produces from rescued
//! input is exact, so those rows are exact. Interlaced (Adam7) images are
//! reported, not decoded.

use miniz_oxide::inflate::stream::{inflate, InflateState};
use miniz_oxide::{DataFormat, MZFlush, MZStatus};
use serde::Serialize;

use crate::canvas::Canvas;
use crate::{AnalyzeOptions, Details, Holes, Outcome, Usable, MAX_DIMENSION, MAX_PIXELS};

/// The 8-byte PNG signature (5.2).
pub const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// Largest raw (filtered) data kept for rebuilding the partial copy.
const KEEP_MAX: usize = 256 << 20;

/// PNG findings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PngInfo {
    /// IHDR bit depth.
    pub bit_depth: u8,
    /// IHDR colour type (0 grey, 2 RGB, 3 palette, 4 grey + alpha, 6 RGBA).
    pub color_type: u8,
    /// Adam7 interlace.
    pub interlaced: bool,
    /// Chunks walked.
    pub chunks: u64,
    /// IDAT chunks seen.
    pub idat_chunks: u64,
    /// IDAT payload bytes seen.
    pub idat_bytes: u64,
    /// IDAT payload bytes inflated (before the damage).
    pub idat_bytes_used: u64,
    /// Chunks whose CRC does not match although none of their bytes is
    /// unrescued (silent corruption), first few.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub crc_mismatches: Vec<String>,
    /// IEND found.
    pub iend: bool,
    /// Why decoding stopped early.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
}

fn be32(d: &[u8], p: usize) -> Option<u32> {
    Some(u32::from_be_bytes(d.get(p..p + 4)?.try_into().ok()?))
}

fn channels(color_type: u8) -> usize {
    match color_type {
        2 => 3,
        4 => 2,
        6 => 4,
        _ => 1,
    }
}

fn valid_combo(depth: u8, ct: u8) -> bool {
    match ct {
        0 => matches!(depth, 1 | 2 | 4 | 8 | 16),
        3 => matches!(depth, 1 | 2 | 4 | 8),
        2 | 4 | 6 => matches!(depth, 8 | 16),
        _ => false,
    }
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

/// Undo filter `f` on `cur` given the previous unfiltered row (9.2-9.4).
fn unfilter(f: u8, cur: &mut [u8], prev: &[u8], bpp: usize) -> bool {
    match f {
        0 => {}
        1 => {
            for i in bpp..cur.len() {
                cur[i] = cur[i].wrapping_add(cur[i - bpp]);
            }
        }
        2 => {
            for (c, p) in cur.iter_mut().zip(prev) {
                *c = c.wrapping_add(*p);
            }
        }
        3 => {
            for i in 0..cur.len() {
                let a = if i >= bpp { cur[i - bpp] } else { 0 };
                cur[i] = cur[i].wrapping_add(((u16::from(a) + u16::from(prev[i])) / 2) as u8);
            }
        }
        4 => {
            for i in 0..cur.len() {
                let (a, c) = if i >= bpp {
                    (cur[i - bpp], prev[i - bpp])
                } else {
                    (0, 0)
                };
                cur[i] = cur[i].wrapping_add(paeth(a, prev[i], c));
            }
        }
        _ => return false,
    }
    true
}

struct Ihdr {
    w: u32,
    h: u32,
    depth: u8,
    ct: u8,
    interlace: u8,
}

/// Convert an unfiltered row to RGB8.
fn to_rgb(row: &[u8], ih: &Ihdr, plte: &[u8], out: &mut [u8]) {
    let d = usize::from(ih.depth);
    let ch = channels(ih.ct);
    let sample = |i: usize| -> u16 {
        // Sample i (counting channels) of the row.
        if d == 16 {
            u16::from(row.get(2 * i).copied().unwrap_or(0)) << 8
                | u16::from(row.get(2 * i + 1).copied().unwrap_or(0))
        } else if d == 8 {
            u16::from(row.get(i).copied().unwrap_or(0))
        } else {
            let bit = i * d;
            let b = row.get(bit / 8).copied().unwrap_or(0);
            u16::from((b >> (8 - d - bit % 8)) & ((1u8 << d) - 1))
        }
    };
    let to8 = |v: u16| -> u8 {
        match d {
            16 => ((u32::from(v) * 255 + 32767) / 65535) as u8,
            8 => v as u8,
            _ => (u32::from(v) * 255 / ((1u32 << d) - 1)) as u8,
        }
    };
    for x in 0..ih.w as usize {
        let px = match ih.ct {
            3 => {
                let i = usize::from(sample(x)) * 3;
                match plte.get(i..i + 3) {
                    Some(p) => [p[0], p[1], p[2]],
                    None => [0, 0, 0],
                }
            }
            2 | 6 => [
                to8(sample(x * ch)),
                to8(sample(x * ch + 1)),
                to8(sample(x * ch + 2)),
            ],
            _ => {
                let g = to8(sample(x * ch));
                [g, g, g]
            }
        };
        if let Some(o) = out.get_mut(x * 3..x * 3 + 3) {
            o.copy_from_slice(&px);
        }
    }
}

struct Decoded {
    info: PngInfo,
    ihdr: Option<Ihdr>,
    rows: u64,
    canvas: Option<Canvas>,
    keep: Option<Vec<u8>>,
    plte: Vec<u8>,
    trns: Option<Vec<u8>>,
    notes: Vec<String>,
    failure: Option<String>,
}

fn decode(d: &[u8], holes: &Holes, side: Option<u32>, keep: bool) -> Decoded {
    let mut r = Decoded {
        info: PngInfo::default(),
        ihdr: None,
        rows: 0,
        canvas: None,
        keep: None,
        plte: Vec::new(),
        trns: None,
        notes: Vec::new(),
        failure: None,
    };
    // Walk the chunks, collecting the IDAT bytes before the damage.
    let mut stream: Vec<u8> = Vec::new();
    let mut stream_cut = false;
    let mut pos = 8;
    while pos + 8 <= d.len() {
        if holes.overlaps(pos, pos + 8) {
            r.failure
                .get_or_insert(format!("chunk header at byte {pos} is damaged"));
            stream_cut = true;
            break;
        }
        let len = be32(d, pos).unwrap_or(0) as usize;
        let kind: [u8; 4] = d[pos + 4..pos + 8].try_into().unwrap_or([0; 4]);
        if len > 0x7FFF_FFFF || pos + 12 + len > d.len() {
            r.failure.get_or_insert(format!(
                "chunk {} at byte {pos} runs past the end of the file",
                String::from_utf8_lossy(&kind)
            ));
            // Use what there is of a truncated IDAT.
            if &kind == b"IDAT" && !stream_cut {
                let s = (pos + 8).min(d.len());
                let e = holes.next_from(s).unwrap_or(d.len()).min(d.len());
                stream.extend_from_slice(&d[s..e.max(s)]);
                r.info.idat_chunks += 1;
            }
            stream_cut = true;
            break;
        }
        r.info.chunks += 1;
        let data = &d[pos + 8..pos + 8 + len];
        let damaged = holes.overlaps(pos, pos + 12 + len);
        if !damaged {
            let crc = be32(d, pos + 8 + len).unwrap_or(0);
            if crc != crate::canvas::crc32(&[&kind, data]) && r.info.crc_mismatches.len() < 10 {
                r.info
                    .crc_mismatches
                    .push(format!("{} at byte {pos}", String::from_utf8_lossy(&kind)));
            }
        }
        match &kind {
            b"IHDR" if r.ihdr.is_none() => {
                if damaged || len < 13 {
                    r.failure.get_or_insert("IHDR is damaged".into());
                    break;
                }
                let ih = Ihdr {
                    w: be32(data, 0).unwrap_or(0),
                    h: be32(data, 4).unwrap_or(0),
                    depth: data[8],
                    ct: data[9],
                    interlace: data[12],
                };
                r.info.bit_depth = ih.depth;
                r.info.color_type = ih.ct;
                r.info.interlaced = ih.interlace == 1;
                r.ihdr = Some(ih);
            }
            b"PLTE" => {
                if damaged {
                    r.notes.push("PLTE (palette) is damaged".into());
                }
                r.plte = data.to_vec();
            }
            b"tRNS" => r.trns = Some(data.to_vec()),
            b"IDAT" => {
                r.info.idat_chunks += 1;
                r.info.idat_bytes += len as u64;
                if !stream_cut {
                    let s = pos + 8;
                    match holes.next_from(s) {
                        Some(h) if h < s + len => {
                            stream.extend_from_slice(&d[s..h]);
                            stream_cut = true;
                        }
                        _ => stream.extend_from_slice(data),
                    }
                }
            }
            b"IEND" => {
                r.info.iend = true;
                break;
            }
            _ => {}
        }
        pos += 12 + len;
    }
    r.info.idat_bytes_used = stream.len() as u64;
    let Some(ih) = r.ihdr.take() else {
        r.failure.get_or_insert("no IHDR chunk".into());
        return r;
    };
    if !valid_combo(ih.depth, ih.ct) || ih.w == 0 || ih.h == 0 {
        r.failure = Some(format!(
            "invalid IHDR: {}x{}, bit depth {}, colour type {}",
            ih.w, ih.h, ih.depth, ih.ct
        ));
        r.ihdr = Some(ih);
        return r;
    }
    if ih.w > MAX_DIMENSION
        || ih.h > MAX_DIMENSION
        || u64::from(ih.w) * u64::from(ih.h) > MAX_PIXELS
    {
        r.failure = Some(format!("{}x{} is larger than the decode limit", ih.w, ih.h));
        r.ihdr = Some(ih);
        return r;
    }
    if ih.interlace != 0 {
        r.notes
            .push("Adam7 interlaced: rows are not decoded (report only)".into());
        r.ihdr = Some(ih);
        return r;
    }
    let rb = crate::testkit::png_row_bytes(ih.w, ih.depth, ih.ct);
    let bpp = (usize::from(ih.depth) * channels(ih.ct)).div_ceil(8).max(1);
    r.canvas = side.and_then(|s| Canvas::new(ih.w, ih.h, s));
    let mut keep_buf = if keep { Some(Vec::new()) } else { None };
    let mut prev = vec![0u8; rb];
    let mut cur: Vec<u8> = Vec::with_capacity(rb + 1);
    let mut rgb = vec![0u8; ih.w as usize * 3];
    let mut state = InflateState::new_boxed(DataFormat::Zlib);
    let mut out = vec![0u8; 1 << 16];
    let mut input = &stream[..];
    let mut ended = false;
    'outer: loop {
        let res = inflate(&mut state, input, &mut out, MZFlush::None);
        input = &input[res.bytes_consumed..];
        for &b in &out[..res.bytes_written] {
            cur.push(b);
            if cur.len() == rb + 1 {
                let f = cur[0];
                if !unfilter(f, &mut cur[1..], &prev, bpp) {
                    r.failure = Some(format!("row {}: invalid filter type {f}", r.rows));
                    break 'outer;
                }
                if let Some(k) = keep_buf.as_mut() {
                    if k.len() + rb < KEEP_MAX {
                        k.push(0);
                        k.extend_from_slice(&cur[1..]);
                    } else {
                        keep_buf = None;
                    }
                }
                if let Some(c) = r.canvas.as_mut() {
                    to_rgb(&cur[1..], &ih, &r.plte, &mut rgb);
                    c.row(r.rows as u32, &rgb);
                }
                prev.copy_from_slice(&cur[1..]);
                cur.clear();
                r.rows += 1;
                if r.rows >= u64::from(ih.h) {
                    ended = true;
                    break 'outer;
                }
            }
        }
        match res.status {
            Ok(MZStatus::StreamEnd) => {
                ended = true;
                break;
            }
            Ok(_) if res.bytes_consumed > 0 || res.bytes_written > 0 => continue,
            Ok(_) => break,
            Err(e) => {
                if !(stream_cut || input.is_empty()) || res.bytes_written == 0 && !input.is_empty()
                {
                    r.failure
                        .get_or_insert(format!("zlib stream error ({e:?}) after {} rows", r.rows));
                }
                break;
            }
        }
    }
    if !ended && r.rows < u64::from(ih.h) && r.failure.is_none() {
        r.failure = Some(if stream_cut {
            format!("image data damaged after {} rows", r.rows)
        } else {
            format!("image data ends after {} rows", r.rows)
        });
    }
    r.keep = keep_buf;
    r.ihdr = Some(ih);
    r
}

/// Decode a whole undamaged PNG to RGB8 (for tests and checks).
pub fn decode_full(d: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    if d.get(..8)? != SIGNATURE {
        return None;
    }
    let r = decode(d, &Holes::none(), Some(MAX_DIMENSION), false);
    let ih = r.ihdr.as_ref()?;
    if r.rows != u64::from(ih.h) {
        return None;
    }
    let c = r.canvas?;
    Some((ih.w, ih.h, c.pixels()))
}

/// Analyse a PNG file.
pub(crate) fn analyze(d: &[u8], holes: &Holes, opts: &AnalyzeOptions) -> Outcome {
    let r = decode(
        d,
        holes,
        opts.preview.then_some(opts.preview_side),
        opts.partial && !holes.is_empty(),
    );
    let mut info = r.info;
    info.stopped = r.failure.clone();
    let mut o = Outcome::failed(String::new(), Details::None);
    o.notes = r.notes;
    if !info.crc_mismatches.is_empty() {
        o.notes.push(format!(
            "{} chunk(s) fail the CRC check without unrescued bytes (corrupt data)",
            info.crc_mismatches.len()
        ));
    }
    let Some(ih) = r.ihdr else {
        o.summary = format!("PNG: {}", r.failure.unwrap_or_default());
        o.details = Details::Png(info);
        return o;
    };
    o.width = Some(ih.w);
    o.height = Some(ih.h);
    let u = Usable::simple("rows", u64::from(ih.h), r.rows);
    o.summary = format!(
        "PNG {}x{}, {}-bit colour type {}: {} of {} rows decode ({}%){}",
        ih.w,
        ih.h,
        ih.depth,
        ih.ct,
        u.decoded,
        u.total,
        u.percent,
        r.failure
            .as_ref()
            .map(|f| format!("; {f}"))
            .unwrap_or_default()
    );
    o.usable = Some(u);
    if r.rows > 0 {
        o.preview = r.canvas.map(|c| c.to_png());
    }
    if let Some(k) = r.keep {
        if r.rows > 0 && r.rows < u64::from(ih.h) {
            let mut extra = Vec::new();
            if !r.plte.is_empty() {
                extra.push((*b"PLTE", r.plte.clone()));
            }
            if let Some(t) = r.trns {
                extra.push((*b"tRNS", t));
            }
            let png =
                crate::canvas::encode_png_raw(ih.w, r.rows as u32, ih.depth, ih.ct, &extra, &k);
            o.partial = Some((
                png,
                format!(
                    "a new PNG of the first {} row(s): same width, bit depth, colour type and \
                     palette, height {}, the decoded scanlines recompressed (filter type 0); \
                     ancillary chunks are not copied",
                    r.rows, r.rows
                ),
            ));
        }
    }
    o.details = Details::Png(info);
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{damage, png_encode, png_row_bytes, Rng};
    use crate::{analyze as run, AnalyzeOptions, Format, Span};

    fn rows(w: u32, h: u32, depth: u8, ct: u8, seed: u64) -> Vec<u8> {
        let rb = png_row_bytes(w, depth, ct);
        let mut g = Rng(seed);
        (0..rb * h as usize)
            .map(|i| {
                if i % 7 < 3 {
                    (i / rb) as u8
                } else {
                    g.next() as u8
                }
            })
            .collect()
    }

    #[test]
    fn every_filter_depth_and_colour_type_decodes() {
        for (depth, ct) in [
            (1, 0),
            (2, 0),
            (4, 0),
            (8, 0),
            (16, 0),
            (8, 2),
            (16, 2),
            (1, 3),
            (4, 3),
            (8, 3),
            (8, 4),
            (16, 4),
            (8, 6),
            (16, 6),
        ] {
            let (w, h) = (13, 11);
            let raw = rows(w, h, depth, ct, u64::from(depth) * 10 + u64::from(ct));
            let plte: Vec<u8> = (0..256 * 3).map(|i| i as u8).collect();
            let p = png_encode(w, h, depth, ct, &raw, (ct == 3).then_some(&plte[..]), 50);
            let s = run("x.png", &p, &[], &AnalyzeOptions::default());
            let u = s.analysis.usable.as_ref().unwrap();
            assert_eq!(
                (u.total, u.decoded),
                (11, 11),
                "{depth}/{ct}: {}",
                s.analysis.summary
            );
            // Check the decoded samples against the source for 8-bit RGB.
            if (depth, ct) == (8, 2) {
                let (_, _, px) = decode_full(&p).unwrap();
                assert_eq!(px, raw);
            }
            assert!(s.preview.is_some());
        }
    }

    #[test]
    fn rows_before_the_damage_decode_and_the_partial_rebuilds() {
        let (w, h) = (40, 60);
        let raw = rows(w, h, 8, 2, 3);
        let p = png_encode(w, h, 8, 2, &raw, None, 300);
        // Damage the middle of the IDAT data.
        let idat = p.windows(4).position(|x| x == b"IDAT").unwrap() + 4;
        let at = idat + (p.len() - idat) / 2;
        let (dp, holes) = damage(&p, at, at + 10);
        let s = run("x.png", &dp, &holes, &AnalyzeOptions::default());
        let u = s.analysis.usable.clone().unwrap();
        assert!((6..60).contains(&u.decoded), "{}", s.analysis.summary);
        assert_eq!(u.before_damage, u.decoded);
        let part = s.partial.unwrap();
        let (pw, ph, px) = decode_full(&part).unwrap();
        assert_eq!((pw, ph as u64), (w, u.decoded));
        assert_eq!(px, raw[..px.len()]);
        // Preview: rows after the damage grey.
        let (_, _, pv) = decode_full(s.preview.as_ref().unwrap()).unwrap();
        assert!(pv[(59 * 40 * 3)..].iter().all(|&v| v == 128));
    }

    #[test]
    fn adam7_is_report_only_and_bad_ihdr_fails_cleanly() {
        let raw = rows(8, 8, 8, 0, 1);
        let mut p = png_encode(8, 8, 8, 0, &raw, None, 100);
        // Set the interlace byte and fix the CRC.
        p[8 + 8 + 12] = 1;
        let crc = crate::canvas::crc32(&[&p[12..16], &p[16..29]]);
        p[29..33].copy_from_slice(&crc.to_be_bytes());
        let s = run("x.png", &p, &[], &AnalyzeOptions::default());
        assert_eq!(s.analysis.format, Format::Png);
        assert!(s.analysis.notes.iter().any(|n| n.contains("Adam7")));
        let (dp, holes) = damage(&p, 16, 20);
        let s = run("x.png", &dp, &holes, &AnalyzeOptions::default());
        assert!(
            s.analysis.summary.contains("IHDR"),
            "{}",
            s.analysis.summary
        );
    }

    #[test]
    fn fuzz_never_panics() {
        let raw = rows(20, 20, 8, 6, 9);
        let seed = png_encode(20, 20, 8, 6, &raw, None, 64);
        let mut g = Rng(77);
        for n in 0..seed.len() {
            let _ = run("t.png", &seed[..n], &[], &AnalyzeOptions::default());
        }
        for _ in 0..500 {
            let mut d = seed.clone();
            for _ in 0..1 + g.next() % 4 {
                let i = (g.next() as usize) % d.len();
                d[i] ^= 1 << (g.next() % 8);
            }
            let a = (g.next() as usize) % d.len();
            let _ = run(
                "t.png",
                &d,
                &[Span::new(a as u64, a as u64 + g.next() % 40)],
                &AnalyzeOptions::default(),
            );
            let _ = run("t.png", &d, &[], &AnalyzeOptions::default());
        }
        for _ in 0..100 {
            let mut d: Vec<u8> = (0..g.next() % 3000).map(|_| g.next() as u8).collect();
            if d.len() > 8 {
                d[..8].copy_from_slice(&SIGNATURE);
            }
            let _ = run("t.png", &d, &[], &AnalyzeOptions::default());
        }
    }
}
