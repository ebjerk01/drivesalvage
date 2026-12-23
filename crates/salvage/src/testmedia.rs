// SPDX-License-Identifier: GPL-3.0-or-later
//! Generators for media test inputs: PCM WAV and AIFF, an MPEG transport
//! stream with a program map and PCRs, and ISO BMFF files with fake H.264 /
//! H.265 access units and fake AAC frames (valid containers and NAL / frame
//! headers, meaningless payload). Used by the tests; not production output.
//!
//! Provenance: original code written from the same public specifications as
//! the readers (Microsoft RIFF WAVE, Apple AIFF 1.3, ISO/IEC 13818-1 packets
//! and PSI sections, ISO/IEC 14496-12 boxes, 14496-15 `avcC` / `hvcC`, ITU-T
//! H.264 / H.265 NAL headers, ISO/IEC 14496-3 element ids).

use crate::bmff::boxes::{make_box, make_full};
use crate::testkit::Rng;

fn sample_value(i: usize, bits: u16) -> Vec<u8> {
    let v = ((i * 37) % 200 + 20) as u8;
    match bits {
        8 => vec![v],
        _ => {
            let mut x = vec![v; usize::from(bits / 8)];
            x[0] = v ^ 0x5A;
            x
        }
    }
}

/// A PCM WAV file of `frames` sample frames (non-zero ramp values).
pub fn wav_pcm(rate: u32, ch: u16, bits: u16, frames: usize) -> Vec<u8> {
    let ba = ch * bits / 8;
    let data_len = frames * usize::from(ba);
    let mut v = b"RIFF".to_vec();
    v.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&ch.to_le_bytes());
    v.extend_from_slice(&rate.to_le_bytes());
    v.extend_from_slice(&(rate * u32::from(ba)).to_le_bytes());
    v.extend_from_slice(&ba.to_le_bytes());
    v.extend_from_slice(&bits.to_le_bytes());
    v.extend_from_slice(b"data");
    v.extend_from_slice(&(data_len as u32).to_le_bytes());
    for i in 0..frames {
        for _ in 0..ch {
            v.extend(sample_value(i, bits));
        }
    }
    v
}

fn ext80(r: u32) -> [u8; 10] {
    let mut out = [0u8; 10];
    if r == 0 {
        return out;
    }
    let e = 31 - r.leading_zeros();
    let m = u64::from(r) << (63 - e);
    out[..2].copy_from_slice(&((16383 + e) as u16).to_be_bytes());
    out[2..].copy_from_slice(&m.to_be_bytes());
    out
}

/// A PCM AIFF file.
pub fn aiff_pcm(rate: u32, ch: u16, bits: u16, frames: usize) -> Vec<u8> {
    let data_len = frames * usize::from(ch) * usize::from(bits / 8);
    let mut comm = ch.to_be_bytes().to_vec();
    comm.extend_from_slice(&(frames as u32).to_be_bytes());
    comm.extend_from_slice(&bits.to_be_bytes());
    comm.extend_from_slice(&ext80(rate));
    let mut v = b"FORM".to_vec();
    v.extend_from_slice(&((4 + 26 + 16 + data_len) as u32).to_be_bytes());
    v.extend_from_slice(b"AIFFCOMM");
    v.extend_from_slice(&18u32.to_be_bytes());
    v.extend(comm);
    v.extend_from_slice(b"SSND");
    v.extend_from_slice(&((8 + data_len) as u32).to_be_bytes());
    v.extend_from_slice(&[0; 8]);
    for i in 0..frames {
        for _ in 0..ch {
            v.extend(sample_value(i, bits));
        }
    }
    v
}

fn ts_packet(pid: u16, pusi: bool, cc: u8, pcr: Option<u64>, payload: &[u8]) -> Vec<u8> {
    let mut p = vec![0x47, (u8::from(pusi) << 6) | (pid >> 8) as u8, pid as u8];
    let mut body = Vec::new();
    if let Some(pcr) = pcr {
        p.push(0x30 | cc);
        let base = pcr / 300;
        let ext = pcr % 300;
        body.push(7);
        body.push(0x10);
        body.extend_from_slice(&[
            (base >> 25) as u8,
            (base >> 17) as u8,
            (base >> 9) as u8,
            (base >> 1) as u8,
            ((base & 1) << 7) as u8 | 0x7E | (ext >> 8) as u8,
            ext as u8,
        ]);
    } else {
        p.push(0x10 | cc);
    }
    body.extend_from_slice(payload);
    body.resize(184, 0xFF);
    p.extend(body);
    p
}

/// A transport stream of `n` packets: PAT, PMT (H.264 on 0x101 carrying
/// the PCR, AAC on 0x102), then data; 1 ms of PCR per packet.
pub fn mpeg_ts(n: usize, m2ts: bool) -> Vec<u8> {
    let mut pat = vec![0u8, 0x00, 0xB0, 13, 0, 1, 0xC1, 0, 0, 0, 1, 0xE1, 0x00];
    pat.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    let mut pmt = vec![0u8, 0x02, 0xB0, 23, 0, 1, 0xC1, 0, 0, 0xE1, 0x01, 0xF0, 0];
    pmt.extend_from_slice(&[0x1B, 0xE1, 0x01, 0xF0, 0, 0x0F, 0xE1, 0x02, 0xF0, 0]);
    pmt.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
    let mut cc = std::collections::HashMap::<u16, u8>::new();
    let mut out = Vec::new();
    let mut vcount = 0;
    for k in 0..n {
        let (pid, pusi, payload): (u16, bool, Vec<u8>) = match k % 50 {
            0 => (0, true, pat.clone()),
            1 => (0x100, true, pmt.clone()),
            x if x % 2 == 0 => (0x101, x == 2, vec![(k % 251) as u8; 100]),
            x => {
                let mut v = vec![(k % 13) as u8; 100];
                if x == 3 {
                    // A PES header stating the length of 24 packets.
                    v[..6].copy_from_slice(&[0, 0, 1, 0xC0, 0x11, 0x3A]);
                }
                (0x102, x == 3, v)
            }
        };
        let c = cc.entry(pid).or_insert(0);
        let pcr = if pid == 0x101 {
            vcount += 1;
            (vcount % 10 == 1).then_some(k as u64 * 27_000)
        } else {
            None
        };
        if m2ts {
            out.extend_from_slice(&((k as u32 * 27_000) & 0x3FFF_FFFF).to_be_bytes());
        }
        out.extend(ts_packet(pid, pusi, *c, pcr, &payload));
        *c = (*c + 1) & 15;
    }
    out
}

/// How [`mp4_synth`] lays the file out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mp4Layout {
    /// `ftyp`, `mdat`, `moov` (camera style).
    MoovLast,
    /// `ftyp`, `moov`, `mdat`.
    Faststart,
    /// `ftyp`, `moov` (with `mvex`), then `moof` + `mdat` pairs of this many
    /// video frames.
    Fragmented(usize),
}

/// What [`mp4_synth`] makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mp4Spec {
    /// Video frames (25 per second).
    pub frames: usize,
    /// A keyframe every `gop` frames.
    pub gop: usize,
    /// Add a stereo AAC track (48 kHz).
    pub audio: bool,
    /// H.265 instead of H.264.
    pub hevc: bool,
    /// Layout.
    pub layout: Mp4Layout,
    /// Payload seed.
    pub seed: u64,
}

impl Mp4Spec {
    /// 100 frames, GOP 10, AAC, H.264, `moov` last.
    pub fn camera() -> Self {
        Mp4Spec {
            frames: 100,
            gop: 10,
            audio: true,
            hevc: false,
            layout: Mp4Layout::MoovLast,
            seed: 1,
        }
    }
}

const VTS: u32 = 2500;
const VDUR: u32 = 100;
const ATS: u32 = 48000;
const ADUR: u32 = 1024;

fn payload(g: &mut Rng, n: usize) -> Vec<u8> {
    (0..n)
        .map(|_| {
            let b = (g.next() >> 24) as u8;
            if b == 0x21 || b == 0 {
                0x5A
            } else {
                b
            }
        })
        .collect()
}

fn video_au(g: &mut Rng, idx: usize, gop: usize, hevc: bool) -> Vec<u8> {
    let key = idx.is_multiple_of(gop);
    let len = if key { 3000 } else { 600 } + (g.next() % 400) as usize;
    let mut v = Vec::new();
    let nal = |hdr: &[u8], len: usize, v: &mut Vec<u8>, g: &mut Rng| {
        v.extend_from_slice(&(len as u32).to_be_bytes());
        v.extend_from_slice(hdr);
        v.extend(payload(g, len - hdr.len()));
    };
    if hevc {
        if key {
            nal(&[19 << 1, 1, 0x80], len, &mut v, g);
        } else {
            nal(&[1 << 1, 1, 0x80], len, &mut v, g);
        }
    } else if key {
        nal(&[0x06, 0x05], 30, &mut v, g);
        nal(&[0x65, 0x88], len, &mut v, g);
    } else {
        nal(&[0x41, 0x9A], len, &mut v, g);
    }
    v
}

fn aac_frame(g: &mut Rng) -> Vec<u8> {
    let len = 200 + (g.next() % 200) as usize;
    let mut f = payload(g, len);
    f[0] = 0x21;
    f[len - 1] = 0x38;
    f
}

/// A track fragment: track id, (size, sync) per sample, data offset.
type Traf = (u32, Vec<(u32, bool)>, usize);

struct Samples {
    // (track 0 video / 1 audio, bytes, sync)
    list: Vec<(usize, Vec<u8>, bool)>,
}

fn samples(spec: &Mp4Spec) -> Samples {
    let mut g = Rng(spec.seed.max(1));
    let mut list = Vec::new();
    let mut at = 0u64;
    for i in 0..spec.frames {
        list.push((
            0,
            video_au(&mut g, i, spec.gop, spec.hevc),
            i.is_multiple_of(spec.gop),
        ));
        // After every fifth frame, audio up to the video time.
        if spec.audio && (i % 5 == 4 || i + 1 == spec.frames) {
            let vt = (i as u64 + 1) * u64::from(VDUR) * u64::from(ATS) / u64::from(VTS);
            while at < vt {
                list.push((1, aac_frame(&mut g), true));
                at += u64::from(ADUR);
            }
        }
    }
    Samples { list }
}

fn u32s(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_be_bytes()).collect()
}

fn stsd(hevc: bool, audio: bool) -> Vec<u8> {
    let mut e = vec![0u8; 6];
    e.extend_from_slice(&1u16.to_be_bytes());
    if audio {
        e.extend_from_slice(&[0; 8]);
        e.extend_from_slice(&2u16.to_be_bytes());
        e.extend_from_slice(&16u16.to_be_bytes());
        e.extend_from_slice(&[0; 4]);
        e.extend_from_slice(&(ATS << 16).to_be_bytes());
        e.extend(make_full(
            b"esds",
            0,
            0,
            &[3, 25, 0, 1, 0, 4, 17, 0x40, 0x15],
        ));
        let entry = make_box(b"mp4a", &e);
        let mut b = 1u32.to_be_bytes().to_vec();
        b.extend(entry);
        return make_full(b"stsd", 0, 0, &b);
    }
    e.extend_from_slice(&[0; 16]);
    e.extend_from_slice(&320u16.to_be_bytes());
    e.extend_from_slice(&240u16.to_be_bytes());
    e.extend(u32s(&[0x0048_0000, 0x0048_0000, 0]));
    e.extend_from_slice(&1u16.to_be_bytes());
    e.extend_from_slice(&[0; 32]);
    e.extend_from_slice(&0x18u16.to_be_bytes());
    e.extend_from_slice(&0xFFFFu16.to_be_bytes());
    let entry = if hevc {
        let mut c = vec![1u8];
        c.extend_from_slice(&[0; 20]);
        c.push(0x0F); // lengthSizeMinusOne = 3
        c.push(0);
        e.extend(make_box(b"hvcC", &c));
        make_box(b"hvc1", &e)
    } else {
        let sps = [0x67, 0x64, 0, 0x1F, 0xAC, 0xD9];
        let pps = [0x68, 0xEB, 0xE3, 0xCB];
        let mut c = vec![1, 0x64, 0, 0x1F, 0xFF, 0xE1, 0, sps.len() as u8];
        c.extend_from_slice(&sps);
        c.extend_from_slice(&[1, 0, pps.len() as u8]);
        c.extend_from_slice(&pps);
        e.extend(make_box(b"avcC", &c));
        make_box(b"avc1", &e)
    };
    let mut b = 1u32.to_be_bytes().to_vec();
    b.extend(entry);
    make_full(b"stsd", 0, 0, &b)
}

struct TrackTables {
    sizes: Vec<u32>,
    sync: Vec<u32>,
    chunks: Vec<(u64, u32)>,
}

fn trak(id: u32, audio: bool, hevc: bool, t: Option<&TrackTables>, count: u64) -> Vec<u8> {
    let (ts, dur) = if audio { (ATS, ADUR) } else { (VTS, VDUR) };
    let mut tk = u32s(&[0, 0, id, 0, 0, 0, 0]);
    tk.extend_from_slice(&[0; 4]);
    tk.extend_from_slice(&(if audio { 0x0100u16 } else { 0 }).to_be_bytes());
    tk.extend_from_slice(&[0, 0]);
    tk.extend(u32s(&[
        0x0001_0000,
        0,
        0,
        0,
        0x0001_0000,
        0,
        0,
        0,
        0x4000_0000,
    ]));
    tk.extend(u32s(&[
        if audio { 0 } else { 320 << 16 },
        if audio { 0 } else { 240 << 16 },
    ]));
    let mut b = make_full(b"tkhd", 0, 3, &tk);
    let mut md = u32s(&[0, 0, ts, count as u32 * dur]);
    md.extend_from_slice(&[0x55, 0xC4, 0, 0]);
    let mut mdia = make_full(b"mdhd", 0, 0, &md);
    let mut h = vec![0u8; 4];
    h.extend_from_slice(if audio { b"soun" } else { b"vide" });
    h.extend_from_slice(&[0; 13]);
    mdia.extend(make_full(b"hdlr", 0, 0, &h));
    let mut minf = if audio {
        make_full(b"smhd", 0, 0, &[0; 4])
    } else {
        make_full(b"vmhd", 0, 1, &[0; 8])
    };
    let dref = make_full(
        b"dref",
        0,
        0,
        &[&1u32.to_be_bytes()[..], &make_full(b"url ", 0, 1, &[])].concat(),
    );
    minf.extend(make_box(b"dinf", &dref));
    let mut st = stsd(hevc, audio);
    let n = t.map_or(0, |t| t.sizes.len() as u32);
    let stts = if n > 0 {
        u32s(&[1, n, dur])
    } else {
        u32s(&[0])
    };
    st.extend(make_full(b"stts", 0, 0, &stts));
    if let Some(t) = t {
        if !audio {
            let mut ss = u32s(&[t.sync.len() as u32]);
            ss.extend(u32s(&t.sync));
            st.extend(make_full(b"stss", 0, 0, &ss));
        }
        let mut sz = u32s(&[0, n]);
        sz.extend(u32s(&t.sizes));
        st.extend(make_full(b"stsz", 0, 0, &sz));
        let mut sc = u32s(&[t.chunks.len() as u32]);
        for (i, c) in t.chunks.iter().enumerate() {
            sc.extend(u32s(&[i as u32 + 1, c.1, 1]));
        }
        st.extend(make_full(b"stsc", 0, 0, &sc));
        let mut co = u32s(&[t.chunks.len() as u32]);
        for c in &t.chunks {
            co.extend(u32s(&[c.0 as u32]));
        }
        st.extend(make_full(b"stco", 0, 0, &co));
    } else {
        st.extend(make_full(b"stsz", 0, 0, &u32s(&[0, 0])));
        st.extend(make_full(b"stsc", 0, 0, &u32s(&[0])));
        st.extend(make_full(b"stco", 0, 0, &u32s(&[0])));
    }
    minf.extend(make_box(b"stbl", &st));
    mdia.extend(make_box(b"minf", &minf));
    b.extend(make_box(b"mdia", &mdia));
    make_box(b"trak", &b)
}

fn mvhd(dur_ms: u32, next: u32) -> Vec<u8> {
    let mut v = u32s(&[0, 0, 1000, dur_ms, 0x0001_0000]);
    v.extend_from_slice(&0x0100u16.to_be_bytes());
    v.extend_from_slice(&[0; 10]);
    v.extend(u32s(&[
        0x0001_0000,
        0,
        0,
        0,
        0x0001_0000,
        0,
        0,
        0,
        0x4000_0000,
    ]));
    v.extend_from_slice(&[0; 24]);
    v.extend(u32s(&[next]));
    make_full(b"mvhd", 0, 0, &v)
}

fn ftyp() -> Vec<u8> {
    make_box(b"ftyp", b"isom\0\0\x02\0isomiso2avc1mp41")
}

fn moov_for(spec: &Mp4Spec, s: &Samples, mdat_payload_at: u64) -> Vec<u8> {
    let mut tabs = [
        TrackTables {
            sizes: Vec::new(),
            sync: Vec::new(),
            chunks: Vec::new(),
        },
        TrackTables {
            sizes: Vec::new(),
            sync: Vec::new(),
            chunks: Vec::new(),
        },
    ];
    let mut off = mdat_payload_at;
    let mut prev: Option<usize> = None;
    for (t, b, sync) in &s.list {
        let tt = &mut tabs[*t];
        tt.sizes.push(b.len() as u32);
        if *sync {
            tt.sync.push(tt.sizes.len() as u32);
        }
        if prev == Some(*t) {
            if let Some(c) = tt.chunks.last_mut() {
                c.1 += 1;
            }
        } else {
            tt.chunks.push((off, 1));
        }
        prev = Some(*t);
        off += b.len() as u64;
    }
    let dur_ms = (spec.frames as u64 * 40) as u32;
    let mut body = mvhd(dur_ms, 3);
    body.extend(trak(
        1,
        false,
        spec.hevc,
        Some(&tabs[0]),
        tabs[0].sizes.len() as u64,
    ));
    if spec.audio {
        body.extend(trak(
            2,
            true,
            false,
            Some(&tabs[1]),
            tabs[1].sizes.len() as u64,
        ));
    }
    make_box(b"moov", &body)
}

/// A synthetic MP4 (see [`Mp4Spec`]).
pub fn mp4_synth(spec: &Mp4Spec) -> Vec<u8> {
    let s = samples(spec);
    let payload: Vec<u8> = s.list.iter().flat_map(|x| x.1.clone()).collect();
    let mut out = ftyp();
    match spec.layout {
        Mp4Layout::MoovLast => {
            let at = out.len() as u64 + 8;
            out.extend(make_box(b"mdat", &payload));
            out.extend(moov_for(spec, &s, at));
        }
        Mp4Layout::Faststart => {
            let probe = moov_for(spec, &s, 0);
            let at = out.len() as u64 + probe.len() as u64 + 8;
            out.extend(moov_for(spec, &s, at));
            out.extend(make_box(b"mdat", &payload));
        }
        Mp4Layout::Fragmented(per) => {
            let mut body = mvhd(0, 3);
            body.extend(trak(1, false, spec.hevc, None, 0));
            if spec.audio {
                body.extend(trak(2, true, false, None, 0));
            }
            let mut mvex = Vec::new();
            for (id, dur) in [(1u32, VDUR), (2, ADUR)] {
                if id == 2 && !spec.audio {
                    continue;
                }
                mvex.extend(make_full(
                    b"trex",
                    0,
                    0,
                    &u32s(&[id, 1, dur, 0, 0x0101_0000]),
                ));
            }
            body.extend(make_box(b"mvex", &mvex));
            out.extend(make_box(b"moov", &body));
            // Fragments: `per` video frames and their audio.
            let mut i = 0;
            let mut seq = 1u32;
            let mut dts = [0u64; 2];
            while i < s.list.len() {
                let mut j = i;
                let mut vf = 0;
                while j < s.list.len() && (s.list[j].0 == 1 || vf < per) {
                    if s.list[j].0 == 0 {
                        vf += 1;
                    }
                    j += 1;
                }
                let part = &s.list[i..j];
                // One traf per track, video data then audio data.
                let mut data: Vec<u8> = Vec::new();
                let mut trafs: Vec<Traf> = Vec::new();
                for t in 0..2usize {
                    let items: Vec<&(usize, Vec<u8>, bool)> =
                        part.iter().filter(|x| x.0 == t).collect();
                    if items.is_empty() {
                        continue;
                    }
                    let at = data.len();
                    for x in &items {
                        data.extend_from_slice(&x.1);
                    }
                    trafs.push((
                        t as u32 + 1,
                        items.iter().map(|x| (x.1.len() as u32, x.2)).collect(),
                        at,
                    ));
                }
                let build = |base: i64| -> Vec<u8> {
                    let mut mb = make_full(b"mfhd", 0, 0, &seq.to_be_bytes());
                    for (id, items, at) in &trafs {
                        let mut tb = make_full(b"tfhd", 0, 0x2_0000, &id.to_be_bytes());
                        tb.extend(make_full(
                            b"tfdt",
                            1,
                            0,
                            &dts[*id as usize - 1].to_be_bytes(),
                        ));
                        let mut tr = u32s(&[items.len() as u32, (base + *at as i64) as u32]);
                        for (sz, sync) in items {
                            tr.extend(u32s(&[*sz, if *sync { 0x0200_0000 } else { 0x0101_0000 }]));
                        }
                        tb.extend(make_full(b"trun", 0, 0x601, &tr));
                        mb.extend(make_box(b"traf", &tb));
                    }
                    make_box(b"moof", &mb)
                };
                let probe = build(0);
                let moof = build(probe.len() as i64 + 8);
                out.extend(moof);
                out.extend(make_box(b"mdat", &data));
                for (id, items, _) in &trafs {
                    let d = if *id == 1 { VDUR } else { ADUR };
                    dts[*id as usize - 1] += items.len() as u64 * u64::from(d);
                }
                seq += 1;
                i = j;
            }
        }
    }
    out
}

/// Offsets of the video samples of a [`mp4_synth`] file with `moov` last
/// (`(offset, size)`), for punching holes in tests.
pub fn mp4_video_offsets(spec: &Mp4Spec) -> Vec<(u64, u64)> {
    let s = samples(spec);
    let mut off = ftyp().len() as u64 + 8;
    let mut v = Vec::new();
    for (t, b, _) in &s.list {
        if *t == 0 {
            v.push((off, b.len() as u64));
        }
        off += b.len() as u64;
    }
    v
}
