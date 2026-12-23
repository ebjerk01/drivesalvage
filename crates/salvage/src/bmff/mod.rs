// SPDX-License-Identifier: GPL-3.0-or-later
//! ISO base media files and QuickTime movies (`.mp4 .mov .m4v .m4a .3gp`):
//! which samples survive, which keyframes, the playable time ranges, and a
//! repaired copy that players open.
//!
//! Three ways to the samples:
//! - **sample map**: the `moov` is intact; every sample of its tables is
//!   checked against the holes (and, for H.264 / H.265, its NAL length chain);
//! - **fragments**: a fragmented file (`moof` + `mdat`), every fragment whose
//!   header survives;
//! - **rebuild**: the `moov` is missing (recording cut off) or damaged; the
//!   `mdat` is scanned for samples with the help of a healthy reference
//!   recording from the same camera ([`scan`]).
//!
//! The repaired copy keeps the decodable samples (video from an intact sync
//! sample until the next damaged one; audio and other samples when intact),
//! with new sample tables ([`build`]).
//!
//! Provenance: ISO/IEC 14496-12 and 14496-15, Apple's QuickTime File Format
//! Specification, ITU-T H.264 / H.265 NAL syntax and ISO/IEC 14496-3 (as the
//! submodules cite). Original code; no demuxer or repair tool source (untrunc,
//! FFmpeg, GPAC, Bento4, mp4v2, VLC) was read. FFmpeg and MP4Box were used only
//! as black-box oracles on the outputs.

pub(crate) mod boxes;
pub(crate) mod build;
pub(crate) mod frag;
pub(crate) mod moov;
pub(crate) mod nal;
pub(crate) mod poc;
pub(crate) mod scan;

use std::collections::HashMap;
use std::io;
use std::sync::atomic::AtomicBool;

use serde::Serialize;

use self::boxes::{walk, TopBox};
use self::build::{build, count_of, OutTrack};
use self::moov::{parse_moov, Codec, Movie, Sample, Track};
use crate::source::{read_vec, ReadAt, Window};
use crate::{Details, Holes, MediaOutcome, Usable};

/// Largest `moov` read (bytes).
const MAX_MOOV: u64 = 512 << 20;
/// Most time ranges listed per track.
const MAX_RANGES: usize = 256;

/// A time range in seconds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct TimeRange {
    /// Start.
    pub start_s: f64,
    /// End.
    pub end_s: f64,
}

/// One track.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TrackReport {
    /// Track id.
    pub id: u32,
    /// `video`, `audio` or `other (handler)`.
    pub kind: String,
    /// Sample entry type (`avc1`, `hvc1`, `mp4a`, ...).
    pub codec: String,
    /// Picture size.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    /// Picture size.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Audio channels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channels: Option<u16>,
    /// Audio sampling rate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<u32>,
    /// Samples (frames) known.
    pub samples: u64,
    /// Samples whose bytes are all rescued (and well formed).
    pub intact: u64,
    /// Samples that decode (video: from an intact keyframe on).
    pub playable: u64,
    /// Sync samples (keyframes).
    pub keyframes: u64,
    /// Sync samples intact.
    pub keyframes_intact: u64,
    /// Track duration (seconds).
    pub duration_s: f64,
    /// Playable ranges (seconds, on the track's own time line).
    pub playable_ranges: Vec<TimeRange>,
    /// Why the track could not be mapped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

/// One track of the repaired copy.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RecoveredTrack {
    /// Track id.
    pub id: u32,
    /// `video`, `audio`, ...
    pub kind: String,
    /// Samples (frames) written.
    pub frames: u64,
    /// First presentation time (seconds).
    pub first_s: f64,
    /// End of the last sample (seconds).
    pub last_s: f64,
}

/// What the repaired copy holds.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Recovered {
    /// Movie duration (seconds).
    pub duration_s: f64,
    /// Per track.
    pub tracks: Vec<RecoveredTrack>,
}

/// ISO BMFF / QuickTime findings.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Mp4Info {
    /// `ftyp` major brand (empty without one).
    pub brand: String,
    /// QuickTime movie (brand `qt  `).
    pub quicktime: bool,
    /// Top-level boxes (at most 64 listed).
    pub boxes: Vec<TopBox>,
    /// Top-level boxes in all.
    pub box_count: u64,
    /// Bytes skipped while resynchronising the box walk.
    pub skipped_bytes: u64,
    /// `intact`, `damaged`, `truncated` or `missing`.
    pub moov: &'static str,
    /// Movie fragments present.
    pub fragmented: bool,
    /// Fragments found / with every sample intact.
    pub fragments: u64,
    /// Fragments whose samples are all intact.
    pub fragments_complete: u64,
    /// `sample_map`, `fragments`, `rebuilt_from_mdat` or `none`.
    pub method: &'static str,
    /// A reference file was used for the track layout.
    pub reference_used: bool,
    /// Tracks.
    pub tracks: Vec<TrackReport>,
    /// The repaired copy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovered: Option<Recovered>,
    /// Rebuild: `mdat` bytes that matched no track.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unclassified_bytes: Option<u64>,
}

/// Whether a file starts like an ISO BMFF / QuickTime file.
pub fn sniff(head: &[u8]) -> bool {
    head.len() >= 8
        && boxes::plausible_type(&head[4..8])
        && matches!(
            &head[4..8],
            b"ftyp" | b"moov" | b"mdat" | b"wide" | b"free" | b"skip" | b"styp" | b"pnot"
        )
}

struct Ctx<'a> {
    src: &'a dyn ReadAt,
    holes: &'a Holes,
    w: Window<'a>,
}

impl Ctx<'_> {
    /// Whether a sample is intact: inside the file, rescued, and (for
    /// H.264 / H.265) a well-formed NAL chain.
    fn intact(&mut self, codec: Option<Codec>, s: &Sample) -> io::Result<bool> {
        let len = self.src.size();
        let end = s.off.saturating_add(u64::from(s.size));
        if s.size == 0 || end > len || self.holes.overlaps(s.off as usize, end as usize) {
            return Ok(false);
        }
        Ok(match codec {
            Some(c @ (Codec::Avc { .. } | Codec::Hevc { .. })) => {
                nal::sample_ok(&mut self.w, c, s.off, u64::from(s.size))?.is_some()
            }
            _ => true,
        })
    }
}

/// Decodable samples: video from an intact sync sample until the next
/// damaged one; anything else when intact.
fn decodable(video: bool, samples: &[Sample], intact: &[bool]) -> Vec<bool> {
    let mut ok = false;
    samples
        .iter()
        .zip(intact)
        .map(|(s, &i)| {
            if !video {
                return i;
            }
            ok = i && (s.sync || ok);
            ok
        })
        .collect()
}

fn read_box(src: &dyn ReadAt, b: &TopBox) -> io::Result<Option<Vec<u8>>> {
    let len = src.size();
    if b.truncated || b.size > MAX_MOOV || b.offset + b.size > len {
        return Ok(None);
    }
    Ok(Some(read_vec(src, b.offset, b.size as usize)?))
}

/// The movie of a file (the first complete `moov`), and its `ftyp` box.
fn movie_of(
    src: &dyn ReadAt,
    holes: &Holes,
    top: &[TopBox],
) -> io::Result<(Option<Movie>, &'static str, Vec<u8>)> {
    let mut ftyp = Vec::new();
    if let Some(f) = top.iter().find(|b| b.is(b"ftyp") && !b.damaged) {
        if f.size <= 4096 {
            ftyp = read_box(src, f)?.unwrap_or_default();
        }
    }
    let moovs: Vec<&TopBox> = top.iter().filter(|b| b.is(b"moov")).collect();
    let Some(mb) = moovs.iter().find(|b| !b.truncated).or(moovs.first()) else {
        return Ok((None, "missing", ftyp));
    };
    if mb.truncated {
        return Ok((None, "truncated", ftyp));
    }
    let Some(bytes) = read_box(src, mb)? else {
        return Ok((None, "truncated", ftyp));
    };
    let body_at = mb.header as usize;
    let file_at = mb.offset as usize + body_at;
    let body = &bytes[body_at.min(bytes.len())..];
    let m = parse_moov(body, &|o, l| holes.overlaps(file_at + o, file_at + o + l));
    Ok((Some(m), if mb.damaged { "damaged" } else { "intact" }, ftyp))
}

/// What one track ended up with.
struct Mapped {
    samples: Vec<Sample>,
    intact: Vec<bool>,
    ok: Vec<bool>,
}

fn secs(v: u64, ts: u32) -> f64 {
    (v as f64 / f64::from(ts.max(1)) * 1000.0).round() / 1000.0
}

fn report(t: &Track, m: &Mapped) -> TrackReport {
    let ts = t.timescale;
    let mut ranges: Vec<TimeRange> = Vec::new();
    let mut cur: Option<(u64, u64)> = None;
    for (s, &ok) in m.samples.iter().zip(&m.ok) {
        let e = s.dts + u64::from(s.dur) * u64::from(s.n);
        if ok {
            cur = match cur {
                Some((a, b)) if s.dts <= b + u64::from(s.dur) => Some((a, e.max(b))),
                Some((a, b)) => {
                    ranges.push(TimeRange {
                        start_s: secs(a, ts),
                        end_s: secs(b, ts),
                    });
                    Some((s.dts, e))
                }
                None => Some((s.dts, e)),
            };
        } else if let Some((a, b)) = cur.take() {
            ranges.push(TimeRange {
                start_s: secs(a, ts),
                end_s: secs(b, ts),
            });
        }
    }
    if let Some((a, b)) = cur {
        ranges.push(TimeRange {
            start_s: secs(a, ts),
            end_s: secs(b, ts),
        });
    }
    ranges.truncate(MAX_RANGES);
    let count = |f: &dyn Fn(usize, &Sample) -> bool| -> u64 {
        m.samples
            .iter()
            .enumerate()
            .filter(|(i, s)| f(*i, s))
            .map(|(_, s)| u64::from(s.n))
            .sum()
    };
    let dur = m
        .samples
        .last()
        .map_or(0, |s| s.dts + u64::from(s.dur) * u64::from(s.n));
    TrackReport {
        id: t.id,
        kind: t.kind(),
        codec: t.codec_name(),
        width: (t.is_video() && t.width > 0).then_some(t.width),
        height: (t.is_video() && t.height > 0).then_some(t.height),
        channels: (t.is_audio() && t.channels > 0).then_some(t.channels),
        sample_rate: (t.is_audio() && t.sample_rate > 0).then_some(t.sample_rate),
        samples: count_of(&m.samples),
        intact: count(&|i, _| m.intact[i]),
        playable: count(&|i, _| m.ok[i]),
        keyframes: count(&|_, s| s.sync),
        keyframes_intact: count(&|i, s| s.sync && m.intact[i]),
        duration_s: secs(dur, ts),
        playable_ranges: ranges,
        problem: t.problem.clone(),
    }
}

fn map_track(cx: &mut Ctx<'_>, t: &Track, samples: Vec<Sample>) -> io::Result<Mapped> {
    let mut intact = Vec::with_capacity(samples.len());
    for s in &samples {
        intact.push(cx.intact(t.codec, s)?);
    }
    let ok = decodable(t.is_video(), &samples, &intact);
    Ok(Mapped {
        samples,
        intact,
        ok,
    })
}

/// The reference's movie and its `ftyp`.
fn reference_movie(r: &dyn ReadAt) -> io::Result<Result<(Movie, Vec<u8>), String>> {
    let none = Holes::none();
    let (top, _) = walk(r, &none)?;
    let (m, state, ftyp) = movie_of(r, &none, &top)?;
    Ok(match m {
        Some(m) if m.tracks.iter().any(|t| !t.stsd.is_empty()) => Ok((m, ftyp)),
        _ => Err(format!(
            "the reference file has no usable moov box ({state}); use a complete recording"
        )),
    })
}

/// Analyse (and with `want_output`, repair) an ISO BMFF / QuickTime file.
pub(crate) fn repair(
    src: &dyn ReadAt,
    holes: &Holes,
    reference: Option<&dyn ReadAt>,
    want_output: bool,
    cancel: Option<&AtomicBool>,
) -> io::Result<MediaOutcome> {
    let mut notes: Vec<String> = Vec::new();
    let (top, skipped) = walk(src, holes)?;
    let (own, moov_state, own_ftyp) = movie_of(src, holes, &top)?;
    let (brand, qt) = if own_ftyp.len() >= 12 {
        moov::brand(&own_ftyp[8..])
    } else {
        (String::new(), top.iter().any(|b| b.is(b"wide")))
    };
    let moofs: Vec<&TopBox> = top.iter().filter(|b| b.is(b"moof")).collect();
    let fragmented = !moofs.is_empty() || own.as_ref().is_some_and(|m| m.fragmented);
    let mut info = Mp4Info {
        brand,
        quicktime: qt,
        boxes: top.iter().take(64).cloned().collect(),
        box_count: top.len() as u64,
        skipped_bytes: skipped,
        moov: moov_state,
        fragmented,
        fragments: moofs.len() as u64,
        fragments_complete: 0,
        method: "none",
        reference_used: false,
        tracks: Vec::new(),
        recovered: None,
        unclassified_bytes: None,
    };
    if let Some(m) = &own {
        notes.extend(m.notes.iter().cloned());
    }
    let own_usable = own.as_ref().is_some_and(|m| {
        m.tracks.iter().any(|t| {
            t.problem.is_none() && !t.stsd.is_empty() && (m.fragmented || !t.samples.is_empty())
        })
    });
    // The template: own moov when usable, else the reference.
    let mut refmov: Option<(Movie, Vec<u8>)> = None;
    if let Some(r) = reference {
        match reference_movie(r)? {
            Ok(x) => refmov = Some(x),
            Err(e) => notes.push(e),
        }
    }
    let mut cx = Ctx {
        src,
        holes,
        w: Window::new(src, 4 << 20),
    };
    let mut mapped: Vec<(Track, Mapped)> = Vec::new();
    let mut ftyp = own_ftyp.clone();
    let mut template: Option<Movie> = None;
    if fragmented && !moofs.is_empty() {
        let tpl = if own_usable || own.as_ref().is_some_and(|m| m.fragmented) {
            own.clone()
        } else {
            info.reference_used = refmov.is_some();
            refmov.as_ref().map(|x| x.0.clone())
        };
        if let Some(tpl) = tpl {
            info.method = "fragments";
            let trex: HashMap<u32, moov::Trex> = tpl
                .tracks
                .iter()
                .filter_map(|t| t.trex.map(|x| (t.id, x)))
                .collect();
            let mut per: HashMap<u32, Vec<Sample>> = HashMap::new();
            let mut next_dts: HashMap<u32, u64> = HashMap::new();
            let mut complete = 0u64;
            for mf in &moofs {
                if mf.damaged || mf.truncated {
                    continue;
                }
                let Some(b) = read_box(src, mf)? else {
                    continue;
                };
                let body = &b[(mf.header as usize).min(b.len())..];
                let Some(v) =
                    frag::parse_moof(body, mf.offset, &|id| trex.get(&id).copied(), &mut next_dts)
                else {
                    continue;
                };
                let mut all = true;
                for (id, s) in v {
                    let codec = tpl.tracks.iter().find(|t| t.id == id).and_then(|t| t.codec);
                    all &= cx.intact(codec, &s)?;
                    per.entry(id).or_default().push(s);
                }
                if all {
                    complete += 1;
                }
            }
            info.fragments_complete = complete;
            for t in &tpl.tracks {
                let mut s = t.samples.clone();
                s.extend(per.remove(&t.id).unwrap_or_default());
                s.sort_by_key(|x| x.dts);
                let m = map_track(&mut cx, t, s)?;
                mapped.push((t.clone(), m));
            }
            if !own_usable {
                if let Some((_, f)) = &refmov {
                    if ftyp.is_empty() {
                        ftyp = f.clone();
                    }
                }
            }
            template = Some(tpl);
        }
    } else if own_usable {
        info.method = "sample_map";
        let m = own.clone().unwrap_or_default();
        for t in &m.tracks {
            let mp = map_track(&mut cx, t, t.samples.clone())?;
            mapped.push((t.clone(), mp));
        }
        template = Some(m);
    }
    let mdat = top
        .iter()
        .filter(|b| b.is(b"mdat"))
        .max_by_key(|b| b.size.min(src.size() - b.offset.min(src.size())));
    if info.method == "none" {
        match (&refmov, mdat) {
            (Some((rm, rf)), Some(md)) => {
                info.method = "rebuilt_from_mdat";
                info.reference_used = true;
                let r = reference.unwrap_or(src);
                let (vm, am, rate) = scan::learn(r, rm)?;
                if vm.is_none() && am.is_none() {
                    notes.push(
                        "the reference has no H.264, H.265, AAC or PCM track to look for".into(),
                    );
                }
                let start = md.body_start();
                let end = md.end(src.size());
                let ref_sets = vm
                    .as_ref()
                    .map_or(Vec::new(), |v| rm.tracks[v.track].param_sets.clone());
                let sc = scan::scan(
                    src,
                    holes,
                    start,
                    end,
                    vm.as_ref(),
                    am.as_ref(),
                    rate,
                    &ref_sets,
                    cancel,
                )?;
                info.unclassified_bytes = Some(sc.unclassified);
                if sc.audio_chunks_dropped > 0 {
                    notes.push(format!(
                        "{} audio chunk(s) could not be split into frames and were left out",
                        sc.audio_chunks_dropped
                    ));
                }
                if sc.cut_at_end {
                    notes.push(
                        "the recording ends inside a sample; the incomplete sample was left out"
                            .into(),
                    );
                }
                if let Some(v) = &vm {
                    let t = &rm.tracks[v.track];
                    if !sc.stream_param_sets.is_empty()
                        && !t.param_sets.is_empty()
                        && !sc
                            .stream_param_sets
                            .iter()
                            .all(|p| t.param_sets.contains(p))
                    {
                        notes.push("the parameter sets (SPS/PPS) in the stream differ from the reference's; the reference may be from other camera settings".into());
                    }
                    let mut t = t.clone();
                    if let Some(d) = sc.video_delay {
                        // Present the first picture at the start.
                        t.media_time = d as i64;
                    } else if t.samples.iter().any(|s| s.cto != 0) {
                        notes.push("the reference uses B-frames and the picture order of this stream could not be read (H.265, or an unusual H.264 stream); the rebuilt video has no composition offsets, so players show pictures with decode-order time stamps".into());
                    }
                    let (s, flags): (Vec<Sample>, Vec<bool>) = sc.video.iter().copied().unzip();
                    let ok = decodable(true, &s, &flags);
                    mapped.push((
                        t,
                        Mapped {
                            samples: s,
                            intact: flags,
                            ok,
                        },
                    ));
                }
                if let Some(a) = &am {
                    let t = &rm.tracks[a.track];
                    let n = sc.audio.len();
                    mapped.push((
                        t.clone(),
                        Mapped {
                            samples: sc.audio,
                            intact: vec![true; n],
                            ok: vec![true; n],
                        },
                    ));
                }
                let mut tpl = rm.clone();
                tpl.tracks.clear();
                template = Some(tpl);
                if ftyp.is_empty() {
                    ftyp = rf.clone();
                }
            }
            (None, Some(_)) => {
                notes.push(match moov_state {
                    "missing" | "truncated" => "the moov box (the index) is missing: the recording was cut off. Give a healthy recording from the same camera and settings with --reference to rebuild it".into(),
                    _ => "the moov box is too damaged to use. Give a healthy recording from the same camera and settings with --reference to rebuild it".into(),
                });
            }
            (_, None) => notes.push("no media data (mdat) box found".into()),
        }
    }
    // Reports.
    for (t, m) in &mapped {
        info.tracks.push(report(t, m));
    }
    let damaged_any = mapped.iter().any(|(_, m)| m.intact.iter().any(|&b| !b))
        || !holes.is_empty()
        || info.method != "sample_map"
        || mapped.iter().any(|(t, _)| t.problem.is_some());
    // Primary track: video, else audio, else the first.
    let primary = mapped
        .iter()
        .position(|(t, _)| t.is_video())
        .or_else(|| mapped.iter().position(|(t, _)| t.is_audio()))
        .or(if mapped.is_empty() { None } else { Some(0) });
    let mut o = MediaOutcome::new(Details::None);
    let mut usable_line = String::new();
    if let Some(pi) = primary {
        let (t, m) = &mapped[pi];
        // ok per sample, with estimated lost frames for time gaps.
        let mut okv: Vec<bool> = Vec::new();
        let mut prev_end: Option<u64> = None;
        for (s, &k) in m.samples.iter().zip(&m.ok) {
            if let Some(pe) = prev_end {
                if s.dts > pe && s.dur > 0 {
                    let gap = ((s.dts - pe) / u64::from(s.dur)).min(1_000_000) as usize;
                    okv.extend(std::iter::repeat_n(false, gap));
                }
            }
            okv.extend(std::iter::repeat_n(k, s.n.min(1_000_000) as usize));
            prev_end = Some(s.dts + u64::from(s.dur) * u64::from(s.n));
            if okv.len() > 50_000_000 {
                break;
            }
        }
        let before = okv.iter().take_while(|&&b| b).count() as u64;
        let unit = if t.is_video() {
            "video_frames"
        } else if t.is_audio() {
            "audio_frames"
        } else {
            "samples"
        };
        let u = Usable::new(unit, okv.len() as u64, before, &okv);
        let per = m.samples.first().map_or(0, |s| s.dur);
        o.seconds = Some(secs(before * u64::from(per), t.timescale));
        usable_line = format!(
            "{} of {} {} playable ({}%)",
            u.decoded,
            u.total,
            if t.is_video() {
                "video frames"
            } else {
                "samples"
            },
            u.percent
        );
        o.usable = Some(u);
        if t.is_video() {
            o.width = (t.width > 0).then_some(t.width);
            o.height = (t.height > 0).then_some(t.height);
        }
    }
    // The repaired copy.
    if want_output && damaged_any {
        if let Some(tpl) = &template {
            let outs: Vec<OutTrack<'_>> = mapped
                .iter()
                .filter(|(t, _)| !t.stsd.is_empty())
                .map(|(t, m)| OutTrack {
                    t,
                    samples: m
                        .samples
                        .iter()
                        .zip(&m.ok)
                        .filter(|(_, &k)| k)
                        .map(|(s, _)| *s)
                        .collect(),
                })
                .filter(|o| !o.samples.is_empty())
                .collect();
            if !outs.is_empty() {
                let ftyp = if ftyp.is_empty() {
                    default_ftyp(qt)
                } else {
                    ftyp.clone()
                };
                let (plan, built) = build(&ftyp, tpl, &outs);
                let rec = Recovered {
                    duration_s: (built.seconds * 1000.0).round() / 1000.0,
                    tracks: built
                        .tracks
                        .iter()
                        .map(|&(id, n, a, b)| RecoveredTrack {
                            id,
                            kind: outs
                                .iter()
                                .find(|o| o.t.id == id)
                                .map_or(String::new(), |o| o.t.kind()),
                            frames: n,
                            first_s: (a * 1000.0).round() / 1000.0,
                            last_s: (b * 1000.0).round() / 1000.0,
                        })
                        .collect(),
                };
                let what = rec
                    .tracks
                    .iter()
                    .map(|t| format!("{} {} frames", t.frames, t.kind))
                    .collect::<Vec<_>>()
                    .join(", ");
                o.plan = Some((
                    plan,
                    format!(
                        "{}: {what}, {:.1} s, with new sample tables{}",
                        match info.method {
                            "rebuilt_from_mdat" => "moov rebuilt from the mdat with the reference",
                            "fragments" => "fragments joined into one movie",
                            _ => "decodable samples kept",
                        },
                        rec.duration_s,
                        if info.method == "sample_map" {
                            " (gaps keep their time)"
                        } else {
                            ""
                        }
                    ),
                ));
                info.recovered = Some(rec);
            }
        }
    }
    let kind = if qt { "QuickTime movie" } else { "MP4" };
    let tracks_line = info
        .tracks
        .iter()
        .map(|t| format!("{} {} {}/{}", t.kind, t.codec, t.playable, t.samples))
        .collect::<Vec<_>>()
        .join(", ");
    o.summary = match info.method {
        "none" => format!("{kind}: moov {}; nothing could be mapped", info.moov),
        m => format!(
            "{kind} ({}): moov {}, {}; {}{}",
            m.replace('_', " "),
            info.moov,
            if usable_line.is_empty() {
                "no samples".into()
            } else {
                usable_line
            },
            tracks_line,
            info.recovered.as_ref().map_or(String::new(), |r| format!(
                "; repaired copy {:.1} s",
                r.duration_s
            ))
        ),
    };
    o.notes = notes;
    o.details = Details::Mp4(info);
    Ok(o)
}

fn default_ftyp(qt: bool) -> Vec<u8> {
    let body: &[u8] = if qt {
        b"qt  \0\0\x02\0qt  "
    } else {
        b"isom\0\0\x02\0isomiso2avc1mp41"
    };
    boxes::make_box(b"ftyp", body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::Rng;
    use crate::testmedia::{mp4_synth, mp4_video_offsets, Mp4Layout, Mp4Spec};
    use crate::Span;

    fn run(d: &[u8], holes: &[Span], reference: Option<&[u8]>) -> (MediaOutcome, Option<Vec<u8>>) {
        let h = Holes::new(holes, d.len());
        let r = reference.map(|r| r.to_vec());
        let o = repair(
            &d.to_vec(),
            &h,
            r.as_ref().map(|x| x as &dyn ReadAt),
            true,
            None,
        )
        .unwrap();
        let out = o.plan.as_ref().map(|p| p.0.to_vec(&d.to_vec()).unwrap());
        (o, out)
    }

    fn info(o: &MediaOutcome) -> &Mp4Info {
        match &o.details {
            Details::Mp4(i) => i,
            _ => panic!("not mp4: {}", o.summary),
        }
    }

    fn video(o: &MediaOutcome) -> &TrackReport {
        info(o)
            .tracks
            .iter()
            .find(|t| t.kind == "video")
            .expect("video track")
    }

    #[test]
    fn intact_file_maps_every_sample() {
        for layout in [Mp4Layout::MoovLast, Mp4Layout::Faststart] {
            let mut spec = Mp4Spec::camera();
            spec.layout = layout;
            let f = mp4_synth(&spec);
            let (o, out) = run(&f, &[], None);
            assert_eq!(info(&o).method, "sample_map", "{}", o.summary);
            assert!(out.is_none());
            let v = video(&o);
            assert_eq!((v.samples, v.playable, v.keyframes), (100, 100, 10));
            assert_eq!(v.playable_ranges.len(), 1);
            assert!((v.duration_s - 4.0).abs() < 1e-9);
            let a = info(&o).tracks.iter().find(|t| t.kind == "audio").unwrap();
            assert_eq!(a.samples, a.playable);
        }
    }

    #[test]
    fn a_hole_drops_frames_until_the_next_keyframe() {
        let spec = Mp4Spec::camera();
        let f = mp4_synth(&spec);
        let v = mp4_video_offsets(&spec);
        let (a, n) = v[23];
        let mut d = f.clone();
        d[a as usize + 10..(a + n) as usize].fill(0);
        let holes = [Span::new(a + 10, a + n)];
        let (o, out) = run(&d, &holes, None);
        let t = video(&o);
        assert_eq!((t.intact, t.playable), (99, 93), "{}", o.summary);
        assert_eq!(t.playable_ranges.len(), 2);
        assert_eq!(t.playable_ranges[0].end_s, 0.92);
        assert_eq!(t.playable_ranges[1].start_s, 1.2);
        let out = out.expect("a repaired copy");
        let (o2, _) = run(&out, &[], None);
        let t2 = video(&o2);
        assert_eq!((t2.samples, t2.playable), (93, 93), "{}", o2.summary);
        // The gap keeps its time: the copy is as long as the original.
        assert!((t2.duration_s - 4.0).abs() < 1e-9, "{}", t2.duration_s);
        // Unmapped zeros are found by the NAL check too.
        let mut z = f.clone();
        z[a as usize..(a + n) as usize].fill(0);
        let (o3, _) = run(&z, &[], None);
        assert_eq!(video(&o3).playable, 93);
    }

    #[test]
    fn cut_faststart_file_keeps_the_head() {
        let mut spec = Mp4Spec::camera();
        spec.layout = Mp4Layout::Faststart;
        let f = mp4_synth(&spec);
        let cut = &f[..f.len() / 2];
        let (o, out) = run(cut, &[], None);
        let t = video(&o);
        assert!(t.playable > 30 && t.playable < 70, "{}", o.summary);
        let (o2, _) = run(&out.unwrap(), &[], None);
        assert_eq!(video(&o2).playable, t.playable);
    }

    #[test]
    fn lost_moov_is_rebuilt_from_the_mdat() {
        for hevc in [false, true] {
            let mut rs = Mp4Spec::camera();
            rs.hevc = hevc;
            let reference = mp4_synth(&rs);
            let mut spec = rs;
            spec.seed = 99;
            spec.frames = 80;
            let f = mp4_synth(&spec);
            let cut = &f[..f.len() * 3 / 5];
            let (o, _) = run(cut, &[], None);
            assert_eq!(info(&o).method, "none");
            assert!(o.notes.iter().any(|n| n.contains("--reference")));
            let (o, out) = run(cut, &[], Some(&reference));
            let i = info(&o);
            assert_eq!(i.method, "rebuilt_from_mdat", "{}", o.summary);
            let t = video(&o);
            // Every complete frame in the cut part is found.
            let offs = mp4_video_offsets(&spec);
            let complete = offs
                .iter()
                .filter(|(a, n)| a + n <= cut.len() as u64)
                .count() as u64;
            assert!(
                t.samples + 1 >= complete && t.samples <= complete,
                "{} vs {complete}",
                t.samples
            );
            assert_eq!(t.playable, t.samples);
            let a = i.tracks.iter().find(|t| t.kind == "audio").unwrap();
            assert!(
                a.samples > t.samples,
                "audio {} video {}",
                a.samples,
                t.samples
            );
            assert!(
                i.unclassified_bytes.unwrap() < 5000,
                "{:?}",
                i.unclassified_bytes
            );
            let out = out.unwrap();
            let (o2, _) = run(&out, &[], None);
            let t2 = video(&o2);
            assert_eq!(t2.samples, t.samples);
            assert_eq!(t2.playable, t2.samples);
        }
    }

    #[test]
    fn rebuild_survives_a_hole() {
        let reference = mp4_synth(&Mp4Spec::camera());
        let mut spec = Mp4Spec::camera();
        spec.seed = 5;
        let f = mp4_synth(&spec);
        let cut = &f[..f.len() * 9 / 10];
        let v = mp4_video_offsets(&spec);
        let (a, _) = v[33];
        let mut d = cut.to_vec();
        d[a as usize..a as usize + 5000].fill(0);
        let (o, out) = run(&d, &[Span::new(a, a + 5000)], Some(&reference));
        let t = video(&o);
        assert!(t.playable >= 70, "{}", o.summary);
        assert!(t.playable_ranges.len() >= 2);
        // Frames after the hole start at the next keyframe, at about the
        // right time.
        let r2 = t.playable_ranges[1];
        assert!(r2.start_s >= 1.3 && r2.start_s <= 1.8, "{r2:?}");
        assert!(out.is_some());
    }

    #[test]
    fn fragments_are_joined() {
        let mut spec = Mp4Spec::camera();
        spec.layout = Mp4Layout::Fragmented(10);
        let f = mp4_synth(&spec);
        let (o, out) = run(&f, &[], None);
        let i = info(&o);
        assert_eq!(i.method, "fragments", "{}", o.summary);
        assert_eq!((i.fragments, i.fragments_complete), (10, 10));
        assert_eq!(video(&o).playable, 100);
        // A fragmented file is always written out as a plain one.
        let out = out.unwrap();
        let (o2, _) = run(&out, &[], None);
        assert_eq!(info(&o2).method, "sample_map");
        assert_eq!(video(&o2).playable, 100);
        // Cut in the middle of fragment 7.
        let cut = &f[..f.len() * 65 / 100];
        let (o3, out3) = run(cut, &[], None);
        let v = video(&o3).playable;
        assert!((60..=70).contains(&v), "{}", o3.summary);
        assert!(out3.is_some());
        // moov lost: the reference supplies the tracks.
        let rf = f.clone();
        let mut d = f.clone();
        let moof = d.windows(4).position(|w| w == b"moof").unwrap() - 4;
        d[..moof].fill(0);
        let (o4, _) = run(&d, &[Span::new(0, moof as u64)], Some(&rf));
        assert!(info(&o4).reference_used, "{}", o4.summary);
        assert_eq!(video(&o4).playable, 100);
    }

    #[test]
    fn fuzz_never_panics() {
        let mut spec = Mp4Spec::camera();
        spec.frames = 12;
        spec.gop = 4;
        let reference = mp4_synth(&spec);
        let mut g = Rng(21);
        for layout in [
            Mp4Layout::MoovLast,
            Mp4Layout::Faststart,
            Mp4Layout::Fragmented(4),
        ] {
            spec.layout = layout;
            let seed = mp4_synth(&spec);
            for n in (0..seed.len()).step_by(97) {
                let _ = run(&seed[..n], &[], Some(&reference));
            }
            for _ in 0..150 {
                let mut d = seed.clone();
                for _ in 0..6 {
                    let i = (g.next() as usize) % d.len();
                    d[i] ^= 1 << (g.next() % 8);
                }
                let a = (g.next() as usize) % d.len();
                let r = if g.next().is_multiple_of(2) {
                    Some(&reference[..])
                } else {
                    None
                };
                let _ = run(&d, &[Span::new(a as u64, a as u64 + 700)], r);
            }
        }
        // Random bytes as a reference and as a file.
        let junk: Vec<u8> = (0..20_000).map(|_| (g.next() >> 30) as u8).collect();
        let _ = run(&junk, &[], Some(&junk));
    }
}
