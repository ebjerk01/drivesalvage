// SPDX-License-Identifier: GPL-3.0-or-later
//! The quality graph: two panels over the disc position, read speed on top
//! and errors per zone below (one scale each: never two y-axes on one plot).
//! A static SVG: axis labels, a legend for the error panel and the verdict in
//! the title stand in for a table view; the zone table is in the text and JSON
//! reports.
//!
//! Provenance: our own code. Colours are a validated categorical palette
//! (blue, orange) and a status red for unreadable sectors, on white.

use std::fmt::Write as _;

use super::{Method, QualityReport};

const W: f64 = 900.0;
const LEFT: f64 = 64.0;
const RIGHT: f64 = 24.0;
const TEXT: &str = "#191919";
const MUTED: &str = "#666666";
const GRID: &str = "#e4e4e4";
const SPEED: &str = "#257de0";
const ERRORS: &str = "#f47230";
const UNREADABLE: &str = "#dc3c3d";
/// Not scanned: a grey hatch, so it reads neither as "no errors" nor as
/// damage.
const UNSCANNED_FILL: &str = "#f2f2f2";
const UNSCANNED_LINE: &str = "#b0b0b0";
const HATCH: &str = "url(#ds-unscanned)";

/// The hatch pattern of unscanned ranges.
fn hatch_def(o: &mut String) {
    let _ = write!(
        o,
        r#"<defs><pattern id="ds-unscanned" width="6" height="6" patternUnits="userSpaceOnUse" patternTransform="rotate(45)"><rect width="6" height="6" fill="{UNSCANNED_FILL}"/><line x1="0" y1="0" x2="0" y2="6" stroke="{UNSCANNED_LINE}" stroke-width="2"/></pattern></defs>"#
    );
}

/// A hatched band over the unscanned part of zone `i` in a panel at `top`
/// of height `h`: the zone's width times the unscanned fraction, at the
/// zone's right end (a stopped scan leaves the end of a zone unread).
fn unscanned_band(o: &mut String, z: &super::Zone, i: usize, zw: f64, top: f64, h: f64) {
    let miss = z.not_scanned();
    if miss == 0 || z.planned_sectors == 0 {
        return;
    }
    let w = (zw * miss as f64 / z.planned_sectors as f64).clamp(1.0, zw);
    let x = LEFT + zw * (i as f64 + 1.0) - w;
    let _ = write!(
        o,
        r#"<rect class="unscanned" x="{x:.1}" y="{top}" width="{w:.1}" height="{h}" fill="{HATCH}"><title>zone {i}: {miss} sectors not scanned</title></rect>"#
    );
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// A "nice" axis maximum at or above `v`.
fn nice(v: f64) -> f64 {
    if v <= 0.0 {
        return 1.0;
    }
    let p = 10f64.powf(v.log10().floor());
    for m in [1.0, 2.0, 2.5, 5.0, 10.0] {
        if v <= m * p {
            return m * p;
        }
    }
    10.0 * p
}

fn fmt_num(v: f64) -> String {
    if v >= 10.0 || v == v.trunc() {
        format!("{v:.0}")
    } else {
        format!("{v:.1}")
    }
}

/// Horizontal grid lines and y labels for a panel at `top` of height `h`.
fn y_axis(o: &mut String, top: f64, h: f64, max: f64, unit: &str) {
    for k in 0..=4 {
        let v = max * f64::from(k) / 4.0;
        let y = top + h - h * f64::from(k) / 4.0;
        let _ = write!(
            o,
            r#"<line x1="{LEFT}" x2="{x2}" y1="{y:.1}" y2="{y:.1}" stroke="{GRID}" stroke-width="1"/><text x="{tx}" y="{ty:.1}" text-anchor="end" fill="{MUTED}">{t}{unit}</text>"#,
            x2 = W - RIGHT,
            tx = LEFT - 6.0,
            ty = y + 4.0,
            t = fmt_num(v),
        );
    }
}

/// Where `lba` falls on the x axis: zones are equal shares of the scan
/// (gaps between scanned ranges left out), so the position is interpolated
/// within the zone that holds it.
fn lba_x(zones: &[super::Zone], zw: f64, lba: i64) -> f64 {
    let Some(last) = zones.last() else {
        return LEFT;
    };
    if lba >= last.end_lba {
        return LEFT + zw * zones.len() as f64;
    }
    for (i, z) in zones.iter().enumerate() {
        let end = zones.get(i + 1).map_or(z.end_lba, |n| n.first_lba);
        if lba < end {
            let span = (end - z.first_lba).max(1) as f64;
            let f = ((lba - z.first_lba) as f64 / span).clamp(0.0, 1.0);
            return LEFT + zw * (i as f64 + f);
        }
    }
    LEFT + zw * zones.len() as f64
}

/// Most intervals between x labels.
const MAX_STEPS: i64 = 8;
/// Least room between two x labels, px.
const LABEL_GAP: f64 = 10.0;

/// The width of an x label in the SVG's 12 px sans-serif, generously.
fn label_w(t: &str) -> f64 {
    t.chars()
        .map(|c| match c {
            ',' | '.' => 3.5,
            'M' => 10.5,
            _ => 7.0,
        })
        .sum()
}

/// The tick step for LBAs `lo..hi` on an axis `px` wide: the smallest
/// 1, 2 or 5 x 10^n sectors that gives at most [`MAX_STEPS`] intervals with
/// room for their labels.
pub(crate) fn tick_step(lo: i64, hi: i64, px: f64) -> i64 {
    let span = (hi - lo).max(1);
    let mut p: i64 = 1;
    loop {
        for m in [1, 2, 5] {
            let step = m * p;
            if step >= span {
                // One interval: only the edges.
                return span;
            }
            if (span + step - 1) / step > MAX_STEPS {
                continue;
            }
            let (unit, dec) = tick_unit(hi, step);
            let widest = label_w(&fmt_tick(hi - hi % step, unit, dec));
            if px * step as f64 / span as f64 >= widest + LABEL_GAP {
                return step;
            }
        }
        match p.checked_mul(10) {
            Some(n) if n <= span => p = n,
            _ => return span,
        }
    }
}

/// The unit of tick labels (1, 1000 or 1 000 000 sectors, by the largest
/// LBA) and the decimals `step` needs in it.
fn tick_unit(hi: i64, step: i64) -> (i64, usize) {
    let unit = if hi >= 1_000_000 {
        1_000_000
    } else if hi >= 10_000 {
        1_000
    } else {
        1
    };
    let mut dec = 0;
    let mut d = unit;
    while d > 1 && step % d != 0 {
        d /= 10;
        dec += 1;
    }
    (unit, dec)
}

/// A tick label: "0", "250", "50k", "1.5M".
fn fmt_tick(v: i64, unit: i64, dec: usize) -> String {
    if v == 0 {
        return "0".into();
    }
    let suffix = match unit {
        1_000_000 => "M",
        1_000 => "k",
        _ => return v.to_string(),
    };
    format!("{:.*}{suffix}", dec, v as f64 / unit as f64)
}

/// An LBA with thousands separators (the axis' end): "2,295,104".
fn fmt_lba(v: i64) -> String {
    let d = v.unsigned_abs().to_string();
    let mut o = String::new();
    for (i, c) in d.chars().enumerate() {
        if i > 0 && (d.len() - i).is_multiple_of(3) {
            o.push(',');
        }
        o.push(c);
    }
    if v < 0 {
        o.insert(0, '-');
    }
    o
}

/// One x-axis label.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct XLabel {
    pub x: f64,
    pub text: String,
    pub anchor: &'static str,
}

/// The x labels for LBAs `lo..hi`, placed by `at`: the start (0, or the
/// first scanned LBA), nice steps, and the exact last LBA at the right
/// edge; a step label that would touch an edge's label is left out.
pub(crate) fn x_labels(lo: i64, hi: i64, at: &dyn Fn(i64) -> f64) -> Vec<XLabel> {
    let (x0, x1) = (at(lo), at(hi));
    let edge = |x: f64, anchor: &'static str, text: String| XLabel { x, text, anchor };
    let mut out = Vec::new();
    if hi <= lo {
        out.push(edge(x0, "start", fmt_lba(lo)));
        return out;
    }
    let step = tick_step(lo, hi, x1 - x0);
    let (unit, dec) = tick_unit(hi, step);
    let start_text = if lo % step == 0 {
        fmt_tick(lo, unit, dec)
    } else {
        fmt_lba(lo)
    };
    let end_text = if hi % step == 0 {
        fmt_tick(hi, unit, dec)
    } else {
        fmt_lba(hi)
    };
    let start = edge(x0, "start", start_text);
    let end = edge(x1, "end", end_text);
    // Extents of what is placed so far.
    let mut taken = vec![
        (x0, x0 + label_w(&start.text)),
        (x1 - label_w(&end.text), x1),
    ];
    out.push(start);
    let mut v = lo.div_euclid(step) * step + step;
    while v < hi {
        let text = fmt_tick(v, unit, dec);
        let x = at(v);
        let w = label_w(&text);
        let (a, b) = (x - w / 2.0, x + w / 2.0);
        if taken
            .iter()
            .all(|&(l, r)| b + LABEL_GAP <= l || r + LABEL_GAP <= a)
        {
            taken.push((a, b));
            out.push(XLabel {
                x,
                text,
                anchor: "middle",
            });
        }
        v += step;
    }
    out.push(end);
    out
}

/// The SVG document.
pub fn render(q: &QualityReport, title: &str) -> String {
    let n = q.zones.len().max(1);
    let pw = W - LEFT - RIGHT;
    let zw = pw / n as f64;
    let (top1, h1) = (70.0, 150.0);
    let (top2, h2) = (270.0, 150.0);
    let height = top2 + h2 + 56.0;
    let mut o = String::new();
    let _ = write!(
        o,
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{height}" viewBox="0 0 {W} {height}" font-family="sans-serif" font-size="12"><rect width="100%" height="100%" fill="#ffffff"/>"##
    );
    let _ = write!(
        o,
        r#"<title>{t}</title><text x="{LEFT}" y="24" font-size="15" fill="{TEXT}">{t}</text><text x="{LEFT}" y="44" fill="{MUTED}">{v}</text>"#,
        t = esc(title),
        v = esc(&q.verdict.text),
    );
    let any_unscanned = q.zones.iter().any(|z| z.not_scanned() > 0);
    if any_unscanned {
        hatch_def(&mut o);
    }

    // Panel 1: read speed.
    let smax = nice(q.zones.iter().filter_map(|z| z.speed_x).fold(0.0, f64::max));
    let _ = write!(
        o,
        r#"<text x="{LEFT}" y="{y}" fill="{TEXT}">Read speed (x)</text>"#,
        y = top1 - 8.0
    );
    y_axis(&mut o, top1, h1, smax, "x");
    for (i, z) in q.zones.iter().enumerate() {
        unscanned_band(&mut o, z, i, zw, top1, h1);
    }
    let mut path = String::new();
    for (i, z) in q.zones.iter().enumerate() {
        match z.speed_x {
            Some(s) => {
                let x = LEFT + zw * (i as f64 + 0.5);
                let y = top1 + h1 - h1 * (s / smax).min(1.0);
                let cmd = if path.is_empty() || path.ends_with(' ') {
                    'M'
                } else {
                    'L'
                };
                let _ = write!(path, "{cmd}{x:.1},{y:.1}");
            }
            None => path.push(' '),
        }
    }
    if !path.trim().is_empty() {
        let _ = write!(
            o,
            r#"<path d="{p}" fill="none" stroke="{SPEED}" stroke-width="2" stroke-linejoin="round"/>"#,
            p = path.trim()
        );
    }
    for &i in &q.slow_zones {
        let x = LEFT + zw * i as f64;
        let _ = write!(
            o,
            r#"<rect x="{x:.1}" y="{top1}" width="{w:.1}" height="{h1}" fill="{ERRORS}" fill-opacity="0.12"><title>slow zone {i}</title></rect>"#,
            w = zw
        );
    }

    // Panel 2: errors per zone.
    let c2 = q.method == Method::C2;
    let bad = |z: &super::Zone| {
        if c2 {
            z.c2_sectors
        } else {
            z.retried_sectors + z.failed_reads
        }
    };
    let emax = nice(
        q.zones
            .iter()
            .map(|z| (bad(z) + z.unreadable_sectors) as f64)
            .fold(0.0, f64::max),
    )
    // Counts: whole-number ticks.
    .max(4.0);
    let label = if c2 {
        "Sectors with C2 errors"
    } else {
        "Failed reads and retried sectors"
    };
    let _ = write!(
        o,
        r#"<text x="{LEFT}" y="{y}" fill="{TEXT}">Errors per zone</text>"#,
        y = top2 - 8.0
    );
    y_axis(&mut o, top2, h2, emax, "");
    for (i, z) in q.zones.iter().enumerate() {
        unscanned_band(&mut o, z, i, zw, top2, h2);
    }
    let base = top2 + h2;
    let bw = (zw - 2.0).max(1.0);
    for (i, z) in q.zones.iter().enumerate() {
        let x = LEFT + zw * i as f64 + (zw - bw) / 2.0;
        let b = bad(z) as f64;
        let u = z.unreadable_sectors as f64;
        let hb = h2 * b / emax;
        let hu = h2 * u / emax;
        if b > 0.0 {
            let _ = write!(
                o,
                r#"<rect x="{x:.1}" y="{y:.1}" width="{bw:.1}" height="{hb:.1}" rx="1" fill="{ERRORS}"><title>zone {i}: {b} {l}</title></rect>"#,
                y = base - hb,
                l = label.to_lowercase(),
            );
        }
        if u > 0.0 {
            // Stacked above, with a 2px surface gap.
            let gap = if b > 0.0 { 2.0 } else { 0.0 };
            let _ = write!(
                o,
                r#"<rect x="{x:.1}" y="{y:.1}" width="{bw:.1}" height="{h:.1}" rx="1" fill="{UNREADABLE}"><title>zone {i}: {u} unreadable</title></rect>"#,
                y = base - hb - gap - hu.max(2.0),
                h = hu.max(2.0),
            );
        }
    }
    let _ = write!(
        o,
        r#"<line x1="{LEFT}" x2="{x2}" y1="{base}" y2="{base}" stroke="{MUTED}" stroke-width="1"/>"#,
        x2 = W - RIGHT
    );

    // X axis: disc position by LBA, at "nice" steps from 0 (or the first
    // scanned LBA) with the last scanned LBA at the right edge.
    let lo = q.zones.first().map_or(0, |z| z.first_lba);
    let hi = q.zones.last().map_or(0, |z| z.end_lba);
    let at = |lba: i64| lba_x(&q.zones, zw, lba);
    for l in x_labels(lo, hi, &at) {
        let _ = write!(
            o,
            r#"<line x1="{x:.1}" x2="{x:.1}" y1="{base}" y2="{y2}" stroke="{MUTED}" stroke-width="1"/><text class="x-label" x="{x:.1}" y="{y}" text-anchor="{a}" fill="{MUTED}">{t}</text>"#,
            x = l.x,
            y2 = base + 4.0,
            y = base + 16.0,
            a = l.anchor,
            t = l.text,
        );
    }
    let _ = write!(
        o,
        r#"<text x="{x}" y="{y}" text-anchor="middle" fill="{MUTED}">LBA (disc position)</text>"#,
        x = LEFT + pw / 2.0,
        y = base + 32.0
    );

    // Legend of the error panel.
    let ly = height - 10.0;
    let _ = write!(
        o,
        r#"<rect x="{LEFT}" y="{y}" width="10" height="10" rx="1" fill="{ERRORS}"/><text x="{tx}" y="{ly}" fill="{TEXT}">{label}</text><rect x="{x2}" y="{y}" width="10" height="10" rx="1" fill="{UNREADABLE}"/><text x="{tx2}" y="{ly}" fill="{TEXT}">Unreadable sectors</text>"#,
        y = ly - 9.0,
        tx = LEFT + 14.0,
        x2 = LEFT + 280.0,
        tx2 = LEFT + 294.0,
    );
    if !q.slow_zones.is_empty() {
        let _ = write!(
            o,
            r#"<rect x="{x}" y="{y}" width="10" height="10" fill="{ERRORS}" fill-opacity="0.25"/><text x="{tx}" y="{ly}" fill="{TEXT}">Slow zone (read speed)</text>"#,
            x = LEFT + 480.0,
            y = ly - 9.0,
            tx = LEFT + 494.0,
        );
    }
    if any_unscanned {
        let _ = write!(
            o,
            r#"<rect x="{x}" y="{y}" width="10" height="10" fill="{HATCH}" stroke="{UNSCANNED_LINE}" stroke-width="0.5"/><text x="{tx}" y="{ly}" fill="{TEXT}">Not scanned</text>"#,
            x = LEFT + 680.0,
            y = ly - 9.0,
            tx = LEFT + 694.0,
        );
    }
    o.push_str("</svg>\n");
    o
}

#[cfg(test)]
mod tick_tests {
    use super::super::{Level, Method, QualityReport, Total, Verdict, Zone};
    use super::*;
    use drivesalvage_core::mmc::MediaFamily;

    const PW: f64 = W - LEFT - RIGHT;

    /// The labels for `lo..hi` on a plot where position is linear in LBA.
    fn texts(lo: i64, hi: i64) -> Vec<String> {
        let at = |v: i64| LEFT + PW * (v - lo) as f64 / (hi - lo).max(1) as f64;
        x_labels(lo, hi, &at).into_iter().map(|l| l.text).collect()
    }

    #[test]
    fn steps_are_one_two_five_times_a_power_of_ten() {
        for (lo, hi, want) in [
            (0, 1, 1),
            (0, 5, 1),
            (0, 100, 20),
            (0, 189_807, 50_000),
            (0, 359_846, 50_000),
            (0, 2_295_104, 500_000),
            (0, 4_173_824, 1_000_000),
            (0, 62_500_864, 10_000_000),
            (310, 390, 10),
        ] {
            let s = tick_step(lo, hi, PW);
            assert_eq!(s, want, "{lo}..{hi}");
            let mut m = s;
            while m % 10 == 0 {
                m /= 10;
            }
            assert!([1, 2, 5].contains(&m), "{s}");
            assert!((hi - lo + s - 1) / s <= MAX_STEPS);
        }
        // A plot too narrow for any step: only the edges.
        assert_eq!(tick_step(0, 1_000_000, 20.0), 1_000_000);
    }

    #[test]
    fn labels_start_at_zero_and_end_at_the_last_lba() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        // A few sectors.
        assert_eq!(texts(0, 1), s(&["0", "1"]));
        assert_eq!(texts(0, 5), s(&["0", "1", "2", "3", "4", "5"]));
        // The chart that showed 189807 and its odd quarters.
        assert_eq!(
            texts(0, 189_807),
            s(&["0", "50k", "100k", "150k", "189,807"])
        );
        // A full CD (80 min).
        assert_eq!(
            texts(0, 359_846),
            s(&["0", "50k", "100k", "150k", "200k", "250k", "300k", "359,846"])
        );
        // DVD, DVD-DL, BD-XL (three layers).
        assert_eq!(
            texts(0, 2_295_104),
            s(&["0", "0.5M", "1.0M", "1.5M", "2.0M", "2,295,104"])
        );
        assert_eq!(
            texts(0, 4_173_824),
            s(&["0", "1M", "2M", "3M", "4,173,824"])
        );
        // 60M would touch the end label: left out.
        assert_eq!(
            texts(0, 48_878_592),
            s(&["0", "10M", "20M", "30M", "40M", "48,878,592"])
        );
        assert_eq!(
            texts(0, 62_500_864),
            s(&["0", "10M", "20M", "30M", "40M", "50M", "62,500,864"])
        );
        // A range that does not start at 0, and one that ends on a step.
        assert_eq!(
            texts(310, 390),
            s(&["310", "320", "330", "340", "350", "360", "370", "380", "390"])
        );
        assert_eq!(texts(1_003, 2_000)[0], "1,003");
        assert_eq!(texts(0, 12_000).last().unwrap(), "12k");
        // Nothing scanned.
        assert_eq!(texts(0, 0), s(&["0"]));
    }

    #[test]
    fn labels_never_overlap() {
        for hi in (1..400).chain((0..60).map(|k| 1_000 + k * 1_234_567)) {
            for lo in [0, 7, hi / 3] {
                if lo >= hi {
                    continue;
                }
                let at = |v: i64| LEFT + PW * (v - lo) as f64 / (hi - lo) as f64;
                let l = x_labels(lo, hi, &at);
                let ext: Vec<(f64, f64)> = l
                    .iter()
                    .map(|l| {
                        let w = label_w(&l.text);
                        match l.anchor {
                            "start" => (l.x, l.x + w),
                            "end" => (l.x - w, l.x),
                            _ => (l.x - w / 2.0, l.x + w / 2.0),
                        }
                    })
                    .collect();
                for w in ext.windows(2) {
                    assert!(w[0].1 < w[1].0, "{lo}..{hi}: {l:?}");
                }
                assert!(ext[0].0 >= LEFT - 0.01 && ext.last().unwrap().1 <= W - RIGHT + 0.01);
            }
        }
    }

    /// A clean scan of `lo..hi` in `n` zones.
    fn report(lo: i64, hi: i64, n: i64) -> QualityReport {
        let zones = (0..n)
            .map(|i| Zone {
                first_lba: lo + i * (hi - lo) / n,
                end_lba: lo + (i + 1) * (hi - lo) / n,
                sectors: ((i + 1) * (hi - lo) / n - i * (hi - lo) / n) as u64,
                planned_sectors: ((i + 1) * (hi - lo) / n - i * (hi - lo) / n) as u64,
                speed_x: Some(8.0),
                ..Zone::default()
            })
            .collect();
        QualityReport {
            media: MediaFamily::Dvd,
            method: Method::Speed,
            read_command: "READ(10)",
            drive: "DSTEST".into(),
            ranges: vec![[lo, hi]],
            zones,
            total: Total::default(),
            slow_zones: Vec::new(),
            verdict: Verdict {
                level: Level::Good,
                text: "good".into(),
            },
            notes: Vec::new(),
            stopped: false,
        }
    }

    fn svg_labels(svg: &str) -> Vec<String> {
        svg.split("<text class=\"x-label\"")
            .skip(1)
            .map(|t| {
                let t = &t[t.find('>').unwrap() + 1..];
                t[..t.find('<').unwrap()].to_string()
            })
            .collect()
    }

    #[test]
    fn the_svg_shows_the_nice_labels() {
        for (hi, n, want) in [
            (189_807, 50, &["0", "50k", "100k", "150k", "189,807"][..]),
            (
                2_295_104,
                64,
                &["0", "0.5M", "1.0M", "1.5M", "2.0M", "2,295,104"][..],
            ),
            (5, 5, &["0", "1", "2", "3", "4", "5"][..]),
        ] {
            let svg = render(&report(0, hi, n), "t");
            assert_eq!(svg_labels(&svg), want, "{hi}");
            assert!(!svg.contains(">189807<"));
            assert!(svg.contains("LBA (disc position)"));
        }
        // The edges sit at the plot's edges, a step in proportion.
        let svg = render(&report(0, 200_000, 50), "t");
        assert!(
            svg.contains(r##"x="64.0" y="436" text-anchor="start" fill="#666666">0<"##),
            "{svg}"
        );
        assert!(
            svg.contains(r#"x="876.0" y="436" text-anchor="end""#),
            "{svg}"
        );
        assert!(
            svg.contains(r##"x="267.0" y="436" text-anchor="middle" fill="#666666">50k<"##),
            "{svg}"
        );
    }

    #[test]
    fn lba_positions_follow_the_zones() {
        let z = |a, b| Zone {
            first_lba: a,
            end_lba: b,
            ..Zone::default()
        };
        // Two zones over a gap (a CD's second session): 0..100, 1000..1100.
        let zones = [z(0, 100), z(1000, 1100)];
        assert_eq!(lba_x(&zones, 100.0, 0), LEFT);
        assert_eq!(lba_x(&zones, 100.0, 1000), LEFT + 100.0);
        assert_eq!(lba_x(&zones, 100.0, 1050), LEFT + 150.0);
        assert_eq!(lba_x(&zones, 100.0, 1100), LEFT + 200.0);
        assert_eq!(lba_x(&[], 100.0, 5), LEFT);
    }
}
