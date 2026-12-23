// SPDX-License-Identifier: GPL-3.0-or-later
//! WAV (RIFF WAVE, RF64 / BW64): header sizes of cut-off recordings fixed,
//! holes reported (and written) as silence.
//!
//! Provenance: the RIFF chunk layout (four-character id, 32-bit little-endian
//! size, even padding) and the `fmt ` / `data` chunks from Microsoft's
//! "Multimedia Programming Interface and Data Specifications 1.0" (1991) and
//! the WAVEFORMATEX / WAVEFORMATEXTENSIBLE documentation; RF64 and its `ds64`
//! chunk from EBU Tech 3306; BW64 from ITU-R BS.2088. 8-bit PCM is unsigned
//! (silence 0x80), wider PCM signed (silence 0). Original code.

use std::io;

use serde::Serialize;

use crate::bmff::TimeRange;
use crate::source::{read_vec, Plan, ReadAt};
use crate::{Details, Holes, MediaOutcome, UnitRange, Usable};

/// WAV findings.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct WavInfo {
    /// `RIFF`, `RF64` or `BW64`.
    pub container: String,
    /// `wFormatTag` (the sub-format for WAVE_FORMAT_EXTENSIBLE).
    pub format_tag: u16,
    /// `PCM`, `IEEE float`, ...
    pub format: String,
    /// Channels.
    pub channels: u16,
    /// Samples per second.
    pub sample_rate: u32,
    /// Bits per sample.
    pub bits: u16,
    /// Bytes per sample frame.
    pub block_align: u16,
    /// The `fmt ` chunk came from the reference file.
    pub header_from_reference: bool,
    /// File offset of the audio data.
    pub data_offset: u64,
    /// Data size the header declares (`None`: a placeholder such as 0).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_declared: Option<u64>,
    /// Data bytes present in the file (whole frames).
    pub data_present: u64,
    /// The header sizes were wrong (a cut-off recording).
    pub sizes_wrong: bool,
    /// Seconds of audio present.
    pub seconds: f64,
    /// Seconds that were not rescued (written as silence).
    pub silence: Vec<TimeRange>,
}

fn le16(b: &[u8], p: usize) -> u16 {
    b.get(p..p + 2)
        .map_or(0, |x| u16::from_le_bytes([x[0], x[1]]))
}
fn le32(b: &[u8], p: usize) -> u32 {
    b.get(p..p + 4)
        .map_or(0, |x| u32::from_le_bytes([x[0], x[1], x[2], x[3]]))
}
fn le64(b: &[u8], p: usize) -> u64 {
    b.get(p..p + 8).map_or(0, |x| {
        let mut a = [0u8; 8];
        a.copy_from_slice(x);
        u64::from_le_bytes(a)
    })
}

/// Whether the file starts like a WAV file.
pub fn sniff(h: &[u8]) -> bool {
    h.len() >= 12 && matches!(&h[..4], b"RIFF" | b"RF64" | b"BW64") && &h[8..12] == b"WAVE"
}

fn format_name(tag: u16) -> &'static str {
    match tag {
        1 => "PCM",
        2 => "MS ADPCM",
        3 => "IEEE float",
        6 => "A-law",
        7 => "mu-law",
        0x11 => "IMA ADPCM",
        0x55 => "MPEG layer III",
        0x50 => "MPEG",
        0xFFFE => "extensible",
        _ => "other",
    }
}

struct Chunk {
    id: [u8; 4],
    off: u64,
    size: u64,
}

/// The chunks after the 12-byte header (stops at damage or the end).
fn chunks(src: &dyn ReadAt, holes: &Holes, ds64_data: Option<u64>) -> io::Result<Vec<Chunk>> {
    let len = src.size();
    let mut v = Vec::new();
    let mut p = 12u64;
    while p + 8 <= len && v.len() < 10_000 {
        if holes.overlaps(p as usize, (p + 8) as usize) {
            break;
        }
        let h = read_vec(src, p, 8)?;
        let mut id = [0u8; 4];
        id.copy_from_slice(&h[..4]);
        if !id.iter().all(|c| (0x20..=0x7E).contains(c)) {
            break;
        }
        let mut size = u64::from(le32(&h, 4));
        if &id == b"data" && size == 0xFFFF_FFFF {
            size = ds64_data.unwrap_or(u64::MAX);
        }
        v.push(Chunk { id, off: p, size });
        let next = (p + 8).saturating_add(size).saturating_add(size & 1);
        if next > len || &id == b"data" && size == 0 {
            break;
        }
        p = next;
    }
    Ok(v)
}

fn riff_chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = id.to_vec();
    v.extend_from_slice(&(body.len() as u32).to_le_bytes());
    v.extend_from_slice(body);
    if body.len() % 2 == 1 {
        v.push(0);
    }
    v
}

/// Analyse and repair a WAV file.
pub(crate) fn repair(
    src: &dyn ReadAt,
    holes: &Holes,
    reference: Option<&dyn ReadAt>,
    want_output: bool,
) -> io::Result<MediaOutcome> {
    let len = src.size();
    let mut o = MediaOutcome::new(Details::None);
    let mut info = WavInfo::default();
    let head = read_vec(src, 0, 12)?;
    let head_ok = sniff(&head) && !holes.overlaps(0, 12);
    info.container = if head_ok {
        String::from_utf8_lossy(&head[..4]).into_owned()
    } else {
        "RIFF".into()
    };
    let mut ch = if head_ok {
        chunks(src, holes, None)?
    } else {
        Vec::new()
    };
    if let Some(d) = ch.iter().find(|c| &c.id == b"ds64") {
        let b = read_vec(src, d.off + 8, 24)?;
        ch = chunks(src, holes, Some(le64(&b, 8)))?;
    }
    // The format: own fmt chunk, else the reference's.
    let mut fmt: Option<Vec<u8>> = None;
    if let Some(f) = ch.iter().find(|c| &c.id == b"fmt ") {
        if f.size <= 4096 && !holes.overlaps(f.off as usize, (f.off + 8 + f.size) as usize) {
            fmt = Some(read_vec(src, f.off + 8, f.size as usize)?);
        }
    }
    let mut data_off: Option<u64> = ch.iter().find(|c| &c.id == b"data").map(|c| c.off + 8);
    let declared = ch
        .iter()
        .find(|c| &c.id == b"data")
        .map(|c| c.size)
        .filter(|&s| s != 0 && s != u64::MAX && s != 0xFFFF_FFFF);
    if fmt.is_none() || data_off.is_none() {
        if let Some(r) = reference {
            let none = Holes::none();
            let rch = chunks(r, &none, None)?;
            let rf = rch.iter().find(|c| &c.id == b"fmt ");
            let rd = rch.iter().find(|c| &c.id == b"data");
            if let (Some(rf), Some(rd)) = (rf, rd) {
                if fmt.is_none() && rf.size <= 4096 {
                    fmt = Some(read_vec(r, rf.off + 8, rf.size as usize)?);
                    info.header_from_reference = true;
                }
                if data_off.is_none() {
                    data_off = Some(rd.off + 8);
                    info.header_from_reference = true;
                }
            }
        }
    }
    let (Some(fmt), Some(data_off)) = (fmt, data_off) else {
        o.summary = "WAV: the header (fmt or data chunk) is damaged or missing; give a healthy recording from the same recorder with --reference".into();
        o.details = Details::Wav(info);
        return Ok(o);
    };
    let mut tag = le16(&fmt, 0);
    info.channels = le16(&fmt, 2);
    info.sample_rate = le32(&fmt, 4);
    info.block_align = le16(&fmt, 12).max(1);
    info.bits = le16(&fmt, 14);
    if tag == 0xFFFE && fmt.len() >= 26 {
        tag = le16(&fmt, 24);
    }
    info.format_tag = tag;
    info.format = format_name(tag).into();
    info.data_offset = data_off;
    info.data_declared = declared;
    let avail = len.saturating_sub(data_off);
    let want = declared.unwrap_or(avail).min(avail);
    let ba = u64::from(info.block_align);
    let present = want - want % ba;
    info.data_present = present;
    info.sizes_wrong = declared != Some(present) || info.header_from_reference;
    let byte_rate = u64::from(info.sample_rate) * ba;
    let to_s = |b: u64| -> f64 {
        if byte_rate == 0 {
            0.0
        } else {
            ((b as f64 / byte_rate as f64) * 1000.0).round() / 1000.0
        }
    };
    info.seconds = to_s(present);
    let data_end = data_off + present;
    let mut lost: Vec<UnitRange> = Vec::new();
    let mut lost_frames = 0u64;
    for s in holes.spans() {
        let a = s.start.max(data_off);
        let b = s.end.min(data_end);
        if a >= b {
            continue;
        }
        let fa = (a - data_off) / ba;
        let fb = (b - data_off).div_ceil(ba);
        lost_frames += fb - fa;
        lost.push(UnitRange { first: fa, end: fb });
        if info.silence.len() < 256 {
            info.silence.push(TimeRange {
                start_s: to_s(a - data_off),
                end_s: to_s(b - data_off),
            });
        }
    }
    let total = present / ba;
    let decoded = total - lost_frames.min(total);
    let before = lost.first().map_or(total, |r| r.first);
    o.usable = Some(Usable {
        unit: "sample_frames",
        total,
        before_damage: before,
        decoded,
        lost,
        percent: crate::percent(decoded, total),
    });
    o.seconds = Some(to_s(before * ba));
    let pcm = matches!(tag, 1 | 3);
    if !pcm && !holes.is_empty() {
        o.notes.push(format!(
            "{} audio is compressed: zeroed holes are not silence and may click",
            info.format
        ));
    }
    // Chunks that follow the audio (LIST, bext, ...) are kept when intact.
    let header_damaged = holes.overlaps(0, data_off as usize);
    if want_output && (info.sizes_wrong || !holes.is_empty()) {
        let mut pre: Vec<u8> = riff_chunk(b"fmt ", &fmt);
        for c in &ch {
            let end = c.off + 8 + c.size + (c.size & 1);
            if matches!(&c.id, b"fmt " | b"data" | b"ds64" | b"JUNK" | b"junk")
                || c.off >= data_off
                || end > data_off
                || holes.overlaps(c.off as usize, end as usize)
                || c.size > (16 << 20)
            {
                continue;
            }
            pre.extend(read_vec(src, c.off, (end - c.off) as usize)?);
        }
        let total_size = 4 + pre.len() as u64 + 8 + present + (present & 1);
        let rf64 = total_size > u64::from(u32::MAX) - 64;
        let mut h = Vec::new();
        if rf64 {
            h.extend_from_slice(b"RF64");
            h.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            h.extend_from_slice(b"WAVE");
            let mut ds = Vec::new();
            ds.extend_from_slice(&(total_size + 36).to_le_bytes());
            ds.extend_from_slice(&present.to_le_bytes());
            ds.extend_from_slice(&total.to_le_bytes());
            ds.extend_from_slice(&0u32.to_le_bytes());
            h.extend(riff_chunk(b"ds64", &ds));
        } else {
            h.extend_from_slice(b"RIFF");
            h.extend_from_slice(&(total_size as u32).to_le_bytes());
            h.extend_from_slice(b"WAVE");
        }
        h.extend(pre);
        h.extend_from_slice(b"data");
        h.extend_from_slice(&(if rf64 { 0xFFFF_FFFF } else { present as u32 }).to_le_bytes());
        let mut plan = Plan::default();
        plan.bytes(h);
        let silence = if tag == 1 && info.bits <= 8 { 0x80 } else { 0 };
        let mut p = data_off;
        for s in holes.spans() {
            let a = s.start.max(p);
            let b = s.end.min(data_end);
            if a >= b {
                continue;
            }
            plan.copy(p, a - p);
            plan.fill(silence, b - a);
            p = b;
        }
        plan.copy(p, data_end - p);
        if present & 1 == 1 {
            plan.bytes(vec![0]);
        }
        o.plan = Some((
            plan,
            format!(
                "{}header sizes set to the {} bytes of audio present{}",
                if info.header_from_reference || header_damaged {
                    "header from the reference, "
                } else {
                    ""
                },
                present,
                if holes.is_empty() {
                    String::new()
                } else {
                    format!(", {} unrescued frame(s) as silence", lost_frames)
                }
            ),
        ));
    }
    o.summary = format!(
        "WAV {} {} ch {} Hz {}-bit: {:.1} s present{}{}",
        info.format,
        info.channels,
        info.sample_rate,
        info.bits,
        info.seconds,
        if info.sizes_wrong {
            "; header sizes wrong (cut-off recording)"
        } else {
            ""
        },
        if lost_frames > 0 {
            format!("; {} frame(s) not rescued (silence)", lost_frames)
        } else {
            String::new()
        }
    );
    o.details = Details::Wav(info);
    Ok(o)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::Rng;
    use crate::testmedia::wav_pcm;
    use crate::Span;

    fn run(d: &[u8], holes: &[Span]) -> MediaOutcome {
        let h = Holes::new(holes, d.len());
        repair(&d.to_vec(), &h, None, true).unwrap()
    }

    #[test]
    fn truncated_recording_gets_its_sizes() {
        let w = wav_pcm(48000, 2, 16, 48000);
        let o = run(&w, &[]);
        assert!(o.plan.is_none(), "{}", o.summary);
        // A recorder that died: sizes 0, file cut mid-frame.
        let mut t = w[..100_003].to_vec();
        t[4..8].fill(0);
        t[40..44].fill(0);
        let o = run(&t, &[]);
        let Details::Wav(i) = &o.details else {
            panic!()
        };
        assert!(i.sizes_wrong);
        assert_eq!(i.data_present, 100_000 - 44); // whole frames (4 bytes)
        let out = o.plan.unwrap().0.to_vec(&t).unwrap();
        assert_eq!(le32(&out, 4) as usize, out.len() - 8);
        assert_eq!(le32(&out, 40) as usize, out.len() - 44);
        assert_eq!(&out[44..], &t[44..100_000]);
    }

    #[test]
    fn holes_are_silence() {
        let w = wav_pcm(8000, 1, 8, 8000);
        let mut d = w.clone();
        d[1000..2000].fill(0);
        let o = run(&d, &[Span::new(1000, 2000)]);
        let Details::Wav(i) = &o.details else {
            panic!()
        };
        assert_eq!(i.silence.len(), 1);
        let out = o.plan.unwrap().0.to_vec(&d).unwrap();
        assert!(out[1000..2000].iter().all(|&b| b == 0x80));
        assert_eq!(o.usable.unwrap().decoded, 8000 - 1000);
    }

    #[test]
    fn fuzz_never_panics() {
        let seed = wav_pcm(1000, 2, 16, 500);
        let mut g = Rng(3);
        for n in 0..80 {
            let _ = run(&seed[..n], &[]);
        }
        for _ in 0..300 {
            let mut d = seed.clone();
            let i = (g.next() as usize) % 64;
            d[i] ^= 1 << (g.next() % 8);
            let a = (g.next() as usize) % d.len();
            let _ = run(&d, &[Span::new(a as u64, a as u64 + 50)]);
        }
    }
}
