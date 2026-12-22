// SPDX-License-Identifier: GPL-3.0-or-later
//! GIF: header, logical screen, block walk, frame count, and the first frame
//! LZW-decoded up to the first damaged byte.
//!
//! Provenance: written from the CompuServe GIF89a specification (sections
//! 17-27: header, logical screen descriptor, colour tables, image descriptor,
//! table-based image data and data sub-blocks, extensions, trailer; Appendix
//! E interlaced row order; Appendix F variable-length-code LZW). No decoder
//! source (giflib, image-rs, ...) was read.

use serde::Serialize;

use crate::canvas::Canvas;
use crate::{AnalyzeOptions, Details, Holes, Outcome, Usable, MAX_DIMENSION, MAX_PIXELS};

/// The first frame.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct FrameInfo {
    /// Position on the logical screen.
    pub left: u16,
    /// Position on the logical screen.
    pub top: u16,
    /// Size.
    pub width: u16,
    /// Size.
    pub height: u16,
    /// Interlaced row order.
    pub interlaced: bool,
    /// Rows decoded.
    pub rows_decoded: u64,
}

/// GIF findings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct GifInfo {
    /// `GIF87a` or `GIF89a`.
    pub version: String,
    /// Logical screen size.
    pub screen_width: u16,
    /// Logical screen size.
    pub screen_height: u16,
    /// Global colour table entries (0: none).
    pub global_colors: u16,
    /// Image descriptors found.
    pub frames: u64,
    /// Frames entirely before the first damaged byte.
    pub frames_before_damage: u64,
    /// The first frame.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_frame: Option<FrameInfo>,
    /// Trailer (0x3B) found.
    pub trailer: bool,
    /// Why the block walk stopped early.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
}

/// Variable-length-code LZW decoder (Appendix F). Returns the indices decoded
/// from `data` (at most `max`).
pub(crate) fn lzw(data: &[u8], min: u8, max: usize) -> (Vec<u8>, Option<String>) {
    let mut out = Vec::new();
    if !(1..=11).contains(&min) {
        return (out, Some(format!("invalid LZW minimum code size {min}")));
    }
    let clear = 1u16 << min;
    let eoi = clear + 1;
    let mut width = u32::from(min) + 1;
    let mut next = clear + 2;
    let mut prefix = vec![0u16; 4096];
    let mut suffix = vec![0u8; 4096];
    let mut first = vec![0u8; 4096];
    for i in 0..clear {
        suffix[usize::from(i)] = i as u8;
        first[usize::from(i)] = i as u8;
    }
    let mut prev: Option<u16> = None;
    let (mut acc, mut n, mut p) = (0u32, 0u32, 0usize);
    let mut stack = Vec::with_capacity(4096);
    while out.len() < max {
        while n < width && p < data.len() {
            acc |= u32::from(data[p]) << n;
            n += 8;
            p += 1;
        }
        if n < width {
            return (out, None);
        }
        let code = (acc & ((1 << width) - 1)) as u16;
        acc >>= width;
        n -= width;
        if code == clear {
            width = u32::from(min) + 1;
            next = clear + 2;
            prev = None;
            continue;
        }
        if code == eoi {
            return (out, None);
        }
        let Some(pc) = prev else {
            if code >= clear {
                return (out, Some(format!("invalid first code {code}")));
            }
            out.push(code as u8);
            prev = Some(code);
            continue;
        };
        let k;
        stack.clear();
        if code < next {
            k = first[usize::from(code)];
            let mut c = code;
            while c > eoi {
                stack.push(suffix[usize::from(c)]);
                c = prefix[usize::from(c)];
            }
            stack.push(c as u8);
        } else if code == next && next < 4096 {
            k = first[usize::from(pc)];
            stack.push(k);
            let mut c = pc;
            while c > eoi {
                stack.push(suffix[usize::from(c)]);
                c = prefix[usize::from(c)];
            }
            stack.push(c as u8);
        } else {
            return (out, Some(format!("invalid LZW code {code}")));
        }
        while let Some(v) = stack.pop() {
            if out.len() < max {
                out.push(v);
            }
        }
        if next < 4096 {
            prefix[usize::from(next)] = pc;
            suffix[usize::from(next)] = k;
            first[usize::from(next)] = first[usize::from(pc)];
            next += 1;
            if u32::from(next) == 1 << width && width < 12 {
                width += 1;
            }
        }
        prev = Some(code);
    }
    (out, None)
}

/// Row of the image shown by the `k`-th decoded row (Appendix E passes).
fn interlaced_row(k: usize, h: usize) -> usize {
    let passes = [(0usize, 8usize), (4, 8), (2, 4), (1, 2)];
    let mut k = k;
    for (start, step) in passes {
        let n = if h > start {
            (h - start).div_ceil(step)
        } else {
            0
        };
        if k < n {
            return start + k * step;
        }
        k -= n;
    }
    h
}

fn le16(d: &[u8], p: usize) -> u16 {
    u16::from(*d.get(p).unwrap_or(&0)) | u16::from(*d.get(p + 1).unwrap_or(&0)) << 8
}

/// Walk data sub-blocks from `p`; returns the end and the payload bytes
/// before the first damaged byte (when `collect`), or `Err` with the place
/// where the chain broke.
fn sub_blocks(
    d: &[u8],
    holes: &Holes,
    mut p: usize,
    collect: bool,
    buf: &mut Vec<u8>,
) -> Result<usize, usize> {
    let mut cut = false;
    loop {
        if p >= d.len() || holes.overlaps(p, p + 1) {
            return Err(p);
        }
        let n = usize::from(d[p]);
        if n == 0 {
            return Ok(p + 1);
        }
        let s = p + 1;
        let e = (s + n).min(d.len());
        if collect && !cut {
            match holes.next_from(s) {
                Some(h) if h < e => {
                    buf.extend_from_slice(&d[s..h]);
                    cut = true;
                }
                _ => buf.extend_from_slice(&d[s..e]),
            }
        }
        if s + n > d.len() {
            return Err(d.len());
        }
        p = s + n;
    }
}

/// Analyse a GIF file.
pub(crate) fn analyze(d: &[u8], holes: &Holes, opts: &AnalyzeOptions) -> Outcome {
    let mut info = GifInfo {
        version: String::from_utf8_lossy(&d[..6.min(d.len())]).into_owned(),
        ..GifInfo::default()
    };
    let mut o = Outcome::failed(String::new(), Details::None);
    if d.len() < 13 || holes.overlaps(0, 13) {
        o.summary = "GIF: header or logical screen descriptor damaged or missing".into();
        o.details = Details::Gif(info);
        return o;
    }
    info.screen_width = le16(d, 6);
    info.screen_height = le16(d, 8);
    let packed = d[10];
    let mut pos = 13;
    let mut gct = Vec::new();
    if packed & 0x80 != 0 {
        let n = 2usize << (packed & 7);
        info.global_colors = n as u16;
        if pos + 3 * n <= d.len() {
            if holes.overlaps(pos, pos + 3 * n) {
                o.notes
                    .push("global colour table damaged; preview colours may be wrong".into());
            }
            gct = d[pos..pos + 3 * n].to_vec();
        }
        pos += 3 * n;
    }
    let first_bad = holes.first().unwrap_or(usize::MAX);
    let mut frame_data: Option<(FrameInfo, Vec<u8>, u8, Vec<u8>)> = None;
    let mut steps = 0;
    while pos < d.len() && steps < 1_000_000 {
        steps += 1;
        if holes.overlaps(pos, pos + 1) {
            info.stopped = Some(format!("block structure damaged at byte {pos}"));
            break;
        }
        let start = pos;
        match d[pos] {
            0x3B => {
                info.trailer = true;
                break;
            }
            0x21 => match sub_blocks(d, holes, pos + 2, false, &mut Vec::new()) {
                Ok(e) => pos = e,
                Err(at) => {
                    info.stopped = Some(format!("extension block chain broken at byte {at}"));
                    break;
                }
            },
            0x2C => {
                if pos + 10 > d.len() || holes.overlaps(pos, pos + 10) {
                    info.stopped = Some(format!("image descriptor at byte {pos} damaged"));
                    break;
                }
                let fi = FrameInfo {
                    left: le16(d, pos + 1),
                    top: le16(d, pos + 3),
                    width: le16(d, pos + 5),
                    height: le16(d, pos + 7),
                    interlaced: d[pos + 9] & 0x40 != 0,
                    rows_decoded: 0,
                };
                let p9 = d[pos + 9];
                pos += 10;
                let mut lct = Vec::new();
                if p9 & 0x80 != 0 {
                    let n = 2usize << (p9 & 7);
                    lct = d
                        .get(pos..pos + 3 * n)
                        .map(<[u8]>::to_vec)
                        .unwrap_or_default();
                    pos += 3 * n;
                }
                if pos >= d.len() || holes.overlaps(pos, pos + 1) {
                    info.frames += 1;
                    info.stopped = Some(format!("image data of frame {} damaged", info.frames));
                    break;
                }
                let min = d[pos];
                let mut buf = Vec::new();
                let first = frame_data.is_none();
                let r = sub_blocks(d, holes, pos + 1, first, &mut buf);
                info.frames += 1;
                if first {
                    let pal = if lct.is_empty() { gct.clone() } else { lct };
                    frame_data = Some((fi, buf, min, pal));
                }
                match r {
                    Ok(e) => {
                        if e <= first_bad {
                            info.frames_before_damage += 1;
                        }
                        pos = e;
                    }
                    Err(at) => {
                        info.stopped = Some(format!("image data chain broken at byte {at}"));
                        break;
                    }
                }
                let _ = start;
            }
            b => {
                info.stopped = Some(format!("unknown block 0x{b:02X} at byte {pos}"));
                break;
            }
        }
    }
    o.width = Some(u32::from(info.screen_width));
    o.height = Some(u32::from(info.screen_height));
    let Some((mut fi, buf, min, pal)) = frame_data else {
        o.summary = format!(
            "GIF {}x{}: no frame found{}",
            info.screen_width,
            info.screen_height,
            info.stopped
                .as_ref()
                .map(|s| format!(" ({s})"))
                .unwrap_or_default()
        );
        o.details = Details::Gif(info);
        return o;
    };
    let (w, h) = (usize::from(fi.width), usize::from(fi.height));
    let pixels_ok = w > 0
        && h > 0
        && fi.width as u32 <= MAX_DIMENSION
        && fi.height as u32 <= MAX_DIMENSION
        && (w * h) as u64 <= MAX_PIXELS;
    let mut failure = None;
    let mut rows_ok = vec![false; h];
    let mut idx = Vec::new();
    if pixels_ok {
        let (px, err) = lzw(&buf, min, w * h);
        failure = err;
        let rows = px.len() / w;
        for k in 0..rows {
            let y = if fi.interlaced {
                interlaced_row(k, h)
            } else {
                k
            };
            if let Some(r) = rows_ok.get_mut(y) {
                *r = true;
            }
        }
        fi.rows_decoded = rows as u64;
        idx = px;
    }
    let before = rows_ok.iter().take_while(|&&b| b).count() as u64;
    let u = Usable::new("rows", h as u64, before, &rows_ok);
    o.summary = format!(
        "GIF {}x{}, {} frame(s) ({} before the damage); first frame {}x{}{}: {} of {} rows decode ({}%){}",
        info.screen_width,
        info.screen_height,
        info.frames,
        info.frames_before_damage,
        w,
        h,
        if fi.interlaced { " interlaced" } else { "" },
        u.decoded,
        u.total,
        u.percent,
        failure.as_ref().map(|f| format!("; {f}")).unwrap_or_default()
    );
    o.usable = Some(u);
    if opts.preview && fi.rows_decoded > 0 {
        if let Some(mut c) = Canvas::new(w as u32, h as u32, opts.preview_side) {
            let mut rgb = vec![0u8; w * 3];
            for k in 0..fi.rows_decoded as usize {
                let y = if fi.interlaced {
                    interlaced_row(k, h)
                } else {
                    k
                };
                for x in 0..w {
                    let i = usize::from(idx[k * w + x]) * 3;
                    let p = pal.get(i..i + 3).unwrap_or(&[0, 0, 0]);
                    rgb[x * 3..x * 3 + 3].copy_from_slice(p);
                }
                c.row(y as u32, &rgb);
            }
            o.preview = Some(c.to_png());
        }
    }
    info.first_frame = Some(fi);
    o.details = Details::Gif(info);
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{damage, gif_encode, Rng};
    use crate::{analyze as run, AnalyzeOptions, Span};

    fn px(w: usize, h: usize) -> Vec<u8> {
        (0..w * h)
            .map(|i| ((i / w) * 3 + i % w) as u8 % 16)
            .collect()
    }

    #[test]
    fn frames_and_rows_count() {
        let (w, h) = (20, 30);
        let g = gif_encode(w as u16, h as u16, &px(w, h), 16, 3);
        let s = run("a.gif", &g, &[], &AnalyzeOptions::default());
        let Details::Gif(i) = &s.analysis.details else {
            panic!()
        };
        assert_eq!((i.frames, i.frames_before_damage, i.trailer), (3, 3, true));
        let u = s.analysis.usable.as_ref().unwrap();
        assert_eq!((u.total, u.decoded), (30, 30), "{}", s.analysis.summary);
        let (_, _, pv) = crate::png::decode_full(s.preview.as_ref().unwrap()).unwrap();
        // Pixel (1, 0) is index 1: palette entry 1 = (37, 91, 13).
        assert_eq!(&pv[3..6], &[37, 91, 13]);
        // Damage inside the first frame's data at about the middle.
        let start = 13 + 48 + 8 + 10 + 1;
        let at = start + (w * h * 5 / 8) / 2;
        let (dg, holes) = damage(&g, at, at + 3);
        let s = run("a.gif", &dg, &holes, &AnalyzeOptions::default());
        let u = s.analysis.usable.as_ref().unwrap();
        assert!((6..30).contains(&u.decoded), "{}", s.analysis.summary);
        let Details::Gif(i) = &s.analysis.details else {
            panic!()
        };
        assert_eq!((i.frames, i.frames_before_damage), (3, 0));
    }

    #[test]
    fn interlaced_rows_map_to_passes() {
        let order: Vec<usize> = (0..10).map(|k| interlaced_row(k, 10)).collect();
        assert_eq!(order, [0, 8, 4, 2, 6, 1, 3, 5, 7, 9]);
    }

    #[test]
    fn fuzz_never_panics() {
        let seed = gif_encode(16, 16, &px(16, 16), 16, 2);
        let mut g = Rng(3);
        for n in 0..seed.len() {
            let _ = run("t.gif", &seed[..n], &[], &AnalyzeOptions::default());
        }
        for _ in 0..500 {
            let mut d = seed.clone();
            for _ in 0..1 + g.next() % 4 {
                let i = (g.next() as usize) % d.len();
                d[i] ^= 1 << (g.next() % 8);
            }
            let a = (g.next() as usize) % d.len();
            let _ = run(
                "t.gif",
                &d,
                &[Span::new(a as u64, a as u64 + 5)],
                &AnalyzeOptions::default(),
            );
        }
        for _ in 0..200 {
            let data: Vec<u8> = (0..g.next() % 600).map(|_| g.next() as u8).collect();
            let _ = lzw(&data, (g.next() % 12) as u8, 10_000);
        }
    }
}
