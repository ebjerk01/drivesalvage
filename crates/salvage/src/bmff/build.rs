// SPDX-License-Identifier: GPL-3.0-or-later
//! Write a new, unfragmented MP4 / QuickTime file from kept samples:
//! `ftyp`, a rebuilt `moov` with fresh sample tables, and one `mdat` holding
//! the sample bytes copied from the input.
//!
//! Gaps left by dropped samples keep the timeline: the duration of the sample
//! before a gap is stretched over it, and a gap at the start becomes an empty
//! edit, so audio and video stay in sync.
//!
//! Provenance: box layouts from ISO/IEC 14496-12 (4.2 box header, 8.2.2
//! `mvhd`, 8.3.2 `tkhd`, 8.4.2 `mdhd`, 8.6.1.2 `stts`, 8.6.1.3 `ctts`
//! versions 0 and 1, 8.6.2 `stss`, 8.6.5/8.6.6 `edts`/`elst` with
//! `media_time == -1` for an empty edit, 8.7.3 `stsz`, 8.7.4 `stsc`, 8.7.5
//! `stco`/`co64`) and the matching QuickTime atoms. Original code.

use super::boxes::{make_box, make_full, Be};
use super::moov::{Movie, Sample, Track};
use crate::source::Plan;

/// A track to write: its template and the kept samples (decode times on the
/// original timeline, sorted).
pub(crate) struct OutTrack<'a> {
    pub t: &'a Track,
    pub samples: Vec<Sample>,
}

/// What was written.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Built {
    /// Movie duration in seconds.
    pub seconds: f64,
    /// Per track: id, samples written, first and last presentation second.
    pub tracks: Vec<(u32, u64, f64, f64)>,
}

fn rle<T: PartialEq + Copy>(v: impl Iterator<Item = (u32, T)>) -> Vec<(u32, T)> {
    let mut out: Vec<(u32, T)> = Vec::new();
    for (n, x) in v {
        if n == 0 {
            continue;
        }
        match out.last_mut() {
            Some(l) if l.1 == x => l.0 += n,
            _ => out.push((n, x)),
        }
    }
    out
}

/// Tables of one track; chunk offsets relative to the `mdat` payload.
struct Tab {
    stts: Vec<(u32, u32)>,
    ctts: Vec<(u32, i32)>,
    stss: Option<Vec<u32>>,
    sizes: Vec<u32>,
    const_size: Option<u32>,
    stsc: Vec<(u32, u32, u32)>,
    chunks: Vec<u64>,
    media_dur: u64,
    lead: u64,
}

fn scale(v: u64, from: u32, to: u32) -> u64 {
    ((u128::from(v) * u128::from(to)) / u128::from(from.max(1))) as u64
}

fn tables(ot: &OutTrack<'_>, chunk_of: &[(usize, u64)]) -> Tab {
    let s = &ot.samples;
    // Durations: stretch over the gap to the next kept sample.
    let mut durs: Vec<(u32, u32)> = Vec::with_capacity(s.len() + 1);
    for (i, x) in s.iter().enumerate() {
        let own = u64::from(x.dur) * u64::from(x.n);
        let span = s
            .get(i + 1)
            .map(|y| y.dts.saturating_sub(x.dts))
            .filter(|&d| d >= own)
            .unwrap_or(own);
        if x.n > 1 {
            durs.push((x.n - 1, x.dur));
        }
        let last = span - u64::from(x.dur) * u64::from(x.n - 1);
        durs.push((1, last.min(u64::from(u32::MAX)) as u32));
    }
    let media_dur: u64 = durs.iter().map(|&(n, d)| u64::from(n) * u64::from(d)).sum();
    let stts = rle(durs.into_iter());
    let ctts = if s.iter().any(|x| x.cto != 0) {
        rle(s.iter().map(|x| (x.n, x.cto)))
    } else {
        Vec::new()
    };
    let mut stss = None;
    if s.iter().any(|x| !x.sync) {
        let mut v = Vec::new();
        let mut k = 1u32;
        for x in s {
            if x.sync {
                v.push(k);
            }
            k += x.n;
        }
        stss = Some(v);
    }
    // Sizes: grouped entries hold `n` equal samples.
    let grouped = s.iter().any(|x| x.n > 1);
    let (sizes, const_size) = if grouped {
        let per = s.first().map_or(0, |x| x.size / x.n.max(1));
        (Vec::new(), Some(per))
    } else {
        let v: Vec<u32> = s.iter().map(|x| x.size).collect();
        let c = v.first().copied().filter(|&f| v.iter().all(|&y| y == f));
        (if c.is_some() { Vec::new() } else { v }, c)
    };
    // Chunks: runs of consecutive output samples of this track.
    let mut chunks = Vec::new();
    let mut per: Vec<(u32, u32)> = Vec::new();
    let mut prev: Option<usize> = None;
    for (i, &(pos, off)) in chunk_of.iter().enumerate() {
        let x = &s[i];
        let cont = prev.is_some_and(|p| p + 1 == pos)
            && per.last().is_some_and(|l| l.1 == u32::from(x.sdi.max(1)));
        if cont {
            if let Some(l) = per.last_mut() {
                l.0 += x.n;
            }
        } else {
            chunks.push(off);
            per.push((x.n, u32::from(x.sdi.max(1))));
        }
        prev = Some(pos);
    }
    let mut stsc: Vec<(u32, u32, u32)> = Vec::new();
    for (ci, &(n, sdi)) in per.iter().enumerate() {
        if stsc.last().is_some_and(|l| l.1 == n && l.2 == sdi) {
            continue;
        }
        stsc.push((ci as u32 + 1, n, sdi));
    }
    Tab {
        stts,
        ctts,
        stss,
        sizes,
        const_size,
        stsc,
        chunks,
        media_dur,
        lead: s.first().map_or(0, |x| x.dts),
    }
}

fn u32s(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_be_bytes()).collect()
}

fn stbl(t: &Track, tab: &Tab, base: u64, co64: bool) -> Vec<u8> {
    let mut b = t.stsd.clone();
    let mut body = (tab.stts.len() as u32).to_be_bytes().to_vec();
    for &(n, d) in &tab.stts {
        body.extend_from_slice(&n.to_be_bytes());
        body.extend_from_slice(&d.to_be_bytes());
    }
    b.extend(make_full(b"stts", 0, 0, &body));
    if !tab.ctts.is_empty() {
        let v1 = tab.ctts.iter().any(|x| x.1 < 0);
        let mut body = (tab.ctts.len() as u32).to_be_bytes().to_vec();
        for &(n, o) in &tab.ctts {
            body.extend_from_slice(&n.to_be_bytes());
            body.extend_from_slice(&o.to_be_bytes());
        }
        b.extend(make_full(b"ctts", u8::from(v1), 0, &body));
    }
    if let Some(ss) = &tab.stss {
        let mut body = (ss.len() as u32).to_be_bytes().to_vec();
        body.extend(u32s(ss));
        b.extend(make_full(b"stss", 0, 0, &body));
    }
    let count: u64 = tab.stts.iter().map(|x| u64::from(x.0)).sum();
    let mut body = tab.const_size.unwrap_or(0).to_be_bytes().to_vec();
    body.extend_from_slice(&(count as u32).to_be_bytes());
    if tab.const_size.is_none() {
        body.extend(u32s(&tab.sizes));
    }
    b.extend(make_full(b"stsz", 0, 0, &body));
    let mut body = (tab.stsc.len() as u32).to_be_bytes().to_vec();
    for &(f, n, d) in &tab.stsc {
        body.extend(u32s(&[f, n, d]));
    }
    b.extend(make_full(b"stsc", 0, 0, &body));
    let mut body = (tab.chunks.len() as u32).to_be_bytes().to_vec();
    for &c in &tab.chunks {
        if co64 {
            body.extend_from_slice(&(c + base).to_be_bytes());
        } else {
            body.extend_from_slice(&((c + base) as u32).to_be_bytes());
        }
    }
    b.extend(make_full(if co64 { b"co64" } else { b"stco" }, 0, 0, &body));
    make_box(b"stbl", &b)
}

/// A `tkhd` / `mvhd` style header: keep the original fields after the
/// duration, write version 0 when the values fit.
fn timed_header(
    typ: &[u8; 4],
    orig: &[u8],
    mid: &dyn Fn(&mut Vec<u8>, bool),
    dur: u64,
    default_tail: &[u8],
) -> Vec<u8> {
    // Original: header, version, flags, times, (id/timescale), (reserved), duration, tail.
    let body = super::boxes::atoms(orig)
        .first()
        .map(|a| a.body)
        .unwrap_or(&[]);
    let (ver, flags) = match body {
        [v, a, b, c, ..] => (*v, u32::from_be_bytes([0, *a, *b, *c])),
        _ => (0, 0),
    };
    let (ct, mt) = {
        let mut r = Be::at(body, 4);
        if ver == 1 {
            (r.u64().unwrap_or(0), r.u64().unwrap_or(0))
        } else {
            (
                u64::from(r.u32().unwrap_or(0)),
                u64::from(r.u32().unwrap_or(0)),
            )
        }
    };
    // Field after the times: 4 bytes (+4 reserved for tkhd), then duration.
    let pre = if typ == b"tkhd" { 8 } else { 4 };
    let tail_at = 4 + if ver == 1 { 16 + pre + 8 } else { 8 + pre + 4 };
    let tail = body
        .get(tail_at..)
        .filter(|t| t.len() == default_tail.len())
        .unwrap_or(default_tail);
    let v1 = dur > u64::from(u32::MAX) || ct > u64::from(u32::MAX) || mt > u64::from(u32::MAX);
    let mut b = Vec::new();
    if v1 {
        b.extend_from_slice(&ct.to_be_bytes());
        b.extend_from_slice(&mt.to_be_bytes());
    } else {
        b.extend_from_slice(&(ct as u32).to_be_bytes());
        b.extend_from_slice(&(mt as u32).to_be_bytes());
    }
    mid(&mut b, v1);
    if v1 {
        b.extend_from_slice(&dur.to_be_bytes());
    } else {
        b.extend_from_slice(&(dur as u32).to_be_bytes());
    }
    b.extend_from_slice(tail);
    let flags = if typ == b"tkhd" && flags == 0 {
        3
    } else {
        flags
    };
    make_full(typ, u8::from(v1), flags, &b)
}

const MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

fn default_tkhd_tail(t: &Track) -> Vec<u8> {
    let mut v = vec![0u8; 8];
    v.extend_from_slice(&[0, 0, 0, 0]); // layer, alternate group
    v.extend_from_slice(&(if t.is_audio() { 0x0100u16 } else { 0 }).to_be_bytes());
    v.extend_from_slice(&[0, 0]);
    v.extend(u32s(&MATRIX));
    v.extend_from_slice(&(t.width << 16).to_be_bytes());
    v.extend_from_slice(&(t.height << 16).to_be_bytes());
    v
}

fn default_mvhd_tail(next: u32) -> Vec<u8> {
    let mut v = 0x0001_0000u32.to_be_bytes().to_vec();
    v.extend_from_slice(&0x0100u16.to_be_bytes());
    v.extend_from_slice(&[0; 10]);
    v.extend(u32s(&MATRIX));
    v.extend_from_slice(&[0; 24]);
    v.extend_from_slice(&next.to_be_bytes());
    v
}

fn trak(t: &Track, tab: &Tab, mv_ts: u32, base: u64, co64: bool) -> (Vec<u8>, u64) {
    let ts = t.timescale.max(1);
    // Presentation: an empty edit for the original one plus the leading gap,
    // then the media from the original media_time.
    let empty = t.empty_edit + scale(tab.lead, ts, mv_ts);
    let mt = t.media_time.max(0) as u64;
    let seg = scale(tab.media_dur.saturating_sub(mt), ts, mv_ts);
    let total = empty + seg;
    let id = t.id;
    let tkhd = timed_header(
        b"tkhd",
        &t.tkhd,
        &|b, _| {
            b.extend_from_slice(&id.to_be_bytes());
            b.extend_from_slice(&[0; 4]);
        },
        total,
        &default_tkhd_tail(t),
    );
    let mut out = tkhd;
    for o in &t.trak_other {
        if !matches!(
            &o.get(4..8),
            Some(b"tref" | b"udta" | b"meta" | b"load" | b"tapt")
        ) {
            continue;
        }
        out.extend_from_slice(o);
    }
    if empty > 0 || mt > 0 {
        let v1 = empty > u64::from(u32::MAX) || seg > u64::from(u32::MAX);
        let mut e = Vec::new();
        let entries: Vec<(u64, i64)> = if empty > 0 {
            vec![(empty, -1), (seg, mt as i64)]
        } else {
            vec![(seg, mt as i64)]
        };
        e.extend_from_slice(&(entries.len() as u32).to_be_bytes());
        for (d, m) in entries {
            if v1 {
                e.extend_from_slice(&d.to_be_bytes());
                e.extend_from_slice(&m.to_be_bytes());
            } else {
                e.extend_from_slice(&(d as u32).to_be_bytes());
                e.extend_from_slice(&(m as i32).to_be_bytes());
            }
            e.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        }
        out.extend(make_box(b"edts", &make_full(b"elst", u8::from(v1), 0, &e)));
    }
    // mdia
    let v1 = tab.media_dur > u64::from(u32::MAX);
    let mut m = Vec::new();
    if v1 {
        m.extend_from_slice(&[0; 16]);
    } else {
        m.extend_from_slice(&[0; 8]);
    }
    m.extend_from_slice(&ts.to_be_bytes());
    if v1 {
        m.extend_from_slice(&tab.media_dur.to_be_bytes());
    } else {
        m.extend_from_slice(&(tab.media_dur as u32).to_be_bytes());
    }
    m.extend_from_slice(&t.language.to_be_bytes());
    m.extend_from_slice(&[0, 0]);
    let mut mdia = make_full(b"mdhd", u8::from(v1), 0, &m);
    if t.hdlr.is_empty() {
        let mut h = vec![0; 4];
        h.extend_from_slice(&t.handler);
        h.extend_from_slice(&[0; 13]);
        mdia.extend(make_full(b"hdlr", 0, 0, &h));
    } else {
        mdia.extend_from_slice(&t.hdlr);
    }
    let mut minf = Vec::new();
    for o in &t.minf_other {
        minf.extend_from_slice(o);
    }
    minf.extend(stbl(t, tab, base, co64));
    mdia.extend(make_box(b"minf", &minf));
    out.extend(make_box(b"mdia", &mdia));
    (make_box(b"trak", &out), total)
}

fn moov(movie: &Movie, tracks: &[OutTrack<'_>], tabs: &[Tab], base: u64, co64: bool) -> Vec<u8> {
    let mv_ts = movie.timescale.max(1);
    let mut traks = Vec::new();
    let mut dur = 0u64;
    for (ot, tab) in tracks.iter().zip(tabs) {
        let (b, d) = trak(ot.t, tab, mv_ts, base, co64);
        traks.extend(b);
        dur = dur.max(d);
    }
    let next = tracks.iter().map(|t| t.t.id).max().unwrap_or(0) + 1;
    let mut mvhd = timed_header(
        b"mvhd",
        &movie.mvhd,
        &|b, _| b.extend_from_slice(&mv_ts.to_be_bytes()),
        dur,
        &default_mvhd_tail(next),
    );
    // Patch next_track_ID (the last four bytes).
    let l = mvhd.len();
    mvhd[l - 4..].copy_from_slice(&next.to_be_bytes());
    let mut body = mvhd;
    body.extend(traks);
    for o in &movie.other {
        if matches!(&o.get(4..8), Some(b"udta" | b"meta")) {
            body.extend_from_slice(o);
        }
    }
    make_box(b"moov", &body)
}

/// Build the output. `ftyp` is a whole box (or empty to write none).
pub(crate) fn build(ftyp: &[u8], movie: &Movie, tracks: &[OutTrack<'_>]) -> (Plan, Built) {
    // Output order: by input offset, so the interleave is kept.
    let mut order: Vec<(u64, usize, usize)> = Vec::new();
    for (ti, ot) in tracks.iter().enumerate() {
        for (si, s) in ot.samples.iter().enumerate() {
            order.push((s.off, ti, si));
        }
    }
    order.sort_unstable();
    let mut rel: Vec<Vec<(usize, u64)>> = tracks
        .iter()
        .map(|t| Vec::with_capacity(t.samples.len()))
        .collect();
    let mut pos = 0u64;
    for (k, &(_, ti, si)) in order.iter().enumerate() {
        rel[ti].push((k, pos));
        pos += u64::from(tracks[ti].samples[si].size);
    }
    let payload = pos;
    let tabs: Vec<Tab> = tracks.iter().zip(&rel).map(|(t, r)| tables(t, r)).collect();
    let mdat_hdr: u64 = if payload + 8 > u64::from(u32::MAX) {
        16
    } else {
        8
    };
    let probe = moov(movie, tracks, &tabs, 0, false);
    let co64 = ftyp.len() as u64 + probe.len() as u64 + mdat_hdr + payload > u64::from(u32::MAX);
    let probe = if co64 {
        moov(movie, tracks, &tabs, 0, true)
    } else {
        probe
    };
    let base = ftyp.len() as u64 + probe.len() as u64 + mdat_hdr;
    let mv = moov(movie, tracks, &tabs, base, co64);
    let mut head = ftyp.to_vec();
    head.extend(mv);
    if mdat_hdr == 16 {
        head.extend_from_slice(&1u32.to_be_bytes());
        head.extend_from_slice(b"mdat");
        head.extend_from_slice(&(payload + 16).to_be_bytes());
    } else {
        head.extend_from_slice(&((payload + 8) as u32).to_be_bytes());
        head.extend_from_slice(b"mdat");
    }
    let mut plan = Plan::default();
    plan.bytes(head);
    for &(_, ti, si) in &order {
        let s = &tracks[ti].samples[si];
        plan.copy(s.off, u64::from(s.size));
    }
    let mv_ts = movie.timescale.max(1);
    let mut built = Built::default();
    for (ot, tab) in tracks.iter().zip(&tabs) {
        let ts = f64::from(ot.t.timescale.max(1));
        let lead = ot.t.empty_edit as f64 / f64::from(mv_ts) - ot.t.media_time as f64 / ts;
        let first = ot.samples.first().map_or(0.0, |s| s.dts as f64 / ts + lead);
        let last = ot
            .samples
            .first()
            .map_or(0.0, |s| (s.dts + tab.media_dur) as f64 / ts + lead);
        built.tracks.push((
            ot.t.id,
            count_of(&ot.samples),
            first.max(0.0),
            last.max(0.0),
        ));
        built.seconds = built.seconds.max(last);
    }
    (plan, built)
}

/// Samples in a list (grouped entries expanded).
pub(crate) fn count_of(s: &[Sample]) -> u64 {
    s.iter().map(|x| u64::from(x.n)).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rle_merges_runs() {
        assert_eq!(
            rle([(1u32, 5u32), (2, 5), (1, 7), (0, 9), (1, 7)].into_iter()),
            [(3, 5), (2, 7)]
        );
    }

    #[test]
    fn gaps_stretch_the_previous_sample() {
        let t = Track {
            timescale: 1000,
            ..Track::default()
        };
        let mk = |dts| Sample {
            off: dts * 10,
            dts,
            size: 10,
            dur: 40,
            cto: 0,
            n: 1,
            sdi: 1,
            sync: true,
        };
        let ot = OutTrack {
            t: &t,
            samples: vec![mk(80), mk(120), mk(240)],
        };
        let tab = tables(&ot, &[(0, 0), (1, 10), (3, 30)]);
        assert_eq!(tab.stts, [(1, 40), (1, 120), (1, 40)]);
        assert_eq!(tab.lead, 80);
        assert_eq!(tab.media_dur, 200);
        assert_eq!(tab.chunks, [0, 30]);
        assert_eq!(tab.stsc, [(1, 2, 1), (2, 1, 1)]);
        assert_eq!(tab.const_size, Some(10));
        assert!(tab.stss.is_none());
    }
}
