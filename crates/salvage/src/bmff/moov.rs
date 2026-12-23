// SPDX-License-Identifier: GPL-3.0-or-later
//! The movie box: tracks, codec configuration and the sample tables expanded
//! into one entry per sample.
//!
//! Provenance: box layouts from ISO/IEC 14496-12 (8.2.2 `mvhd`, 8.3.2
//! `tkhd`, 8.4.2 `mdhd`, 8.4.3 `hdlr`, 8.5.2 `stsd` and the visual / audio
//! sample entries of 12.1.3 and 12.2.3, 8.6.1.2 `stts`, 8.6.1.3 `ctts`, 8.6.2
//! `stss`, 8.7.3 `stsz` / `stz2`, 8.7.4 `stsc`, 8.7.5 `stco` / `co64`, 8.6.6
//! `elst`, 8.8.3 `trex`); `avcC` and `hvcC` from ISO/IEC 14496-15 (5.3.3.1
//! and 8.3.3.1); QuickTime sound sample description versions 1 and 2 from
//! Apple's QuickTime File Format Specification. No demuxer source was read.

use super::boxes::{atoms, child, Atom, Be};

/// Most samples expanded per file (bounded memory: 32 bytes each).
pub(crate) const MAX_SAMPLES: usize = 8_000_000;

/// Codec family, as far as the repair needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Codec {
    /// H.264 with `len` byte NAL length prefixes.
    Avc { len: u8 },
    /// H.265 with `len` byte NAL length prefixes.
    Hevc { len: u8 },
    /// MPEG-4 AAC (raw access units).
    Aac,
    /// Uncompressed audio, `frame` bytes per sample frame (0: unknown).
    Pcm { frame: u32 },
    /// Anything else.
    Other,
}

/// One sample (or, for uncompressed audio, a run of `n` equal samples).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sample {
    /// File offset.
    pub off: u64,
    /// Decode time (media timescale).
    pub dts: u64,
    /// Bytes (all `n` samples).
    pub size: u32,
    /// Duration of one sample.
    pub dur: u32,
    /// Composition offset.
    pub cto: i32,
    /// Samples in this entry (1 except for grouped uncompressed audio).
    pub n: u32,
    /// Sample description index (1-based).
    pub sdi: u16,
    /// Sync sample.
    pub sync: bool,
}

/// `trex` defaults.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Trex {
    pub sdi: u32,
    pub dur: u32,
    pub size: u32,
    pub flags: u32,
}

/// A track: what is copied into a rebuilt file, and its samples.
#[derive(Debug, Clone, Default)]
pub(crate) struct Track {
    pub id: u32,
    pub handler: [u8; 4],
    pub timescale: u32,
    pub language: u16,
    pub fourcc: [u8; 4],
    pub codec: Option<Codec>,
    pub width: u32,
    pub height: u32,
    pub channels: u16,
    pub sample_rate: u32,
    /// `tkhd` (whole box).
    pub tkhd: Vec<u8>,
    /// `hdlr` of `mdia` (whole box).
    pub hdlr: Vec<u8>,
    /// Boxes of `minf` other than `stbl`.
    pub minf_other: Vec<Vec<u8>>,
    /// `stsd` (whole box).
    pub stsd: Vec<u8>,
    /// Boxes of `trak` other than `tkhd`, `edts` and `mdia`.
    pub trak_other: Vec<Vec<u8>>,
    /// `media_time` of the first non-empty edit.
    pub media_time: i64,
    /// Duration of a leading empty edit (movie timescale).
    pub empty_edit: u64,
    pub trex: Option<Trex>,
    /// Parameter sets from `avcC` / `hvcC` (for comparison with the stream).
    pub param_sets: Vec<Vec<u8>>,
    pub samples: Vec<Sample>,
    /// Why the sample table could not be used.
    pub problem: Option<String>,
    /// Samples per chunk, most common value, and the share of chunks that
    /// have it (rebuild hints).
    pub chunk_mode: (u32, f64),
}

impl Track {
    pub fn is_video(&self) -> bool {
        &self.handler == b"vide"
    }
    pub fn is_audio(&self) -> bool {
        &self.handler == b"soun"
    }
    pub fn kind(&self) -> String {
        match &self.handler {
            b"vide" => "video".into(),
            b"soun" => "audio".into(),
            h => format!("other ({})", String::from_utf8_lossy(h).trim()),
        }
    }
    pub fn codec_name(&self) -> String {
        String::from_utf8_lossy(&self.fourcc).trim().to_string()
    }
}

/// The movie.
#[derive(Debug, Clone, Default)]
pub(crate) struct Movie {
    pub timescale: u32,
    pub duration: u64,
    /// `mvhd` (whole box).
    pub mvhd: Vec<u8>,
    pub tracks: Vec<Track>,
    /// Other `moov` children kept (`udta`, `meta`, ...).
    pub other: Vec<Vec<u8>>,
    /// `mvex` present: the file is fragmented.
    pub fragmented: bool,
    pub notes: Vec<String>,
}

fn full_header(b: &[u8]) -> Option<(u8, u32, Be<'_>)> {
    let mut r = Be::new(b);
    let v = r.u8()?;
    let f = r.u24()?;
    Some((v, f, r))
}

/// `damaged(off, len)`: whether bytes of the `moov` buffer were not rescued.
pub(crate) fn parse_moov(moov_body: &[u8], damaged: &dyn Fn(usize, usize) -> bool) -> Movie {
    let mut m = Movie {
        timescale: 1000,
        ..Movie::default()
    };
    let base = moov_body.as_ptr() as usize;
    let hurt = |a: &Atom<'_>| damaged(a.full.as_ptr() as usize - base, a.full.len());
    for a in atoms(moov_body) {
        match &a.typ {
            b"mvhd" => {
                if hurt(&a) {
                    m.notes.push("the movie header (mvhd) is damaged".into());
                    continue;
                }
                m.mvhd = a.full.to_vec();
                if let Some((v, _, mut r)) = full_header(a.body) {
                    let (ts, d) = if v == 1 {
                        r.skip(16);
                        (r.u32(), r.u64())
                    } else {
                        r.skip(8);
                        (r.u32(), r.u32().map(u64::from))
                    };
                    if let Some(ts) = ts.filter(|&t| t > 0) {
                        m.timescale = ts;
                    }
                    m.duration = d.unwrap_or(0);
                }
            }
            b"trak" => {
                let t = parse_trak(a.body, &|o, l| {
                    damaged(a.body.as_ptr() as usize - base + o, l)
                });
                m.tracks.push(t);
            }
            b"mvex" => {
                m.fragmented = true;
                for x in atoms(a.body) {
                    if &x.typ == b"trex" {
                        if let Some((_, _, mut r)) = full_header(x.body) {
                            let id = r.u32().unwrap_or(0);
                            let tx = Trex {
                                sdi: r.u32().unwrap_or(1),
                                dur: r.u32().unwrap_or(0),
                                size: r.u32().unwrap_or(0),
                                flags: r.u32().unwrap_or(0),
                            };
                            if let Some(t) = m.tracks.iter_mut().find(|t| t.id == id) {
                                t.trex = Some(tx);
                            } else {
                                // trak after mvex: remember for later.
                                m.tracks.push(Track {
                                    id,
                                    trex: Some(tx),
                                    problem: Some("__trex_only".into()),
                                    ..Track::default()
                                });
                            }
                        }
                    }
                }
            }
            _ => {
                if !hurt(&a) {
                    m.other.push(a.full.to_vec());
                }
            }
        }
    }
    // Fold trex-only placeholders into their tracks.
    let placeholders: Vec<Track> = m
        .tracks
        .iter()
        .filter(|t| t.problem.as_deref() == Some("__trex_only"))
        .cloned()
        .collect();
    m.tracks
        .retain(|t| t.problem.as_deref() != Some("__trex_only"));
    for p in placeholders {
        if let Some(t) = m.tracks.iter_mut().find(|t| t.id == p.id) {
            t.trex = p.trex;
        }
    }
    // Bound the total sample count.
    let mut total = 0usize;
    for t in &mut m.tracks {
        total += t.samples.len();
        if total > MAX_SAMPLES {
            t.samples = Vec::new();
            t.problem = Some(format!(
                "more than {MAX_SAMPLES} samples in the file; this track is not mapped"
            ));
        }
    }
    m
}

fn parse_trak(b: &[u8], damaged: &dyn Fn(usize, usize) -> bool) -> Track {
    let base = b.as_ptr() as usize;
    let hurt = |a: &Atom<'_>| damaged(a.full.as_ptr() as usize - base, a.full.len());
    let mut t = Track {
        timescale: 1,
        ..Track::default()
    };
    let mut stbl: Option<Atom<'_>> = None;
    for a in atoms(b) {
        match &a.typ {
            b"tkhd" => {
                if hurt(&a) {
                    t.problem = Some("its track header is damaged".into());
                }
                t.tkhd = a.full.to_vec();
                if let Some((v, _, mut r)) = full_header(a.body) {
                    r.skip(if v == 1 { 16 } else { 8 });
                    t.id = r.u32().unwrap_or(0);
                    let tail = a.body.len().saturating_sub(8);
                    let mut q = Be::at(a.body, tail);
                    t.width = q.u32().unwrap_or(0) >> 16;
                    t.height = q.u32().unwrap_or(0) >> 16;
                }
            }
            b"edts" => {
                if let Some(e) = child(a.body, b"elst") {
                    if let Some((v, _, mut r)) = full_header(e.body) {
                        let n = r.u32().unwrap_or(0).min(1000);
                        for _ in 0..n {
                            let (d, mt) = if v == 1 {
                                (r.u64(), r.u64().map(|x| x as i64))
                            } else {
                                (r.u32().map(u64::from), r.u32().map(|x| i64::from(x as i32)))
                            };
                            r.skip(4);
                            let (Some(d), Some(mt)) = (d, mt) else { break };
                            if mt == -1 {
                                t.empty_edit += d;
                            } else {
                                t.media_time = mt;
                                break;
                            }
                        }
                    }
                }
            }
            b"mdia" => {
                for x in atoms(a.body) {
                    match &x.typ {
                        b"mdhd" => {
                            if let Some((v, _, mut r)) = full_header(x.body) {
                                r.skip(if v == 1 { 16 } else { 8 });
                                t.timescale = r.u32().unwrap_or(1).max(1);
                                r.skip(if v == 1 { 8 } else { 4 });
                                t.language = r.u16().unwrap_or(0x55C4);
                            }
                        }
                        b"hdlr" => {
                            t.hdlr = x.full.to_vec();
                            if let Some((_, _, mut r)) = full_header(x.body) {
                                r.skip(4);
                                if let Some(h) = r.take(4) {
                                    t.handler.copy_from_slice(h);
                                }
                            }
                        }
                        b"minf" => {
                            for y in atoms(x.body) {
                                if &y.typ == b"stbl" {
                                    if hurt(&y) {
                                        t.problem =
                                            Some("its sample table (stbl) is damaged".into());
                                    }
                                    stbl = Some(y);
                                } else {
                                    t.minf_other.push(y.full.to_vec());
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {
                if !hurt(&a) {
                    t.trak_other.push(a.full.to_vec());
                }
            }
        }
    }
    let Some(stbl) = stbl else {
        t.problem.get_or_insert_with(|| "no sample table".into());
        return t;
    };
    if let Some(sd) = child(stbl.body, b"stsd") {
        t.stsd = sd.full.to_vec();
        parse_stsd(&mut t, sd.body);
    } else {
        t.problem
            .get_or_insert_with(|| "no sample description".into());
    }
    if t.problem.is_none() {
        match expand(&t, stbl.body) {
            Ok((s, mode)) => {
                t.samples = s;
                t.chunk_mode = mode;
            }
            Err(e) => t.problem = Some(e),
        }
    }
    t
}

fn parse_stsd(t: &mut Track, body: &[u8]) {
    let Some((_, _, mut r)) = full_header(body) else {
        return;
    };
    let n = r.u32().unwrap_or(0);
    if n == 0 {
        return;
    }
    let entries = atoms(r.rest());
    let Some(e) = entries.first() else { return };
    t.fourcc = e.typ;
    match &e.typ {
        b"avc1" | b"avc3" | b"hvc1" | b"hev1" | b"dvh1" | b"dvhe" | b"mp4v" | b"jpeg" | b"mjpa"
        | b"ap4h" | b"apch" | b"apcn" | b"apcs" | b"apco" | b"av01" | b"vp09" => {
            // VisualSampleEntry: 6 reserved, 2 data ref, 16 pre-defined,
            // width, height, ... 78 bytes before the child boxes.
            let mut q = Be::at(e.body, 24);
            let w = u32::from(q.u16().unwrap_or(0));
            let h = u32::from(q.u16().unwrap_or(0));
            if t.width == 0 {
                t.width = w;
            }
            if t.height == 0 {
                t.height = h;
            }
            let kids = e.body.get(78..).unwrap_or(&[]);
            if let Some(c) = child(kids, b"avcC") {
                let len = c.body.get(4).map_or(4, |b| (b & 3) + 1);
                t.codec = Some(Codec::Avc { len });
                t.param_sets = avcc_sets(c.body);
            } else if let Some(c) = child(kids, b"hvcC") {
                let len = c.body.get(21).map_or(4, |b| (b & 3) + 1);
                t.codec = Some(Codec::Hevc { len });
                t.param_sets = hvcc_sets(c.body);
            } else {
                t.codec = Some(Codec::Other);
            }
        }
        b"mp4a" | b"lpcm" | b"sowt" | b"twos" | b"in24" | b"in32" | b"fl32" | b"fl64" | b"raw "
        | b"ipcm" | b"fpcm" | b"ulaw" | b"alaw" | b"ac-3" | b"ec-3" | b"Opus" | b"fLaC"
        | b".mp3" => {
            // AudioSampleEntry: 6 reserved, 2 data ref, version (QuickTime),
            // 6 more, channels, sample size, 4, rate 16.16.
            let mut q = Be::at(e.body, 8);
            let ver = q.u16().unwrap_or(0);
            q.skip(6);
            let ch = q.u16().unwrap_or(0);
            let bits = q.u16().unwrap_or(0);
            q.skip(4);
            let rate = q.u32().unwrap_or(0) >> 16;
            t.channels = ch;
            t.sample_rate = rate;
            let mut frame = u32::from(ch) * u32::from(bits).div_ceil(8);
            if ver == 1 {
                // samples per packet, bytes per packet, bytes per frame, bytes per sample
                let mut v1 = Be::at(e.body, 28);
                v1.skip(8);
                if let Some(bpf) = v1.u32() {
                    if bpf > 0 {
                        frame = bpf;
                    }
                }
            } else if ver == 2 {
                let mut v2 = Be::at(e.body, 28);
                v2.skip(4);
                let r = v2.u64().map(f64::from_bits).unwrap_or(0.0);
                let ch2 = v2.u32().unwrap_or(0);
                v2.skip(4);
                let bits2 = v2.u32().unwrap_or(0);
                v2.skip(4);
                let bpf = v2.u32().unwrap_or(0);
                if r.is_finite() && r > 0.0 && r < 1e7 {
                    t.sample_rate = r as u32;
                }
                t.channels = ch2.min(u32::from(u16::MAX)) as u16;
                frame = if bpf > 0 {
                    bpf
                } else {
                    ch2 * bits2.div_ceil(8)
                };
            }
            t.codec = Some(match &e.typ {
                b"mp4a" => Codec::Aac,
                b"lpcm" | b"sowt" | b"twos" | b"in24" | b"in32" | b"fl32" | b"fl64" | b"raw "
                | b"ipcm" | b"fpcm" | b"ulaw" | b"alaw" => Codec::Pcm { frame },
                _ => Codec::Other,
            });
        }
        _ => t.codec = Some(Codec::Other),
    }
}

fn avcc_sets(b: &[u8]) -> Vec<Vec<u8>> {
    let mut v = Vec::new();
    let mut r = Be::at(b, 5);
    let Some(nsps) = r.u8() else { return v };
    for _ in 0..(nsps & 0x1F) {
        let Some(l) = r.u16() else { return v };
        let Some(s) = r.take(usize::from(l)) else {
            return v;
        };
        v.push(s.to_vec());
    }
    let Some(npps) = r.u8() else { return v };
    for _ in 0..npps {
        let Some(l) = r.u16() else { return v };
        let Some(s) = r.take(usize::from(l)) else {
            return v;
        };
        v.push(s.to_vec());
    }
    v
}

fn hvcc_sets(b: &[u8]) -> Vec<Vec<u8>> {
    let mut v = Vec::new();
    let mut r = Be::at(b, 22);
    let Some(na) = r.u8() else { return v };
    for _ in 0..na {
        r.skip(1);
        let Some(n) = r.u16() else { return v };
        for _ in 0..n {
            let Some(l) = r.u16() else { return v };
            let Some(s) = r.take(usize::from(l)) else {
                return v;
            };
            v.push(s.to_vec());
        }
    }
    v
}

/// Expand the sample table. Returns the samples and the most common
/// samples-per-chunk value.
fn expand(t: &Track, stbl: &[u8]) -> Result<(Vec<Sample>, (u32, f64)), String> {
    // Sizes.
    let (const_size, count, sizes): (u32, u64, Option<&[u8]>) =
        if let Some(a) = child(stbl, b"stsz") {
            let (_, _, mut r) = full_header(a.body).ok_or("stsz is too short")?;
            let cs = r.u32().ok_or("stsz is too short")?;
            let n = u64::from(r.u32().ok_or("stsz is too short")?);
            if cs == 0 && (r.rest().len() as u64) < n * 4 {
                return Err("stsz is shorter than its sample count".into());
            }
            (cs, n, (cs == 0).then(|| r.rest()))
        } else if let Some(a) = child(stbl, b"stz2") {
            // Normalise stz2 into 32-bit sizes below.
            let (_, _, mut r) = full_header(a.body).ok_or("stz2 is too short")?;
            r.skip(3);
            let fs = r.u8().ok_or("stz2 is too short")?;
            let n = u64::from(r.u32().ok_or("stz2 is too short")?);
            if !matches!(fs, 4 | 8 | 16) || (r.rest().len() as u64) * 8 < n * u64::from(fs) {
                return Err("stz2 is invalid".into());
            }
            return expand_with_sizes(stbl, &stz2_sizes(r.rest(), fs, n));
        } else {
            return Err("no sample size table (stsz)".into());
        };
    if count == 0 {
        return Ok((Vec::new(), (0, 0.0)));
    }
    if let Some(raw) = sizes {
        let n = usize::try_from(count).unwrap_or(usize::MAX);
        if n > MAX_SAMPLES {
            return Err(format!("{count} samples (more than {MAX_SAMPLES})"));
        }
        let v: Vec<u32> = raw
            .as_chunks::<4>()
            .0
            .iter()
            .take(n)
            .map(|c| u32::from_be_bytes(*c))
            .collect();
        return expand_with_sizes(stbl, &v);
    }
    // Constant size: group per chunk when the count is large.
    expand_const(t, stbl, const_size, count)
}

fn stz2_sizes(b: &[u8], fs: u8, n: u64) -> Vec<u32> {
    let n = usize::try_from(n).unwrap_or(0).min(MAX_SAMPLES);
    let mut v = Vec::with_capacity(n);
    for i in 0..n {
        v.push(match fs {
            4 => {
                let byte = b.get(i / 2).copied().unwrap_or(0);
                u32::from(if i % 2 == 0 { byte >> 4 } else { byte & 15 })
            }
            8 => u32::from(b.get(i).copied().unwrap_or(0)),
            _ => u32::from(u16::from_be_bytes([
                b.get(2 * i).copied().unwrap_or(0),
                b.get(2 * i + 1).copied().unwrap_or(0),
            ])),
        });
    }
    v
}

struct Tables<'a> {
    stts: Vec<(u32, u32)>,
    ctts: Vec<(u32, i32)>,
    stss: Option<&'a [u8]>,
    stsc: Vec<(u32, u32, u32)>,
    chunks: Vec<u64>,
}

fn tables(stbl: &[u8]) -> Result<Tables<'_>, String> {
    let mut stts = Vec::new();
    if let Some(a) = child(stbl, b"stts") {
        let (_, _, mut r) = full_header(a.body).ok_or("stts is too short")?;
        let n = r.u32().unwrap_or(0);
        for _ in 0..n.min(MAX_SAMPLES as u32) {
            let (Some(c), Some(d)) = (r.u32(), r.u32()) else {
                break;
            };
            stts.push((c, d));
        }
    }
    let mut ctts = Vec::new();
    if let Some(a) = child(stbl, b"ctts") {
        let (_, _, mut r) = full_header(a.body).ok_or("ctts is too short")?;
        let n = r.u32().unwrap_or(0);
        for _ in 0..n.min(MAX_SAMPLES as u32) {
            let (Some(c), Some(o)) = (r.u32(), r.u32()) else {
                break;
            };
            ctts.push((c, o as i32));
        }
    }
    let stss = child(stbl, b"stss").and_then(|a| full_header(a.body).map(|(_, _, r)| r.rest()));
    let mut stsc = Vec::new();
    if let Some(a) = child(stbl, b"stsc") {
        let (_, _, mut r) = full_header(a.body).ok_or("stsc is too short")?;
        let n = r.u32().unwrap_or(0);
        for _ in 0..n.min(MAX_SAMPLES as u32) {
            let (Some(f), Some(s), Some(d)) = (r.u32(), r.u32(), r.u32()) else {
                break;
            };
            stsc.push((f, s, d));
        }
    } else {
        return Err("no sample-to-chunk table (stsc)".into());
    }
    let mut chunks = Vec::new();
    if let Some(a) = child(stbl, b"stco") {
        let (_, _, mut r) = full_header(a.body).ok_or("stco is too short")?;
        let n = r.u32().unwrap_or(0);
        for _ in 0..n.min(MAX_SAMPLES as u32) {
            let Some(o) = r.u32() else { break };
            chunks.push(u64::from(o));
        }
    } else if let Some(a) = child(stbl, b"co64") {
        let (_, _, mut r) = full_header(a.body).ok_or("co64 is too short")?;
        let n = r.u32().unwrap_or(0);
        for _ in 0..n.min(MAX_SAMPLES as u32) {
            let Some(o) = r.u64() else { break };
            chunks.push(o);
        }
    } else {
        return Err("no chunk offset table (stco/co64)".into());
    }
    Ok(Tables {
        stts,
        ctts,
        stss,
        stsc,
        chunks,
    })
}

/// Samples per chunk for every chunk (1-based stsc runs).
fn per_chunk(stsc: &[(u32, u32, u32)], nchunks: usize) -> Vec<(u32, u16)> {
    let mut v = Vec::with_capacity(nchunks);
    for (i, &(first, spc, sdi)) in stsc.iter().enumerate() {
        let start = (first.max(1) - 1) as usize;
        let end = stsc
            .get(i + 1)
            .map_or(nchunks, |n| (n.0.max(1) - 1) as usize)
            .min(nchunks);
        if start < v.len() || start > nchunks {
            continue;
        }
        while v.len() < start {
            v.push((0, 1));
        }
        while v.len() < end {
            v.push((spc, sdi.min(u32::from(u16::MAX)) as u16));
        }
    }
    v
}

fn mode_of(v: &[(u32, u16)]) -> (u32, f64) {
    let mut c: Vec<u32> = v.iter().map(|x| x.0).filter(|&x| x > 0).collect();
    c.sort_unstable();
    let mut best = (0u32, 0usize);
    let mut i = 0;
    while i < c.len() {
        let j = c[i..].iter().take_while(|&&x| x == c[i]).count();
        if j > best.1 {
            best = (c[i], j);
        }
        i += j;
    }
    (best.0, best.1 as f64 / c.len().max(1) as f64)
}

fn expand_with_sizes(stbl: &[u8], sizes: &[u32]) -> Result<(Vec<Sample>, (u32, f64)), String> {
    let tb = tables(stbl)?;
    let n = sizes.len();
    let mut out: Vec<Sample> = Vec::with_capacity(n);
    let pc = per_chunk(&tb.stsc, tb.chunks.len());
    let mut i = 0usize;
    'chunks: for (ci, &(spc, sdi)) in pc.iter().enumerate() {
        let mut off = tb.chunks[ci];
        for _ in 0..spc {
            if i >= n {
                break 'chunks;
            }
            out.push(Sample {
                off,
                dts: 0,
                size: sizes[i],
                dur: 0,
                cto: 0,
                n: 1,
                sdi,
                sync: tb.stss.is_none(),
            });
            off = off.saturating_add(u64::from(sizes[i]));
            i += 1;
        }
    }
    // Fewer chunk slots than samples: the tables disagree; keep what maps.
    timing(&mut out, &tb);
    Ok((out, mode_of(&pc)))
}

fn timing(out: &mut [Sample], tb: &Tables<'_>) {
    let mut dts = 0u64;
    let mut it = tb
        .stts
        .iter()
        .flat_map(|&(c, d)| std::iter::repeat_n(d, c as usize));
    let mut last = 0u32;
    for s in out.iter_mut() {
        let d = it.next().unwrap_or(last);
        last = d;
        s.dts = dts;
        s.dur = d;
        dts = dts.saturating_add(u64::from(d) * u64::from(s.n));
    }
    let mut ct = tb
        .ctts
        .iter()
        .flat_map(|&(c, o)| std::iter::repeat_n(o, c as usize));
    if !tb.ctts.is_empty() {
        for s in out.iter_mut() {
            s.cto = ct.next().unwrap_or(0);
        }
    }
    if let Some(ss) = tb.stss {
        let mut r = Be::new(ss);
        let n = r.u32().unwrap_or(0);
        for _ in 0..n {
            let Some(k) = r.u32() else { break };
            if let Some(s) = (k as usize).checked_sub(1).and_then(|k| out.get_mut(k)) {
                s.sync = true;
            }
        }
    }
}

fn expand_const(
    t: &Track,
    stbl: &[u8],
    size: u32,
    count: u64,
) -> Result<(Vec<Sample>, (u32, f64)), String> {
    let tb = tables(stbl)?;
    let pc = per_chunk(&tb.stsc, tb.chunks.len());
    let uniform = tb.stts.len() <= 1 && tb.ctts.is_empty() && tb.stss.is_none();
    let group = uniform && (count > 100_000 || matches!(t.codec, Some(Codec::Pcm { .. })));
    if !group {
        let n = usize::try_from(count).unwrap_or(usize::MAX);
        if n > MAX_SAMPLES {
            return Err(format!("{count} samples (more than {MAX_SAMPLES})"));
        }
        return expand_with_sizes(stbl, &vec![size; n]);
    }
    let dur = tb.stts.first().map_or(1, |x| x.1);
    let mut out = Vec::new();
    let mut left = count;
    let mut dts = 0u64;
    for (ci, &(spc, sdi)) in pc.iter().enumerate() {
        if left == 0 || out.len() >= MAX_SAMPLES {
            break;
        }
        let n = u64::from(spc).min(left);
        if n == 0 {
            continue;
        }
        let bytes = n.saturating_mul(u64::from(size));
        if bytes > u64::from(u32::MAX) {
            return Err("a chunk of uncompressed audio is larger than 4 GiB".into());
        }
        out.push(Sample {
            off: tb.chunks[ci],
            dts,
            size: bytes as u32,
            dur,
            cto: 0,
            n: n as u32,
            sdi,
            sync: true,
        });
        dts += n * u64::from(dur);
        left -= n;
    }
    Ok((out, mode_of(&pc)))
}

/// The `ftyp` major brand, and whether the file is QuickTime.
pub(crate) fn brand(ftyp_body: &[u8]) -> (String, bool) {
    let b = ftyp_body.get(..4).unwrap_or(b"????");
    let qt = b == b"qt  ";
    (String::from_utf8_lossy(b).trim().to_string(), qt)
}
