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

    // X axis: disc position by LBA.
    let ticks = 4.min(n);
    for k in 0..=ticks {
        let zi = (k * n / ticks.max(1)).min(n);
        let lba = if zi == n {
            q.zones.last().map_or(0, |z| z.end_lba)
        } else {
            q.zones[zi].first_lba
        };
        let x = LEFT + zw * zi as f64;
        let anchor = match k {
            0 => "start",
            k if k == ticks => "end",
            _ => "middle",
        };
        let _ = write!(
            o,
            r#"<text x="{x:.1}" y="{y}" text-anchor="{anchor}" fill="{MUTED}">{lba}</text>"#,
            y = base + 16.0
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
