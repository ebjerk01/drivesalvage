// SPDX-License-Identifier: GPL-3.0-or-later
//! MPEG program streams (`.mpg`, `.vob`, Video CD `.dat`): packs intact
//! before the first damage, and the total.
//!
//! Provenance: the pack start code 0x000001BA and the two pack header forms
//! (MPEG-1: '0010' after the start code, 12 bytes; MPEG-2: '01', 14 bytes plus
//! `pack_stuffing_length`) are from ISO/IEC 11172-1 clause 2.4.3.2 and ISO/IEC
//! 13818-1 clause 2.5.3.3; the end code 0x000001B9 from the same clauses. No
//! demultiplexer source was read.

use serde::Serialize;

use crate::{AnalyzeOptions, Details, Holes, Outcome, Usable};

/// Program stream findings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PsInfo {
    /// 1 or 2 (from the first pack header).
    pub mpeg: u8,
    /// Pack headers found (outside damaged areas).
    pub packs_found: u64,
    /// Packs estimated hidden in damaged areas.
    pub packs_lost_estimate: u64,
    /// Usual pack size in bytes.
    pub pack_size: u64,
    /// Byte offset of the first pack.
    pub first_pack: u64,
    /// Program end code found.
    pub end_code: bool,
}

fn pack_version(d: &[u8], p: usize) -> Option<u8> {
    if d.get(p..p + 4)? != [0, 0, 1, 0xBA] {
        return None;
    }
    let b = *d.get(p + 4)?;
    if b & 0xC0 == 0x40 {
        Some(2)
    } else if b & 0xF0 == 0x20 {
        Some(1)
    } else {
        None
    }
}

/// Next pack header at or after `from` whose first 5 bytes are rescued.
pub(crate) fn find_pack(d: &[u8], holes: &Holes, from: usize) -> Option<usize> {
    let mut p = from;
    while p + 5 <= d.len() {
        p = holes.skip(p);
        if p + 5 > d.len() {
            break;
        }
        if d[p] == 0 && pack_version(d, p).is_some() && !holes.overlaps(p, p + 5) {
            return Some(p);
        }
        p += 1;
    }
    None
}

/// Analyse a program stream.
pub(crate) fn analyze(d: &[u8], holes: &Holes, opts: &AnalyzeOptions) -> Outcome {
    let mut info = PsInfo::default();
    let mut o = Outcome::failed(String::new(), Details::None);
    let mut packs = Vec::new();
    let mut p = 0;
    while let Some(q) = find_pack(d, holes, p) {
        packs.push(q);
        p = q + 5;
        if packs.len() >= 50_000_000 {
            break;
        }
    }
    let Some(&first) = packs.first() else {
        o.summary = "MPEG program stream: no pack header found".into();
        o.details = Details::MpegPs(info);
        return o;
    };
    info.mpeg = pack_version(d, first).unwrap_or(0);
    info.first_pack = first as u64;
    info.packs_found = packs.len() as u64;
    let end_code = d.len() >= 4 && d[d.len() - 4..] == [0, 0, 1, 0xB9];
    info.end_code = end_code;
    let data_end = if end_code { d.len() - 4 } else { d.len() };
    // Typical pack size: the most common distance between packs.
    let mut dist: Vec<usize> = packs.windows(2).map(|w| w[1] - w[0]).collect();
    dist.sort_unstable();
    let size = if dist.is_empty() {
        data_end - first
    } else {
        dist[dist.len() / 2]
    }
    .max(1);
    info.pack_size = size as u64;
    let mut ok = Vec::new();
    let mut before = None;
    let mut prefix_end = first;
    for (i, &s) in packs.iter().enumerate() {
        let e = packs.get(i + 1).copied().unwrap_or(data_end).max(s);
        if holes.overlaps(s, e) {
            before.get_or_insert(ok.len() as u64);
            let hidden = ((e - s) as f64 / size as f64).round().max(1.0) as usize;
            ok.extend(std::iter::repeat_n(false, hidden.min(10_000_000)));
        } else {
            if before.is_none() {
                prefix_end = e;
            }
            ok.push(true);
        }
    }
    // A hole before the first pack may hide packs too.
    if first > 0 && holes.overlaps(0, first) {
        let hidden = (first as f64 / size as f64).round() as usize;
        let mut v = vec![false; hidden.min(10_000_000)];
        v.extend(ok);
        ok = v;
        before = Some(0);
    }
    let n_ok = ok.iter().filter(|&&b| b).count() as u64;
    info.packs_lost_estimate = ok.len() as u64 - n_ok;
    let before = before.unwrap_or(n_ok);
    let u = Usable::new("packs", ok.len() as u64, before, &ok);
    o.summary = format!(
        "MPEG-{} program stream: {} of about {} packs ({} bytes each) intact ({}%); {} before the first damage",
        info.mpeg, u.decoded, u.total, size, u.percent, before
    );
    o.usable = Some(u);
    if opts.partial && !holes.is_empty() && before > 0 && prefix_end < data_end {
        let mut v = d[..prefix_end].to_vec();
        v.extend_from_slice(&[0, 0, 1, 0xB9]);
        o.partial = Some((
            v,
            format!("the first {before} complete pack(s) and a program end code"),
        ));
    }
    o.details = Details::MpegPs(info);
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{damage, mpeg_ps, Rng};
    use crate::{analyze as run, AnalyzeOptions, Format, Span};

    #[test]
    fn packs_before_and_after_damage() {
        for mpeg2 in [true, false] {
            let m = mpeg_ps(50, 2048, mpeg2);
            let s = run("a.mpg", &m, &[], &AnalyzeOptions::default());
            assert_eq!(s.analysis.format, Format::MpegPs);
            let Details::MpegPs(i) = &s.analysis.details else {
                panic!()
            };
            assert_eq!(i.mpeg, if mpeg2 { 2 } else { 1 });
            let u = s.analysis.usable.clone().unwrap();
            assert_eq!((u.total, u.decoded), (50, 50));
            // Zero packs 10..=12 entirely plus part of 13.
            let (dm, holes) = damage(&m, 10 * 2048 + 100, 13 * 2048 + 50);
            let s = run("a.mpg", &dm, &holes, &AnalyzeOptions::default());
            let u = s.analysis.usable.clone().unwrap();
            assert_eq!(
                (u.total, u.before_damage, u.decoded),
                (50, 10, 46),
                "{}",
                s.analysis.summary
            );
            let part = s.partial.unwrap();
            assert_eq!(part.len(), 10 * 2048 + 4);
            assert_eq!(&part[part.len() - 4..], &[0, 0, 1, 0xB9]);
        }
    }

    #[test]
    fn fuzz_never_panics() {
        let seed = mpeg_ps(6, 300, true);
        let mut g = Rng(5);
        for n in 0..seed.len() {
            let _ = run("t.mpg", &seed[..n], &[], &AnalyzeOptions::default());
        }
        for _ in 0..300 {
            let mut d = seed.clone();
            let i = (g.next() as usize) % d.len();
            d[i] ^= 1 << (g.next() % 8);
            let a = (g.next() as usize) % d.len();
            let _ = run(
                "t.vob",
                &d,
                &[Span::new(a as u64, a as u64 + 400)],
                &AnalyzeOptions::default(),
            );
        }
    }
}
