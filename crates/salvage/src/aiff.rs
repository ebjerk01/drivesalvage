// SPDX-License-Identifier: GPL-3.0-or-later
//! AIFF / AIFF-C: chunk sizes and the sample frame count of cut-off
//! recordings fixed, holes reported (and written) as silence.
//!
//! Provenance: Apple's "Audio Interchange File Format: AIFF, version 1.3"
//! (1989) and the AIFF-C draft (1991): `FORM` container with big-endian
//! sizes and even padding, `COMM` (channels, sample frames, sample size,
//! 80-bit IEEE 754 extended sample rate, AIFF-C compression type) and `SSND`
//! (offset, block size, data). PCM in AIFF is signed (silence 0). Original
//! code.

use std::io;

use serde::Serialize;

use crate::bmff::TimeRange;
use crate::source::{read_vec, Plan, ReadAt};
use crate::{Details, Holes, MediaOutcome, UnitRange, Usable};

/// AIFF findings.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct AiffInfo {
    /// `AIFF` or `AIFC`.
    pub form: String,
    /// AIFF-C compression type (`NONE`, `sowt`, ...).
    pub compression: String,
    /// Channels.
    pub channels: u16,
    /// Bits per sample.
    pub bits: u16,
    /// Sampling rate.
    pub sample_rate: f64,
    /// Sample frames the header declares.
    pub frames_declared: u32,
    /// Whole sample frames present.
    pub frames_present: u64,
    /// The `COMM` chunk came from the reference.
    pub header_from_reference: bool,
    /// Header sizes or frame count were wrong.
    pub sizes_wrong: bool,
    /// Seconds present.
    pub seconds: f64,
    /// Not rescued (written as silence).
    pub silence: Vec<TimeRange>,
}

fn be16(b: &[u8], p: usize) -> u16 {
    b.get(p..p + 2)
        .map_or(0, |x| u16::from_be_bytes([x[0], x[1]]))
}
fn be32(b: &[u8], p: usize) -> u32 {
    b.get(p..p + 4)
        .map_or(0, |x| u32::from_be_bytes([x[0], x[1], x[2], x[3]]))
}

/// IEEE 754 80-bit extended to f64.
fn ext80(b: &[u8]) -> f64 {
    if b.len() < 10 {
        return 0.0;
    }
    let e = i32::from(u16::from_be_bytes([b[0], b[1]]) & 0x7FFF);
    let mut m = [0u8; 8];
    m.copy_from_slice(&b[2..10]);
    let m = u64::from_be_bytes(m);
    if e == 0 || e == 0x7FFF {
        return 0.0;
    }
    let v = m as f64 * 2f64.powi(e - 16383 - 63);
    if b[0] & 0x80 != 0 {
        -v
    } else {
        v
    }
}

/// Whether the file starts like an AIFF file.
pub fn sniff(h: &[u8]) -> bool {
    h.len() >= 12 && &h[..4] == b"FORM" && matches!(&h[8..12], b"AIFF" | b"AIFC")
}

fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = id.to_vec();
    v.extend_from_slice(&(body.len() as u32).to_be_bytes());
    v.extend_from_slice(body);
    if body.len() % 2 == 1 {
        v.push(0);
    }
    v
}

struct Ck {
    id: [u8; 4],
    off: u64,
    size: u64,
}

fn chunks(src: &dyn ReadAt, holes: &Holes) -> io::Result<Vec<Ck>> {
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
        let size = u64::from(be32(&h, 4));
        v.push(Ck { id, off: p, size });
        let next = (p + 8).saturating_add(size).saturating_add(size & 1);
        if next > len || (&id == b"SSND" && size == 0) {
            break;
        }
        p = next;
    }
    Ok(v)
}

/// Bytes per sample frame for formats with a fixed frame size.
fn frame_bytes(comp: &[u8], ch: u16, bits: u16) -> Option<u64> {
    let per = match comp {
        b"NONE" | b"sowt" | b"twos" | b"raw " | b"in24" | b"in32" | b"fl32" | b"FL32" | b"fl64"
        | b"FL64" => u64::from(bits).div_ceil(8),
        b"ulaw" | b"ULAW" | b"alaw" | b"ALAW" => 1,
        _ => return None,
    };
    Some((per * u64::from(ch)).max(1))
}

/// Analyse and repair an AIFF / AIFF-C file.
pub(crate) fn repair(
    src: &dyn ReadAt,
    holes: &Holes,
    reference: Option<&dyn ReadAt>,
    want_output: bool,
) -> io::Result<MediaOutcome> {
    let len = src.size();
    let mut o = MediaOutcome::new(Details::None);
    let mut info = AiffInfo::default();
    let head = read_vec(src, 0, 12)?;
    let head_ok = sniff(&head) && !holes.overlaps(0, 12);
    info.form = if head_ok {
        String::from_utf8_lossy(&head[8..12]).into_owned()
    } else {
        "AIFF".into()
    };
    let ch = if head_ok {
        chunks(src, holes)?
    } else {
        Vec::new()
    };
    let mut comm: Option<Vec<u8>> = None;
    if let Some(c) = ch.iter().find(|c| &c.id == b"COMM") {
        if c.size <= 4096 && !holes.overlaps(c.off as usize, (c.off + 8 + c.size) as usize) {
            comm = Some(read_vec(src, c.off + 8, c.size as usize)?);
        }
    }
    let mut ssnd = ch
        .iter()
        .find(|c| &c.id == b"SSND")
        .map(|c| (c.off, c.size));
    if comm.is_none() || ssnd.is_none() {
        if let Some(r) = reference {
            let rch = chunks(r, &Holes::none())?;
            if comm.is_none() {
                if let Some(c) = rch.iter().find(|c| &c.id == b"COMM" && c.size <= 4096) {
                    comm = Some(read_vec(r, c.off + 8, c.size as usize)?);
                    info.header_from_reference = true;
                }
            }
            if ssnd.is_none() {
                if let Some(c) = rch.iter().find(|c| &c.id == b"SSND") {
                    ssnd = Some((c.off, 0));
                    info.header_from_reference = true;
                }
            }
        }
    }
    let (Some(comm), Some((ssnd_off, ssnd_size))) = (comm, ssnd) else {
        o.summary = "AIFF: the COMM or SSND chunk is damaged or missing; give a healthy recording from the same recorder with --reference".into();
        o.details = Details::Aiff(info);
        return Ok(o);
    };
    info.channels = be16(&comm, 0);
    info.frames_declared = be32(&comm, 2);
    info.bits = be16(&comm, 6);
    info.sample_rate = ext80(comm.get(8..18).unwrap_or(&[]));
    let comp: [u8; 4] = comm
        .get(18..22)
        .and_then(|c| c.try_into().ok())
        .unwrap_or(*b"NONE");
    info.compression = String::from_utf8_lossy(&comp).into_owned();
    let ss_hdr = read_vec(src, ssnd_off + 8, 8)?;
    let ss_offset = u64::from(be32(&ss_hdr, 0));
    let data_off = ssnd_off + 16 + ss_offset;
    let fb = frame_bytes(&comp, info.channels, info.bits);
    let avail = len.saturating_sub(data_off);
    let declared_data = if ssnd_size >= 8 + ss_offset {
        Some(ssnd_size - 8 - ss_offset)
    } else {
        None
    };
    let want = declared_data.unwrap_or(avail).min(avail);
    let present = match fb {
        Some(f) => want - want % f,
        None => want,
    };
    let frames = fb.map_or(u64::from(info.frames_declared), |f| present / f);
    info.frames_present = frames;
    info.sizes_wrong = declared_data != Some(present)
        || (fb.is_some() && u64::from(info.frames_declared) != frames)
        || info.header_from_reference;
    let rate = info.sample_rate;
    let bytes_per_s = fb.map_or(0.0, |f| f as f64 * rate);
    let to_s = |b: u64| {
        if bytes_per_s > 0.0 {
            ((b as f64 / bytes_per_s) * 1000.0).round() / 1000.0
        } else {
            0.0
        }
    };
    info.seconds = to_s(present);
    let data_end = data_off + present;
    let f = fb.unwrap_or(1);
    let mut lost = Vec::new();
    let mut lost_frames = 0u64;
    for s in holes.spans() {
        let a = s.start.max(data_off);
        let b = s.end.min(data_end);
        if a >= b {
            continue;
        }
        let fa = (a - data_off) / f;
        let fbb = (b - data_off).div_ceil(f);
        lost_frames += fbb - fa;
        lost.push(UnitRange {
            first: fa,
            end: fbb,
        });
        if info.silence.len() < 256 {
            info.silence.push(TimeRange {
                start_s: to_s(a - data_off),
                end_s: to_s(b - data_off),
            });
        }
    }
    let total = present / f;
    let decoded = total - lost_frames.min(total);
    let before = lost.first().map_or(total, |r: &UnitRange| r.first);
    o.usable = Some(Usable {
        unit: "sample_frames",
        total,
        before_damage: before,
        decoded,
        lost,
        percent: crate::percent(decoded, total),
    });
    o.seconds = Some(to_s(before * f));
    if fb.is_none() {
        o.notes.push(format!(
            "compression '{}' has no fixed frame size; the frame count is left as declared",
            info.compression.trim()
        ));
    }
    if want_output && (info.sizes_wrong || !holes.is_empty()) {
        let mut comm2 = comm.clone();
        if fb.is_some() && comm2.len() >= 6 {
            comm2[2..6].copy_from_slice(&(frames.min(u64::from(u32::MAX)) as u32).to_be_bytes());
        }
        let mut body = info.form.as_bytes().to_vec();
        body.extend(chunk(b"COMM", &comm2));
        for c in &ch {
            let end = c.off + 8 + c.size + (c.size & 1);
            if matches!(&c.id, b"COMM" | b"SSND")
                || end > len
                || c.size > (16 << 20)
                || holes.overlaps(c.off as usize, end as usize)
            {
                continue;
            }
            body.extend(read_vec(src, c.off, (end - c.off) as usize)?);
        }
        let ssnd_len = 8 + ss_offset + present;
        let form_size = body.len() as u64 + 8 + ssnd_len + (ssnd_len & 1);
        if form_size > u64::from(u32::MAX) {
            o.notes
                .push("the audio is larger than AIFF allows (4 GiB); not repaired".into());
        } else {
            let mut h = b"FORM".to_vec();
            h.extend_from_slice(&(form_size as u32).to_be_bytes());
            h.extend(body);
            h.extend_from_slice(b"SSND");
            h.extend_from_slice(&(ssnd_len as u32).to_be_bytes());
            let mut plan = Plan::default();
            plan.bytes(h);
            plan.copy(ssnd_off + 8, 8);
            let mut p = ssnd_off + 16;
            for s in holes.spans() {
                let a = s.start.max(p);
                let b = s.end.min(data_end);
                if a >= b {
                    continue;
                }
                plan.copy(p, a - p);
                plan.fill(0, b - a);
                p = b;
            }
            plan.copy(p, data_end.saturating_sub(p));
            if ssnd_len & 1 == 1 {
                plan.bytes(vec![0]);
            }
            o.plan = Some((
                plan,
                format!(
                    "FORM, SSND sizes and the frame count set to the {frames} frame(s) present{}",
                    if lost_frames > 0 {
                        format!(", {lost_frames} unrescued frame(s) as silence")
                    } else {
                        String::new()
                    }
                ),
            ));
        }
    }
    o.summary = format!(
        "{} {} ch {} Hz {}-bit: {:.1} s present{}",
        info.form,
        info.channels,
        info.sample_rate.round(),
        info.bits,
        info.seconds,
        if info.sizes_wrong {
            "; header sizes wrong (cut-off recording)"
        } else {
            ""
        }
    );
    o.details = Details::Aiff(info);
    Ok(o)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::Rng;
    use crate::testmedia::aiff_pcm;
    use crate::Span;

    fn run(d: &[u8], holes: &[Span]) -> MediaOutcome {
        let h = Holes::new(holes, d.len());
        repair(&d.to_vec(), &h, None, true).unwrap()
    }

    #[test]
    fn rate_and_truncation() {
        let a = aiff_pcm(44100, 2, 16, 44100);
        let o = run(&a, &[]);
        let Details::Aiff(i) = &o.details else {
            panic!()
        };
        assert_eq!(i.sample_rate, 44100.0);
        assert!(o.plan.is_none(), "{}", o.summary);
        let t = &a[..50_001];
        let o = run(t, &[]);
        let Details::Aiff(i) = &o.details else {
            panic!()
        };
        assert!(i.sizes_wrong);
        let out = o.plan.unwrap().0.to_vec(&t.to_vec()).unwrap();
        assert_eq!(be32(&out, 4) as usize, out.len() - 8);
        let frames = be32(&out, 22) as usize;
        assert_eq!(frames, (50_000 - 54) / 4);
    }

    #[test]
    fn fuzz_never_panics() {
        let seed = aiff_pcm(8000, 1, 16, 300);
        let mut g = Rng(9);
        for n in 0..80 {
            let _ = run(&seed[..n], &[]);
        }
        for _ in 0..300 {
            let mut d = seed.clone();
            let i = (g.next() as usize) % 64;
            d[i] ^= 1 << (g.next() % 8);
            let a = (g.next() as usize) % d.len();
            let _ = run(&d, &[Span::new(a as u64, a as u64 + 30)]);
        }
    }
}
