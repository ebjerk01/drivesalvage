// SPDX-License-Identifier: GPL-3.0-or-later
//! MPEG audio (MP1, MP2, MP3): frame sync and header parse, frames intact
//! before the first damage, total frames, playable time.
//!
//! Provenance: the frame header layout (12-bit sync with the MPEG-2.5
//! extension's 11-bit form, ID, layer, protection, bitrate index, sampling
//! frequency, padding, mode), the bitrate and sampling-frequency tables and
//! the frame-length rules are from ISO/IEC 11172-3 clause 2.4.2.3 and ISO/IEC
//! 13818-3 clause 2.4.2.3 as publicly documented; ID3v2 tag size (syncsafe
//! integer, footer flag) from the ID3v2.4 structure document. No decoder
//! source was read.

use serde::Serialize;

use crate::{AnalyzeOptions, Details, Holes, Outcome, Usable};

/// One frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// 1 (MPEG-1), 2 (MPEG-2 LSF) or 25 (MPEG-2.5).
    pub version: u8,
    /// 1, 2 or 3.
    pub layer: u8,
    /// kbit/s.
    pub bitrate: u32,
    /// Hz.
    pub sample_rate: u32,
    /// Padding slot.
    pub padding: bool,
    /// 1 or 2.
    pub channels: u8,
    /// Bytes in the frame, header included.
    pub len: usize,
    /// PCM samples per channel.
    pub samples: u32,
}

const BR_V1: [[u32; 15]; 3] = [
    [
        0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448,
    ],
    [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384,
    ],
    [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
    ],
];
const BR_V2: [[u32; 15]; 2] = [
    [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256,
    ],
    [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
];

impl Header {
    /// Parse four bytes; `None` unless they are a valid, fixed-bitrate header.
    pub fn parse(b: &[u8]) -> Option<Header> {
        if b.len() < 4 || b[0] != 0xFF || b[1] & 0xE0 != 0xE0 {
            return None;
        }
        let version = match (b[1] >> 3) & 3 {
            0 => 25,
            2 => 2,
            3 => 1,
            _ => return None,
        };
        let layer = match (b[1] >> 1) & 3 {
            1 => 3,
            2 => 2,
            3 => 1,
            _ => return None,
        };
        let bi = usize::from(b[2] >> 4);
        let si = usize::from((b[2] >> 2) & 3);
        if bi == 0 || bi == 15 || si == 3 {
            return None;
        }
        let bitrate = if version == 1 {
            BR_V1[usize::from(layer - 1)][bi]
        } else {
            BR_V2[if layer == 1 { 0 } else { 1 }][bi]
        };
        let base = [44100, 48000, 32000][si];
        let sample_rate = match version {
            1 => base,
            2 => base / 2,
            _ => base / 4,
        };
        let padding = b[2] & 2 != 0;
        let pad = usize::from(padding);
        let br = bitrate as usize * 1000;
        let sr = sample_rate as usize;
        let (len, samples) = match layer {
            1 => ((12 * br / sr + pad) * 4, 384),
            2 => (144 * br / sr + pad, 1152),
            _ if version == 1 => (144 * br / sr + pad, 1152),
            _ => (72 * br / sr + pad, 576),
        };
        if len < 4 {
            return None;
        }
        Some(Header {
            version,
            layer,
            bitrate,
            sample_rate,
            padding,
            channels: if b[3] >> 6 == 3 { 1 } else { 2 },
            len,
            samples,
        })
    }

    fn same_stream(&self, o: &Header) -> bool {
        self.version == o.version && self.layer == o.layer && self.sample_rate == o.sample_rate
    }
}

fn header_at(d: &[u8], holes: &Holes, p: usize) -> Option<Header> {
    if holes.overlaps(p, p + 4) {
        return None;
    }
    Header::parse(d.get(p..p + 4)?)
}

/// A header at `p` followed by another of the same stream (or the end of
/// the file, or a tag).
pub(crate) fn confirmed_at(d: &[u8], holes: &Holes, p: usize) -> bool {
    let Some(h) = header_at(d, holes, p) else {
        return false;
    };
    let q = p + h.len;
    if q == d.len() || d.get(q..q + 3) == Some(b"TAG") {
        return true;
    }
    header_at(d, holes, q).is_some_and(|n| n.same_stream(&h))
}

/// First confirmed frame header in `[from, to)`.
pub(crate) fn find_sync(d: &[u8], holes: &Holes, from: usize, to: usize) -> Option<usize> {
    let mut p = from;
    while p + 4 <= to.min(d.len()) {
        p = holes.skip(p);
        if p + 4 > d.len() {
            break;
        }
        if d[p] == 0xFF && confirmed_at(d, holes, p) {
            return Some(p);
        }
        p += 1;
    }
    None
}

/// MPEG audio findings.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct MpaInfo {
    /// ID3v2 tag bytes at the start.
    pub id3v2_bytes: u64,
    /// `MPEG-1 layer III`, ...
    pub stream: String,
    /// Sampling frequency (Hz).
    pub sample_rate: u32,
    /// Channels.
    pub channels: u8,
    /// Bitrate of the first frame (kbit/s).
    pub bitrate: u32,
    /// Whether frames differ in bitrate (VBR).
    pub variable_bitrate: bool,
    /// Intact frames before the first damage.
    pub frames_before_damage: u64,
    /// Intact frames found after the damage (resynchronised).
    pub frames_after_damage: u64,
    /// Frames estimated lost in damaged areas.
    pub frames_lost_estimate: u64,
    /// Playable seconds in all intact frames.
    pub seconds_intact: f64,
    /// ID3v1 tag at the end.
    pub id3v1: bool,
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// Analyse an MPEG audio file.
pub(crate) fn analyze(d: &[u8], holes: &Holes, opts: &AnalyzeOptions) -> Outcome {
    let mut info = MpaInfo::default();
    let mut o = Outcome::failed(String::new(), Details::None);
    let mut pos = 0usize;
    if d.len() >= 10 && &d[..3] == b"ID3" && !holes.overlaps(6, 10) {
        let size = d[6..10]
            .iter()
            .fold(0usize, |a, &b| (a << 7) | usize::from(b & 0x7F));
        let footer = if d[5] & 0x10 != 0 { 10 } else { 0 };
        pos = (10 + size + footer).min(d.len());
        info.id3v2_bytes = pos as u64;
    }
    info.id3v1 = d.len() >= 128 && &d[d.len() - 128..d.len() - 125] == b"TAG";
    let end = if info.id3v1 { d.len() - 128 } else { d.len() };
    let Some(start) = find_sync(d, holes, pos, end) else {
        o.summary = "MPEG audio: no frame header found".into();
        o.details = Details::MpegAudio(info);
        return o;
    };
    if start > pos {
        o.notes.push(format!(
            "first frame at byte {start} ({} bytes skipped)",
            start - pos
        ));
    }
    let first = header_at(d, holes, start).expect("confirmed");
    info.stream = format!(
        "MPEG-{} layer {}",
        match first.version {
            1 => "1",
            2 => "2",
            _ => "2.5",
        },
        ["I", "II", "III"][usize::from(first.layer - 1)]
    );
    info.sample_rate = first.sample_rate;
    info.channels = first.channels;
    info.bitrate = first.bitrate;
    // ok[i]: frame i intact. Gaps hide estimated frames.
    let mut ok: Vec<bool> = Vec::new();
    let mut seconds = 0f64;
    let mut sizes = 0usize;
    let mut before: Option<u64> = None;
    let mut prefix_end = start;
    let mut p = start;
    while p + 4 <= end && ok.len() < 50_000_000 {
        match header_at(d, holes, p) {
            Some(h)
                if h.same_stream(&first) && p + h.len <= end && !holes.overlaps(p, p + h.len) =>
            {
                if h.bitrate != first.bitrate {
                    info.variable_bitrate = true;
                }
                ok.push(true);
                sizes += h.len;
                seconds += f64::from(h.samples) / f64::from(h.sample_rate);
                if before.is_none() {
                    prefix_end = p + h.len;
                }
                p += h.len;
            }
            _ => {
                before.get_or_insert(ok.len() as u64);
                // Resynchronise after the hole (or the bad bytes).
                let from = holes.skip(p + 1).max(p + 1);
                let Some(q) = find_sync(d, holes, from, end) else {
                    // Frames lost to the end.
                    let avg = (sizes / ok.len().max(1)).max(1);
                    let lost = (end - p).div_ceil(avg);
                    ok.extend(std::iter::repeat_n(false, lost.min(10_000_000)));
                    break;
                };
                let avg = (sizes / ok.len().max(1)).max(1);
                let lost = ((q - p) as f64 / avg as f64).round().max(1.0) as usize;
                ok.extend(std::iter::repeat_n(false, lost.min(10_000_000)));
                p = q;
            }
        }
    }
    let n_ok = ok.iter().filter(|&&b| b).count() as u64;
    let before = before.unwrap_or(n_ok);
    info.frames_before_damage = before;
    info.frames_after_damage = n_ok - before;
    info.frames_lost_estimate = ok.len() as u64 - n_ok;
    info.seconds_intact = round2(seconds);
    let spf = f64::from(first.samples) / f64::from(first.sample_rate);
    let secs_before = round2(before as f64 * spf);
    o.seconds = Some(secs_before);
    let u = Usable::new("frames", ok.len() as u64, before, &ok);
    o.summary = format!(
        "{} {} Hz {} kbit/s{}: {} of about {} frames intact ({}%); {} frames ({secs_before} s) play before the first damage",
        info.stream,
        info.sample_rate,
        info.bitrate,
        if info.variable_bitrate { " (VBR)" } else { "" },
        u.decoded,
        u.total,
        u.percent,
        before
    );
    o.usable = Some(u);
    if opts.partial
        && !holes.is_empty()
        && before > 0
        && (before < n_ok || info.frames_lost_estimate > 0)
    {
        o.partial = Some((
            d[..prefix_end].to_vec(),
            format!(
                "the file up to the end of frame {before} (the last complete frame before the \
                 damage), ID3v2 tag included"
            ),
        ));
    }
    o.details = Details::MpegAudio(info);
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{damage, mp3_frames, Rng};
    use crate::{analyze as run, AnalyzeOptions, Format, Span};

    #[test]
    fn header_lengths_follow_the_standard() {
        let h = Header::parse(&[0xFF, 0xFB, 0x90, 0x44]).unwrap();
        assert_eq!(
            (h.version, h.layer, h.bitrate, h.sample_rate, h.len),
            (1, 3, 128, 44100, 417)
        );
        let h = Header::parse(&[0xFF, 0xFB, 0x92, 0x44]).unwrap();
        assert_eq!(h.len, 418);
        // MPEG-2 layer III 64 kbit/s 22.05 kHz: 72 * 64000 / 22050 = 208.
        let h = Header::parse(&[0xFF, 0xF3, 0x80, 0xC4]).unwrap();
        assert_eq!(
            (
                h.version,
                h.bitrate,
                h.sample_rate,
                h.len,
                h.samples,
                h.channels
            ),
            (2, 64, 22050, 208, 576, 1)
        );
        // Layer II 192 kbit/s 48 kHz: 144 * 192000 / 48000 = 576.
        let h = Header::parse(&[0xFF, 0xFD, 0xA4, 0x00]).unwrap();
        assert_eq!((h.layer, h.bitrate, h.len), (2, 192, 576));
        // Layer I 384 kbit/s 44.1 kHz: (12 * 384000 / 44100) * 4 = 416.
        let h = Header::parse(&[0xFF, 0xFF, 0xC0, 0x00]).unwrap();
        assert_eq!((h.layer, h.len), (1, 416));
        assert!(Header::parse(&[0xFF, 0xFB, 0xF0, 0]).is_none());
        assert!(Header::parse(&[0xFF, 0xFB, 0x0C, 0]).is_none());
    }

    #[test]
    fn frames_before_and_after_a_hole() {
        let m = mp3_frames(100, 300);
        let s = run("a.mp3", &m, &[], &AnalyzeOptions::default());
        assert_eq!(s.analysis.format, Format::MpegAudio);
        let u = s.analysis.usable.clone().unwrap();
        assert_eq!((u.total, u.decoded), (100, 100), "{}", s.analysis.summary);
        // Frame i starts at 310 + 417 * i + (i / 3) (padding every third).
        let at = |i: usize| 310 + 417 * i + i / 3;
        let (dm, holes) = damage(&m, at(40) + 100, at(45) + 10);
        let s = run("a.mp3", &dm, &holes, &AnalyzeOptions::default());
        let u = s.analysis.usable.clone().unwrap();
        assert_eq!(u.before_damage, 40);
        assert_eq!(u.decoded, 40 + 54, "{}", s.analysis.summary);
        assert_eq!(u.total, 100);
        let secs = s.analysis.seconds_before_damage.unwrap();
        assert!((secs - 40.0 * 1152.0 / 44100.0).abs() < 0.01);
        assert_eq!(s.partial.unwrap().len(), at(40));
    }

    #[test]
    fn fuzz_never_panics() {
        let seed = mp3_frames(12, 20);
        let mut g = Rng(11);
        for n in (0..seed.len()).step_by(7) {
            let _ = run("t.mp3", &seed[..n], &[], &AnalyzeOptions::default());
        }
        for _ in 0..300 {
            let mut d = seed.clone();
            for _ in 0..1 + g.next() % 6 {
                let i = (g.next() as usize) % d.len();
                d[i] ^= 1 << (g.next() % 8);
            }
            let a = (g.next() as usize) % d.len();
            let _ = run(
                "t.mp3",
                &d,
                &[Span::new(a as u64, a as u64 + 700)],
                &AnalyzeOptions::default(),
            );
        }
        for _ in 0..100 {
            let d: Vec<u8> = (0..g.next() % 3000)
                .map(|_| (g.next() as u8) | 0xE0)
                .collect();
            let _ = run("t.mp3", &d, &[], &AnalyzeOptions::default());
        }
    }
}
