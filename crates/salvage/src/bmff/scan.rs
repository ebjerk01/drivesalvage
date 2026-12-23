// SPDX-License-Identifier: GPL-3.0-or-later
//! Find the samples in an `mdat` that has no sample table (the `moov` was
//! never written or is lost), with the help of a healthy reference file from
//! the same camera: video access units are found by walking length-prefixed
//! NAL units, the bytes between them are audio chunks, split into AAC frames
//! (or uncompressed frames) with what the reference's samples show.
//!
//! Provenance: the idea of rebuilding an index from a reference recording is
//! the one popularised by the "untrunc" tool, described in its public README;
//! its source was not read. Everything here is original over the NAL and AAC
//! boundary tests of [`super::nal`] (ITU-T H.264 / H.265 NAL syntax, ISO/IEC
//! 14496-15 length prefixes, ISO/IEC 14496-3 raw data block framing).

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

use super::moov::{Codec, Movie, Sample};
use super::nal::{self, AacModel};
use super::poc::{self, Pic};
use crate::source::{read_vec, ReadAt, Window};
use crate::Holes;

/// How video samples look in the reference.
#[derive(Debug, Clone)]
pub(crate) struct VideoModel {
    /// Index of the track in the reference movie.
    pub track: usize,
    pub codec: Codec,
    /// Usual sample duration (media timescale).
    pub dur: u32,
    pub timescale: u32,
    pub nals: nal::NalProfile,
}

/// How audio samples look in the reference.
#[derive(Debug, Clone)]
pub(crate) enum AudioKind {
    Aac(Box<AacModel>),
    /// Bytes per sample frame.
    Pcm(u32),
}

/// The reference's audio track.
#[derive(Debug, Clone)]
pub(crate) struct AudioModel {
    pub track: usize,
    pub kind: AudioKind,
    pub dur: u32,
    pub timescale: u32,
}

fn usual_dur(s: &[Sample]) -> u32 {
    let mut d: Vec<u32> = s.iter().map(|x| x.dur).filter(|&d| d > 0).collect();
    d.sort_unstable();
    let mut best = (1u32, 0usize);
    let mut i = 0;
    while i < d.len() {
        let j = d[i..].iter().take_while(|&&x| x == d[i]).count();
        if j > best.1 {
            best = (d[i], j);
        }
        i += j;
    }
    best.0
}

/// Learn the models from the reference file and its movie.
pub(crate) fn learn(
    r: &dyn ReadAt,
    m: &Movie,
) -> io::Result<(Option<VideoModel>, Option<AudioModel>, f64)> {
    let mut w = Window::new(r, 1 << 20);
    let mut video = None;
    let mut audio = None;
    let mut bytes = 0u64;
    let mut secs = 0f64;
    for (i, t) in m.tracks.iter().enumerate() {
        let Some(c) = t.codec else { continue };
        if t.samples.is_empty() {
            continue;
        }
        let sz: u64 = t.samples.iter().map(|s| u64::from(s.size)).sum();
        bytes += sz;
        let d = t
            .samples
            .last()
            .map_or(0.0, |s| (s.dts + u64::from(s.dur) * u64::from(s.n)) as f64)
            / f64::from(t.timescale.max(1));
        secs = secs.max(d);
        match c {
            Codec::Avc { .. } | Codec::Hevc { .. } if t.is_video() && video.is_none() => {
                let s: Vec<(u64, u64)> = t
                    .samples
                    .iter()
                    .take(3000)
                    .map(|s| (s.off, u64::from(s.size)))
                    .collect();
                video = Some(VideoModel {
                    track: i,
                    codec: c,
                    dur: usual_dur(&t.samples),
                    timescale: t.timescale,
                    nals: nal::NalProfile::learn(&mut w, c, &s)?,
                });
            }
            Codec::Aac if t.is_audio() && audio.is_none() => {
                let mut first = [false; 256];
                let mut first_n = [0usize; 256];
                let (mut ends, mut n, mut ics, mut longs) = (0usize, 0usize, 0usize, 0usize);
                let mut long = [false; 128];
                let mut sizes: Vec<u32> = Vec::new();
                for s in t.samples.iter().take(5000) {
                    if s.size < 2 {
                        continue;
                    }
                    let b = w.get(s.off, 6.min(s.size as usize))?;
                    if let Some(&f) = b.first() {
                        first[usize::from(f)] = true;
                        first_n[usize::from(f)] += 1;
                    }
                    match nal::aac_ics(b) {
                        nal::Ics::Bad => {}
                        nal::Ics::Pass => ics += 1,
                        nal::Ics::Long(s) => {
                            ics += 1;
                            longs += 1;
                            long[usize::from(s)] = true;
                        }
                    }
                    let e = w.get(s.off + u64::from(s.size) - 2, 2)?;
                    if e.len() == 2 && nal::aac_end_ok(e[0], e[1]) {
                        ends += 1;
                    }
                    n += 1;
                    sizes.push(s.size);
                }
                if n == 0 {
                    continue;
                }
                let min = sizes.iter().copied().min().unwrap_or(2);
                let max = sizes.iter().copied().max().unwrap_or(2);
                let mean = sizes.iter().map(|&x| f64::from(x)).sum::<f64>() / n as f64;
                let (mode, share) = t.chunk_mode;
                audio = Some(AudioModel {
                    track: i,
                    kind: AudioKind::Aac(Box::new(AacModel {
                        first,
                        rare: first_n.map(|k| k > 0 && k * 50 < n),
                        end_check: ends * 100 >= n * 98,
                        min,
                        max,
                        mean,
                        per_chunk: (share >= 0.9 && mode > 0).then_some(mode),
                        ics_check: ics * 100 >= n * 99,
                        long,
                        long_check: longs >= 20,
                    })),
                    dur: usual_dur(&t.samples),
                    timescale: t.timescale,
                });
            }
            Codec::Pcm { frame } if t.is_audio() && audio.is_none() && frame > 0 => {
                audio = Some(AudioModel {
                    track: i,
                    kind: AudioKind::Pcm(frame),
                    dur: usual_dur(&t.samples),
                    timescale: t.timescale,
                });
            }
            _ => {}
        }
    }
    let rate = if secs > 0.0 { bytes as f64 / secs } else { 0.0 };
    Ok((video, audio, rate))
}

/// What the scan found.
#[derive(Debug, Default)]
pub(crate) struct Scanned {
    /// Video samples; `false`: a gap marker (damage) that breaks decoding
    /// until the next sync sample.
    pub video: Vec<(Sample, bool)>,
    pub audio: Vec<Sample>,
    /// Bytes that matched neither track.
    pub unclassified: u64,
    /// Audio chunks that could not be split.
    pub audio_chunks_dropped: u64,
    /// Bytes in holes.
    pub hole_bytes: u64,
    /// The scan was cut at the end of the data inside a sample.
    pub cut_at_end: bool,
    /// The first parameter sets found in the stream.
    pub stream_param_sets: Vec<Vec<u8>>,
    /// H.264 with B-frames: composition offsets were set from the picture
    /// order counts, and the video must be delayed by this much (media
    /// timescale).
    pub video_delay: Option<u64>,
    /// Pictures whose order could not be read (unknown parameter sets or a
    /// picture order count type other than 0).
    pub poc_unknown: u64,
}

struct Scanner<'a, 'b> {
    w: Window<'a>,
    holes: &'b Holes,
    end: u64,
    video: Option<&'b VideoModel>,
    audio: Option<&'b AudioModel>,
}

impl Scanner<'_, '_> {
    fn au(&mut self, p: u64, lim: u64) -> io::Result<Option<nal::Au>> {
        match self.video {
            Some(v) => nal::parse_au(&mut self.w, v.codec, &v.nals, p, lim),
            None => Ok(None),
        }
    }

    fn audio_start_ok(&mut self, p: u64) -> io::Result<bool> {
        Ok(match self.audio.map(|a| &a.kind) {
            Some(AudioKind::Aac(m)) => {
                let b = self.w.get(p, 6)?;
                m.start_ok(b)
            }
            Some(AudioKind::Pcm(_)) => true,
            None => false,
        })
    }

    /// A strongly confirmed access unit start at `p`.
    fn strong(&mut self, p: u64, lim: u64) -> io::Result<bool> {
        let Some(a) = self.au(p, lim)? else {
            return Ok(false);
        };
        if a.cut {
            return Ok(false);
        }
        if a.nals >= 2 || a.end >= lim {
            return Ok(true);
        }
        if self.au(a.end, lim)?.is_some() {
            return Ok(true);
        }
        self.audio_start_ok(a.end)
    }

    /// The next confirmed access unit start in `[from, lim)`.
    fn next_video(&mut self, from: u64, lim: u64) -> io::Result<Option<u64>> {
        let Some(v) = self.video else {
            return Ok(None);
        };
        let ls = nal::len_size(v.codec).unwrap_or(4);
        let mut p = from;
        while p + ls as u64 + 2 < lim {
            let b = self.w.get(p, 1 << 16)?.to_vec();
            if b.len() < ls + 3 {
                break;
            }
            let n = (b.len() - ls - 2).min((lim - p) as usize);
            for i in 0..n {
                // Quick filters: a length below 64 MiB, then the header.
                if ls == 4 && b[i] != 0 {
                    continue;
                }
                match nal::classify(v.codec, &b[i + ls..]) {
                    Some(x) if x.au_start => {}
                    _ => continue,
                }
                let q = p + i as u64;
                if self.strong(q, lim)? {
                    return Ok(Some(q));
                }
            }
            p += n as u64;
        }
        Ok(None)
    }
}

/// Scan `[start, end)` of `src`. `rate`: bytes per second of the reference,
/// used to estimate time lost in holes until the file's own rate is known.
#[allow(clippy::too_many_arguments)]
pub(crate) fn scan(
    src: &dyn ReadAt,
    holes: &Holes,
    start: u64,
    end: u64,
    video: Option<&VideoModel>,
    audio: Option<&AudioModel>,
    rate: f64,
    ref_param_sets: &[Vec<u8>],
    cancel: Option<&AtomicBool>,
) -> io::Result<Scanned> {
    let mut params = poc::Params::default();
    for p in ref_param_sets {
        params.add(p);
    }
    let mut pics: Vec<Option<Pic>> = Vec::new();
    let mut s = Scanner {
        w: Window::new(src, 8 << 20),
        holes,
        end,
        video,
        audio,
    };
    let mut out = Scanned::default();
    let (mut vt, mut at) = (0u64, 0u64);
    let mut good_bytes = 0u64;
    let mut pos = start;
    let mut steps = 0u64;
    while pos < s.end {
        steps += 1;
        if steps.is_multiple_of(4096) && cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        // A hole: estimate the time it hides, then find the next picture.
        let h_end = s.holes.skip(pos as usize) as u64;
        if h_end > pos {
            let lost = h_end.min(s.end) - pos;
            out.hole_bytes += lost;
            let secs_so_far = video.map_or(0.0, |v| vt as f64 / f64::from(v.timescale.max(1)));
            let r = if secs_so_far > 1.0 && good_bytes > 0 {
                good_bytes as f64 / secs_so_far
            } else {
                rate
            };
            if r > 0.0 {
                let secs = (lost as f64 / r).min(1e6);
                if let Some(v) = video {
                    let k = (secs * f64::from(v.timescale) / f64::from(v.dur.max(1))).round();
                    vt += k as u64 * u64::from(v.dur);
                }
                if let Some(a) = audio {
                    let k = (secs * f64::from(a.timescale) / f64::from(a.dur.max(1))).round();
                    at += k as u64 * u64::from(a.dur);
                }
            }
            if let Some(mut gap) = out.video.last().map(|x| x.0) {
                gap.dts = vt;
                out.video.push((gap, false));
                pics.push(None);
            }
            pos = h_end.min(s.end);
            if video.is_some() {
                let lim = s.holes.next_from(pos as usize).map_or(s.end, |x| x as u64);
                let next = s.next_video(pos, lim.min(s.end))?.unwrap_or(lim.min(s.end));
                out.unclassified += next - pos;
                pos = next;
            }
            continue;
        }
        let lim = s
            .holes
            .next_from(pos as usize)
            .map_or(s.end, |x| x as u64)
            .min(s.end);
        if let Some(v) = video {
            if let Some(a) = s.au(pos, lim)? {
                if a.cut {
                    out.cut_at_end = lim == s.end;
                    // The unit runs into damage or the end: drop it.
                    out.unclassified += lim - pos;
                    pos = lim;
                    continue;
                }
                let size = a.end - pos;
                if out.stream_param_sets.is_empty() && a.sync {
                    out.stream_param_sets = param_sets(src, v.codec, pos, a.end)?;
                    for p in &out.stream_param_sets {
                        params.add(p);
                    }
                }
                let pic = match (v.codec, a.first_vcl) {
                    (Codec::Avc { .. }, Some(fv)) => {
                        let h = read_vec(src, fv, 64.min((a.end - fv) as usize))?;
                        params.poc_lsb(&h).map(|(lsb, sps)| Pic {
                            lsb,
                            log2_max_lsb: sps.log2_max_poc_lsb(),
                            idr: h[0] & 0x1F == 5,
                            reference: h[0] & 0x60 != 0,
                        })
                    }
                    _ => None,
                };
                if pic.is_none() {
                    out.poc_unknown += 1;
                }
                pics.push(pic);
                out.video.push((
                    Sample {
                        off: pos,
                        dts: vt,
                        size: size.min(u64::from(u32::MAX)) as u32,
                        dur: v.dur,
                        cto: 0,
                        n: 1,
                        sdi: 1,
                        sync: a.sync,
                    },
                    true,
                ));
                good_bytes += size;
                vt += u64::from(v.dur);
                pos = a.end;
                continue;
            }
        }
        // Not video: an audio chunk up to the next picture (or the limit).
        let next = if video.is_some() {
            s.next_video(pos + 1, lim)?
        } else {
            None
        };
        let cend = next.unwrap_or(lim);
        let cut = next.is_none();
        let Some(a) = audio else {
            out.unclassified += cend - pos;
            pos = cend;
            continue;
        };
        let len = cend - pos;
        match &a.kind {
            AudioKind::Pcm(frame) => {
                let frame = u64::from(*frame);
                let mut n = len / frame;
                let mut p = pos;
                while n > 0 {
                    let k = n.min(u64::from(u32::MAX) / frame).min(1 << 20);
                    out.audio.push(Sample {
                        off: p,
                        dts: at,
                        size: (k * frame) as u32,
                        dur: a.dur,
                        cto: 0,
                        n: k as u32,
                        sdi: 1,
                        sync: true,
                    });
                    at += k * u64::from(a.dur);
                    p += k * frame;
                    n -= k;
                }
                good_bytes += p - pos;
                out.unclassified += cend - p;
            }
            AudioKind::Aac(m) => {
                let (got, used) = split_run(src, pos, cend, m, cut, video.is_none())?;
                if got.is_empty() {
                    out.audio_chunks_dropped += 1;
                    let est = (len as f64 / m.mean.max(1.0)).round() as u64;
                    at += est * u64::from(a.dur);
                } else {
                    for (o, sz) in got {
                        out.audio.push(Sample {
                            off: o,
                            dts: at,
                            size: sz,
                            dur: a.dur,
                            cto: 0,
                            n: 1,
                            sync: true,
                            sdi: 1,
                        });
                        at += u64::from(a.dur);
                    }
                }
                good_bytes += used;
                out.unclassified += len - used;
            }
        }
        if cut && lim == s.end {
            out.cut_at_end = true;
        }
        pos = cend;
    }
    // Composition offsets from the picture order counts (H.264).
    if let Some(v) = video {
        let known = pics.iter().filter(|p| p.is_some()).count();
        if known > 0 && out.poc_unknown == 0 && pics.len() == out.video.len() {
            let (offs, delay) = poc::offsets(&pics);
            if offs.iter().any(|&o| o != delay) {
                let d = i64::from(v.dur);
                for ((s, _), o) in out.video.iter_mut().zip(&offs) {
                    s.cto = (o * d).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
                }
                out.video_delay = Some((delay * d).max(0) as u64);
            }
        }
    }
    Ok(out)
}

/// Split `[pos, end)` into AAC frames. `cut`: the run ends inside a frame.
/// `stream`: audio-only file, the run may be long and is split window by
/// window. Returns the frames and the bytes they cover.
fn split_run(
    src: &dyn ReadAt,
    pos: u64,
    end: u64,
    m: &AacModel,
    cut: bool,
    stream: bool,
) -> io::Result<(Vec<(u64, u32)>, u64)> {
    const WIN: u64 = 256 << 10;
    let mut out = Vec::new();
    let mut used = 0u64;
    if !stream {
        if end - pos > (8 << 20) {
            return Ok((out, 0));
        }
        let c = read_vec(src, pos, (end - pos) as usize)?;
        if let Some(b) = nal::split_aac(&c, m, cut) {
            for w in b.windows(2) {
                out.push((pos + w[0] as u64, (w[1] - w[0]) as u32));
            }
            used = *b.last().unwrap_or(&0) as u64;
        }
        return Ok((out, used));
    }
    let mut p = pos;
    while p < end {
        let e = (p + WIN).min(end);
        let c = read_vec(src, p, (e - p) as usize)?;
        let last = e == end && !cut;
        match nal::split_aac(&c, m, !last) {
            Some(b) if b.len() >= 2 && *b.last().unwrap_or(&0) > 0 => {
                for w in b.windows(2) {
                    out.push((p + w[0] as u64, (w[1] - w[0]) as u32));
                }
                let adv = *b.last().unwrap_or(&0) as u64;
                used += adv;
                p += adv;
            }
            _ => {
                // Skip to the next plausible frame start.
                let skip = c
                    .iter()
                    .enumerate()
                    .skip(1)
                    .find(|(i, _)| {
                        *i >= 2 && nal::aac_end_ok(c[i - 2], c[i - 1]) && m.start_ok(&c[*i..])
                    })
                    .map_or(c.len(), |(i, _)| i);
                p += skip.max(1) as u64;
            }
        }
    }
    Ok((out, used))
}

/// SPS/PPS (and VPS) units of the access unit at `[pos, end)`.
fn param_sets(src: &dyn ReadAt, codec: Codec, pos: u64, end: u64) -> io::Result<Vec<Vec<u8>>> {
    let mut v = Vec::new();
    let Some(ls) = nal::len_size(codec) else {
        return Ok(v);
    };
    let mut w = Window::new(src, 1 << 16);
    let mut p = pos;
    while p + ls as u64 + 1 < end && v.len() < 16 {
        let b = w.get(p, ls + 2)?;
        if b.len() < ls + 2 {
            break;
        }
        let l = b[..ls].iter().fold(0u64, |a, &x| (a << 8) | u64::from(x));
        let is_ps = match codec {
            Codec::Avc { .. } => matches!(b[ls] & 0x1F, 7 | 8),
            _ => matches!((b[ls] >> 1) & 0x3F, 32..=34),
        };
        if is_ps && l <= 4096 {
            v.push(read_vec(src, p + ls as u64, l as usize)?);
        }
        p += ls as u64 + l.max(1);
    }
    Ok(v)
}
