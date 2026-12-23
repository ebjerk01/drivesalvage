// SPDX-License-Identifier: GPL-3.0-or-later
//! Whole disks: decode every track, infer the geometry, lay the sectors out
//! as a sector image and say which byte ranges are good.
//!
//! A track is decoded with every candidate cell period (from the flux
//! interval histogram: the shortest common interval is two MFM cells or one
//! or two FM cells) and every enabled encoding; the combination with the
//! most good sectors wins. Sectors are placed in the image by the cylinder
//! of their ID field (so a 40-track disk captured in an 80-track drive
//! lands right) and the physical head; when two physical tracks give the
//! same sector, the better copy is kept.
//!
//! The image is the usual raw layout of `.img`/`.ima`/`.st`/`.adf` files:
//! cylinder by cylinder, head by head, sectors in ID order. The map lists
//! byte ranges as good (`+`), bad (`-`, also weak, missing and no-data
//! sectors, whose bytes are the best vote or zeros) and untried (`?`, the
//! track was not in the input), in the sense of a GNU ddrescue mapfile.
//!
//! Provenance: original code; the standard geometries are from the public
//! format descriptions (ECMA-70/125, ISO 8860, the Amiga Hardware Reference
//! Manual, ECMA-59) and common knowledge of PC, Atari ST, Amstrad and
//! Amiga disk formats.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::pll::{self, PllConfig};
use crate::track::{BitTrack, Encoding, FluxTrack, RawTrack, TrackSource};
use crate::vote::{self, RawSector, Sector, SectorStatus};
use crate::{amiga, apple2, fm, mfm, Error};

/// Largest sector image we build (8" DSDD and ED disks are under 4 MiB).
pub const MAX_IMAGE: u64 = 64 << 20;

/// Disk geometry of a sector image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Geometry {
    pub cyls: u16,
    pub heads: u8,
    pub sectors: u8,
    /// Bytes per sector.
    pub size: u32,
    /// The ID of the first sector of a track (1 for IBM, 0 for Amiga).
    pub first_sector: u8,
}

impl Geometry {
    pub fn bytes(&self) -> u64 {
        u64::from(self.cyls)
            * u64::from(self.heads)
            * u64::from(self.sectors)
            * u64::from(self.size)
    }

    /// `C/H/S/SIZE[/FIRST]` (or with `x`): `80/2/18/512`.
    pub fn parse(s: &str) -> Option<Geometry> {
        let v: Vec<u32> = s
            .split(['/', 'x', 'X', ','])
            .map(|p| p.trim().parse().ok())
            .collect::<Option<_>>()?;
        let (c, h, sec, size) = (*v.first()?, *v.get(1)?, *v.get(2)?, *v.get(3)?);
        let first = v.get(4).copied().unwrap_or(1);
        let g = Geometry {
            cyls: u16::try_from(c).ok().filter(|&c| (1..=255).contains(&c))?,
            heads: u8::try_from(h).ok().filter(|&h| h == 1 || h == 2)?,
            sectors: u8::try_from(sec).ok().filter(|&s| s >= 1)?,
            size: Some(size).filter(|s| s.is_power_of_two() && (128..=16384).contains(s))?,
            first_sector: u8::try_from(first).ok()?,
        };
        (u32::from(g.first_sector) + u32::from(g.sectors) <= 256).then_some(g)
    }

    fn size_code(&self) -> u8 {
        (self.size / 128).trailing_zeros() as u8
    }
}

/// A well-known format.
#[derive(Debug, Clone, Copy)]
pub struct Known {
    pub key: &'static str,
    pub name: &'static str,
    pub encoding: Encoding,
    pub geometry: Geometry,
}

const fn g(cyls: u16, heads: u8, sectors: u8, size: u32, first_sector: u8) -> Geometry {
    Geometry {
        cyls,
        heads,
        sectors,
        size,
        first_sector,
    }
}

/// Formats `--format` knows and the inference names.
pub const KNOWN: &[Known] = &[
    Known {
        key: "pc-160",
        name: "PC 160K (5.25\" SS)",
        encoding: Encoding::IbmMfm,
        geometry: g(40, 1, 8, 512, 1),
    },
    Known {
        key: "pc-180",
        name: "PC 180K (5.25\" SS)",
        encoding: Encoding::IbmMfm,
        geometry: g(40, 1, 9, 512, 1),
    },
    Known {
        key: "pc-320",
        name: "PC 320K (5.25\" DS)",
        encoding: Encoding::IbmMfm,
        geometry: g(40, 2, 8, 512, 1),
    },
    Known {
        key: "pc-360",
        name: "PC 360K (5.25\" DD)",
        encoding: Encoding::IbmMfm,
        geometry: g(40, 2, 9, 512, 1),
    },
    Known {
        key: "pc-720",
        name: "PC 720K / Atari ST / MSX (3.5\" DD)",
        encoding: Encoding::IbmMfm,
        geometry: g(80, 2, 9, 512, 1),
    },
    Known {
        key: "pc-1200",
        name: "PC 1.2M (5.25\" HD)",
        encoding: Encoding::IbmMfm,
        geometry: g(80, 2, 15, 512, 1),
    },
    Known {
        key: "pc-1440",
        name: "PC 1.44M (3.5\" HD)",
        encoding: Encoding::IbmMfm,
        geometry: g(80, 2, 18, 512, 1),
    },
    Known {
        key: "pc-1680",
        name: "PC 1.68M DMF (3.5\" HD)",
        encoding: Encoding::IbmMfm,
        geometry: g(80, 2, 21, 512, 1),
    },
    Known {
        key: "pc-2880",
        name: "PC 2.88M (3.5\" ED)",
        encoding: Encoding::IbmMfm,
        geometry: g(80, 2, 36, 512, 1),
    },
    Known {
        key: "atari-st-360",
        name: "Atari ST 360K (SS)",
        encoding: Encoding::IbmMfm,
        geometry: g(80, 1, 9, 512, 1),
    },
    Known {
        key: "atari-st-800",
        name: "Atari ST 800K (10 sectors)",
        encoding: Encoding::IbmMfm,
        geometry: g(80, 2, 10, 512, 1),
    },
    Known {
        key: "atari-st-880",
        name: "Atari ST 880K (11 sectors)",
        encoding: Encoding::IbmMfm,
        geometry: g(80, 2, 11, 512, 1),
    },
    Known {
        key: "amstrad-data",
        name: "Amstrad CPC data format",
        encoding: Encoding::IbmMfm,
        geometry: g(40, 1, 9, 512, 0xC1),
    },
    Known {
        key: "amstrad-system",
        name: "Amstrad CPC system format",
        encoding: Encoding::IbmMfm,
        geometry: g(40, 1, 9, 512, 0x41),
    },
    Known {
        key: "amiga-dd",
        name: "Amiga DD 880K",
        encoding: Encoding::AmigaMfm,
        geometry: g(80, 2, 11, 512, 0),
    },
    Known {
        key: "amiga-hd",
        name: "Amiga HD 1.76M",
        encoding: Encoding::AmigaMfm,
        geometry: g(80, 2, 22, 512, 0),
    },
    Known {
        key: "apple2-dos",
        name: "Apple II DOS 3.3 140K (.do/.dsk)",
        encoding: Encoding::Apple2Gcr,
        geometry: g(35, 1, 16, 256, 0),
    },
    Known {
        key: "apple2-prodos",
        name: "Apple II ProDOS 140K (.po)",
        encoding: Encoding::Apple2Gcr,
        geometry: g(35, 1, 16, 256, 0),
    },
    Known {
        key: "ibm-3740",
        name: "IBM 3740 8\" single density",
        encoding: Encoding::IbmFm,
        geometry: g(77, 1, 26, 128, 1),
    },
    Known {
        key: "ibm-3740-ds",
        name: "8\" single density, double sided",
        encoding: Encoding::IbmFm,
        geometry: g(77, 2, 26, 128, 1),
    },
    Known {
        key: "acorn-dfs-40",
        name: "Acorn DFS 100K (FM)",
        encoding: Encoding::IbmFm,
        geometry: g(40, 1, 10, 256, 0),
    },
    Known {
        key: "acorn-dfs-80",
        name: "Acorn DFS 200K (FM)",
        encoding: Encoding::IbmFm,
        geometry: g(80, 1, 10, 256, 0),
    },
];

/// A known format by key.
pub fn known(key: &str) -> Option<&'static Known> {
    KNOWN.iter().find(|k| k.key == key)
}

/// Where physical sectors go in the image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SectorOrder {
    /// By sector ID.
    #[default]
    Physical,
    /// Apple II DOS 3.3 logical order (`.do`, `.dsk`).
    Dos33,
    /// Apple II ProDOS block order (`.po`).
    ProDos,
}

impl SectorOrder {
    /// The default order of an encoding.
    pub fn default_for(e: Encoding) -> SectorOrder {
        if e == Encoding::Apple2Gcr {
            SectorOrder::Dos33
        } else {
            SectorOrder::Physical
        }
    }

    /// The image position (0-based) of physical sector index `r`.
    fn map(self, r: usize) -> usize {
        match self {
            SectorOrder::Physical => r,
            SectorOrder::Dos33 => apple2::DOS_ORDER.get(r).map_or(r, |&l| usize::from(l)),
            SectorOrder::ProDos => apple2::PRODOS_ORDER.get(r).map_or(r, |&l| usize::from(l)),
        }
    }
}

/// The sector order a `--format` key implies.
pub fn known_order(key: &str) -> Option<SectorOrder> {
    match key {
        "apple2-dos" => Some(SectorOrder::Dos33),
        "apple2-prodos" => Some(SectorOrder::ProDos),
        _ => None,
    }
}

/// How to decode.
#[derive(Debug, Clone, Default)]
pub struct DecodeOptions {
    /// Only this encoding (default: try all).
    pub encoding: Option<Encoding>,
    /// The image geometry (default: inferred).
    pub geometry: Option<Geometry>,
    /// Use at most this many revolutions of each track.
    pub max_revs: Option<usize>,
    /// The cell period in nanoseconds (default: from the flux histogram).
    pub cell_ns: Option<f64>,
    /// Where physical sectors go in the image (default: by sector ID;
    /// Apple II: DOS 3.3 order).
    pub order: Option<SectorOrder>,
}

/// One physical track's result.
#[derive(Debug, Clone, Serialize)]
pub struct TrackReport {
    pub cyl: u8,
    pub head: u8,
    /// The sector format found (none: unformatted or unreadable).
    pub encoding: Option<Encoding>,
    pub revolutions: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rpm: Option<f64>,
    /// Data rate in kbit/s (250 for DD, 500 for HD).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_rate_kbps: Option<f64>,
    /// Distinct sectors found.
    pub sectors: usize,
    pub good: usize,
    pub voted: usize,
    pub weak: usize,
    pub bad: usize,
    pub no_data: usize,
    /// Sectors the geometry expects that were not found here.
    pub missing: usize,
    /// The sector IDs found, in order.
    pub ids: Vec<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// A track decode: its report and merged sectors.
#[derive(Debug, Clone)]
pub struct TrackDecode {
    pub report: TrackReport,
    pub sectors: Vec<Sector>,
}

/// Every track of an input decoded.
#[derive(Debug, Clone, Default)]
pub struct DiskDecode {
    pub input_format: String,
    pub details: Vec<(String, String)>,
    pub warnings: Vec<String>,
    /// Physical tracks present in the input.
    pub source_tracks: Vec<(u8, u8)>,
    pub tracks: Vec<TrackReport>,
    pub sectors: Vec<Sector>,
    /// False when cancelled part way.
    pub complete: bool,
}

fn truncate_revs(f: &FluxTrack, max: Option<usize>) -> std::borrow::Cow<'_, FluxTrack> {
    let Some(n) = max else {
        return std::borrow::Cow::Borrowed(f);
    };
    // Keep what comes before the first index, then n revolutions.
    let first_at_zero = f.index.first() == Some(&0);
    let cut_idx = if first_at_zero { n } else { n + 1 };
    match f.index.get(cut_idx) {
        Some(&cut) if cut < f.flux_ns.len() => {
            let mut t = f.clone();
            t.flux_ns.truncate(cut);
            t.index.truncate(cut_idx);
            t.rev_ns.truncate(n);
            std::borrow::Cow::Owned(t)
        }
        _ => std::borrow::Cow::Borrowed(f),
    }
}

fn scan(e: Encoding, t: &BitTrack) -> Vec<RawSector> {
    match e {
        Encoding::IbmMfm => mfm::scan(t),
        Encoding::IbmFm => fm::scan(t),
        Encoding::AmigaMfm => amiga::scan(t),
        Encoding::Apple2Gcr => apple2::scan(t),
    }
}

/// Scan cells, also across the wrap of a circular (single revolution) track.
fn scan_cells(e: Encoding, t: &BitTrack) -> Vec<RawSector> {
    if !t.circular || t.cells.is_empty() {
        return scan(e, t);
    }
    let n = t.cells.len();
    let mut d = t.clone();
    let extra = n.min(20_000);
    d.cells.extend_from_slice(&t.cells[..extra]);
    let mut v = scan(e, &d);
    v.retain(|r| r.cell_pos < n);
    v
}

fn score(v: &[RawSector]) -> (usize, usize) {
    let good = v
        .iter()
        .filter(|r| r.id_ok && r.data.as_ref().is_some_and(|d| d.crc_ok))
        .count();
    (good, v.iter().filter(|r| r.id_ok).count())
}

/// The cells taken in pairs from `phase` (a pair is 1 if either is).
fn halve(b: &BitTrack, phase: usize) -> BitTrack {
    let cells = b
        .cells
        .get(phase..)
        .unwrap_or(&[])
        .chunks(2)
        .map(|p| p.iter().fold(0, |a, &x| a | (x & 1)))
        .collect();
    BitTrack {
        cells,
        cell_ns: b.cell_ns * 2.0,
        index: b.index.iter().map(|&i| i / 2).collect(),
        cyl: b.cyl,
        head: b.head,
        rev_ns: b.rev_ns.clone(),
        circular: b.circular,
        hint: b.hint,
    }
}

/// Decode one track.
pub fn decode_track(raw: &RawTrack, opts: &DecodeOptions) -> TrackDecode {
    let encs: Vec<Encoding> = match opts.encoding {
        Some(e) => vec![e],
        None => Encoding::ALL.to_vec(),
    };
    let mut best: Option<(Encoding, f64, Vec<RawSector>)> = None;
    let mut consider = |cell: f64, bits: &BitTrack| {
        for &e in &encs {
            let v = scan_cells(e, bits);
            let better = match &best {
                None => score(&v).1 > 0,
                Some((_, _, b)) => score(&v) > score(b),
            };
            if better {
                best = Some((e, cell, v));
            }
        }
    };
    let (revolutions, rpm) = (raw.revolutions(), raw.rpm());
    let mut note = None;
    match raw {
        RawTrack::Flux(f) => {
            let f = truncate_revs(f, opts.max_revs);
            let cands: Vec<f64> = match opts.cell_ns {
                Some(c) => vec![c],
                None => match pll::estimate_period(&f.flux_ns) {
                    Some(p) => vec![p / 2.0, p],
                    None => Vec::new(),
                },
            };
            if cands.is_empty() {
                note = Some(if f.flux_ns.is_empty() {
                    "no flux transitions".to_string()
                } else {
                    "no regular flux pattern (unformatted or erased)".to_string()
                });
            }
            for c in cands {
                let bits = pll::decode(&f, &PllConfig::new(c));
                consider(c, &bits);
            }
        }
        RawTrack::Bits(b) => {
            if b.cells.is_empty() {
                note = Some("empty track".into());
            }
            consider(b.cell_ns, b);
            // Some writers store FM at twice its cell rate (each FM cell as
            // two cells, as in Greaseweazle's HFE files): also try the
            // cells pairwise, in both phases.
            if !b.cells.is_empty() {
                for phase in 0..2 {
                    let d = halve(b, phase);
                    consider(d.cell_ns, &d);
                }
            }
        }
    }
    let (encoding, cell, raws) = match best {
        Some((e, c, v)) => (Some(e), Some(c), v),
        None => (None, None, Vec::new()),
    };
    if encoding.is_none() && note.is_none() {
        note = Some("no sectors found".into());
    }
    let mut sectors = vote::merge(&raws);
    for s in &mut sectors {
        s.phys_cyl = raw.cyl();
        s.phys_head = raw.head();
    }
    let report = track_report(
        raw.cyl(),
        raw.head(),
        encoding,
        revolutions,
        rpm,
        cell.map(|c| match encoding {
            Some(e) if e.is_gcr() => 1e6 / c,
            _ => 1e6 / (2.0 * c),
        }),
        &sectors,
        note,
    );
    TrackDecode { report, sectors }
}

#[allow(clippy::too_many_arguments)]
fn track_report(
    cyl: u8,
    head: u8,
    encoding: Option<Encoding>,
    revolutions: usize,
    rpm: Option<f64>,
    data_rate_kbps: Option<f64>,
    sectors: &[Sector],
    note: Option<String>,
) -> TrackReport {
    let count = |st: SectorStatus| sectors.iter().filter(|s| s.status == st).count();
    let mut ids: Vec<u8> = sectors.iter().map(|s| s.sector).collect();
    ids.sort_unstable();
    ids.dedup();
    TrackReport {
        cyl,
        head,
        encoding,
        revolutions,
        rpm: rpm.map(|r| (r * 100.0).round() / 100.0),
        data_rate_kbps: data_rate_kbps.map(|r| (r * 10.0).round() / 10.0),
        sectors: sectors.len(),
        good: count(SectorStatus::Good),
        voted: count(SectorStatus::Voted),
        weak: count(SectorStatus::Weak),
        bad: count(SectorStatus::Bad),
        no_data: count(SectorStatus::NoData),
        missing: 0,
        ids,
        note,
    }
}

/// Decode every track of a flux or bitcell image. `progress(done, total)`
/// after each track; `cancel()` stops between tracks (the result is then
/// marked incomplete).
pub fn decode_source(
    src: &dyn TrackSource,
    opts: &DecodeOptions,
    cancel: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(usize, usize),
) -> DiskDecode {
    let list = src.tracks();
    let mut d = DiskDecode {
        input_format: src.format_name().to_string(),
        details: src.details(),
        warnings: src.warnings(),
        source_tracks: list.clone(),
        complete: true,
        ..Default::default()
    };
    for (k, &(c, h)) in list.iter().enumerate() {
        if cancel() {
            d.complete = false;
            break;
        }
        match src.read_track(c, h) {
            Ok(raw) => {
                let t = decode_track(&raw, opts);
                d.tracks.push(t.report);
                d.sectors.extend(t.sectors);
            }
            Err(e) => {
                d.warnings.push(format!("track {c}.{h}: {e}"));
                d.tracks
                    .push(track_report(c, h, None, 0, None, None, &[], Some(e.0)));
            }
        }
        progress(k + 1, list.len());
    }
    d
}

/// A sector image laid out from a decode.
#[derive(Debug, Clone)]
pub struct Image {
    pub geometry: Geometry,
    pub data: Vec<u8>,
    /// Good, bad and untried byte ranges covering the whole image, merged.
    pub map: Vec<MapRange>,
    /// Status of every sector slot in image order.
    pub slots: Vec<SectorStatus>,
}

/// The status of a byte range of the image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MapStatus {
    Good,
    Bad,
    Untried,
}

impl MapStatus {
    fn of(s: SectorStatus) -> MapStatus {
        match s {
            SectorStatus::Good | SectorStatus::Voted => MapStatus::Good,
            SectorStatus::Untried => MapStatus::Untried,
            _ => MapStatus::Bad,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct MapRange {
    pub pos: u64,
    pub size: u64,
    pub status: MapStatus,
}

/// The layout chosen for the image.
#[derive(Debug, Clone, Serialize)]
pub struct Layout {
    pub name: String,
    pub encoding: Encoding,
    pub geometry: Geometry,
    pub order: SectorOrder,
}

fn mode<T: Ord + Copy>(it: impl Iterator<Item = T>) -> Option<T> {
    let mut m: BTreeMap<T, usize> = BTreeMap::new();
    for x in it {
        *m.entry(x).or_default() += 1;
    }
    // Highest count; ties go to the larger value.
    m.into_iter().max_by_key(|&(k, n)| (n, k)).map(|(k, _)| k)
}

/// Infer the layout from the sectors found.
pub fn infer_layout(d: &DiskDecode) -> Option<Layout> {
    let enc = mode(d.sectors.iter().map(|s| s.encoding))?;
    let ss: Vec<&Sector> = d.sectors.iter().filter(|s| s.encoding == enc).collect();
    let size_code = mode(ss.iter().map(|s| s.size_code))?;
    let mut per_track: BTreeMap<(u8, u8), BTreeSet<u8>> = BTreeMap::new();
    for s in ss.iter().filter(|s| s.size_code == size_code) {
        per_track
            .entry((s.cyl, s.phys_head))
            .or_default()
            .insert(s.sector);
    }
    let first = mode(per_track.values().filter_map(|v| v.first().copied()))?;
    let spt = mode(
        per_track
            .values()
            .filter_map(|v| v.last().map(|&l| l.saturating_sub(first) + 1)),
    )?;
    let heads = if per_track.keys().any(|&(_, h)| h == 1) {
        2
    } else {
        1
    };
    let mut cyls = u16::from(per_track.keys().map(|&(c, _)| c).max()?) + 1;
    let size = 128u32 << size_code.min(7);
    let mut name = None;
    for k in KNOWN {
        let kg = k.geometry;
        if k.encoding == enc
            && kg.heads == heads
            && kg.sectors == spt
            && kg.size == size
            && kg.first_sector == first
            && cyls + 3 >= kg.cyls
            && cyls <= kg.cyls + 4
        {
            cyls = cyls.max(kg.cyls);
            name = Some(k.name.to_string());
            break;
        }
    }
    let geometry = Geometry {
        cyls,
        heads,
        sectors: spt,
        size,
        first_sector: first,
    };
    Some(Layout {
        name: name.unwrap_or_else(|| format!("{} {}x{}x{}x{}", enc.name(), cyls, heads, spt, size)),
        encoding: enc,
        geometry,
        order: SectorOrder::default_for(enc),
    })
}

/// Lay the sectors out in `geo`; fills in each track report's `missing`.
pub fn build_image(
    d: &mut DiskDecode,
    geo: &Geometry,
    enc: Option<Encoding>,
    order: SectorOrder,
) -> Result<Image, Error> {
    let total = geo.bytes();
    if total == 0 || total > MAX_IMAGE {
        return Err(Error::new(format!(
            "a {total}-byte image is out of range (at most {MAX_IMAGE} bytes)"
        )));
    }
    let spt = usize::from(geo.sectors);
    let size = geo.size as usize;
    let slots_n = usize::from(geo.cyls) * usize::from(geo.heads) * spt;
    let mut data = vec![0u8; total as usize];
    let mut slots = vec![SectorStatus::Missing; slots_n];
    let present: BTreeSet<(u8, u8)> = d.source_tracks.iter().copied().collect();
    // Tracks not in the input at all are untried, unless sectors of that
    // cylinder were found on another physical track.
    let found_tracks: BTreeSet<(u8, u8)> = d.sectors.iter().map(|s| (s.cyl, s.phys_head)).collect();
    for c in 0..geo.cyls {
        for h in 0..geo.heads {
            let Ok(c8) = u8::try_from(c) else { continue };
            if !present.contains(&(c8, h)) && !found_tracks.contains(&(c8, h)) {
                let base = (usize::from(c) * usize::from(geo.heads) + usize::from(h)) * spt;
                slots[base..base + spt].fill(SectorStatus::Untried);
            }
        }
    }
    let code = geo.size_code();
    let mut taken: Vec<Option<usize>> = vec![None; slots_n];
    for (i, s) in d.sectors.iter().enumerate() {
        if enc.is_some_and(|e| e != s.encoding) || s.size_code != code || s.phys_head >= geo.heads {
            continue;
        }
        let Some(r) = s.sector.checked_sub(geo.first_sector).map(usize::from) else {
            continue;
        };
        if r >= spt || u16::from(s.cyl) >= geo.cyls {
            continue;
        }
        let r = order.map(r).min(spt - 1);
        let slot =
            (usize::from(s.cyl) * usize::from(geo.heads) + usize::from(s.phys_head)) * spt + r;
        let better = match taken[slot] {
            None => true,
            Some(j) => s.status < d.sectors[j].status,
        };
        if better {
            taken[slot] = Some(i);
            slots[slot] = s.status;
            data[slot * size..(slot + 1) * size].copy_from_slice(&s.data[..size]);
        }
    }
    // Missing sectors per physical track (of the cylinder its IDs name).
    for t in &mut d.tracks {
        let ids_cyl = mode(
            d.sectors
                .iter()
                .filter(|s| s.phys_cyl == t.cyl && s.phys_head == t.head)
                .map(|s| s.cyl),
        )
        .unwrap_or(t.cyl);
        if u16::from(ids_cyl) < geo.cyls && t.head < geo.heads {
            let base = (usize::from(ids_cyl) * usize::from(geo.heads) + usize::from(t.head)) * spt;
            let mine = (0..spt)
                .filter(|&r| {
                    taken[base + r].is_some_and(|j| {
                        d.sectors[j].phys_cyl == t.cyl && d.sectors[j].phys_head == t.head
                    })
                })
                .count();
            let elsewhere = (0..spt).filter(|&r| taken[base + r].is_some()).count() - mine;
            t.missing = spt.saturating_sub(mine + elsewhere);
        }
    }
    let mut map: Vec<MapRange> = Vec::new();
    for (i, st) in slots.iter().enumerate() {
        let status = MapStatus::of(*st);
        let pos = (i * size) as u64;
        match map.last_mut() {
            Some(m) if m.status == status && m.pos + m.size == pos => m.size += size as u64,
            _ => map.push(MapRange {
                pos,
                size: size as u64,
                status,
            }),
        }
    }
    Ok(Image {
        geometry: *geo,
        data,
        map,
        slots,
    })
}

/// Counts over the sector slots of an image.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Totals {
    pub sectors: usize,
    pub good: usize,
    pub voted: usize,
    pub weak: usize,
    pub bad: usize,
    pub no_data: usize,
    pub missing: usize,
    pub untried: usize,
    pub bytes_good: u64,
    pub bytes_bad: u64,
    pub bytes_untried: u64,
}

impl Totals {
    pub fn of(img: &Image) -> Totals {
        let mut t = Totals {
            sectors: img.slots.len(),
            ..Default::default()
        };
        for s in &img.slots {
            match s {
                SectorStatus::Good => t.good += 1,
                SectorStatus::Voted => t.voted += 1,
                SectorStatus::Weak => t.weak += 1,
                SectorStatus::Bad => t.bad += 1,
                SectorStatus::NoData => t.no_data += 1,
                SectorStatus::Missing => t.missing += 1,
                SectorStatus::Untried => t.untried += 1,
            }
        }
        for m in &img.map {
            match m.status {
                MapStatus::Good => t.bytes_good += m.size,
                MapStatus::Bad => t.bytes_bad += m.size,
                MapStatus::Untried => t.bytes_untried += m.size,
            }
        }
        t
    }
}

/// The serialisable summary of a decode.
#[derive(Debug, Clone, Serialize)]
pub struct DiskReport {
    pub input_format: String,
    pub details: BTreeMap<String, String>,
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layout: Option<Layout>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub totals: Option<Totals>,
    /// Sectors found that the layout has no place for.
    pub extra_sectors: usize,
    pub tracks: Vec<TrackReport>,
    pub complete: bool,
}

/// Decode result plus layout and image: what the commands need.
#[derive(Debug, Clone)]
pub struct Decoded {
    pub disk: DiskDecode,
    pub layout: Option<Layout>,
    pub image: Option<Image>,
}

impl Decoded {
    /// Infer (or take) the layout and build the image.
    pub fn new(mut disk: DiskDecode, opts: &DecodeOptions) -> Result<Decoded, Error> {
        let layout = match opts.geometry {
            Some(geo) => {
                let enc = opts
                    .encoding
                    .or_else(|| mode(disk.sectors.iter().map(|s| s.encoding)))
                    .unwrap_or(Encoding::IbmMfm);
                let name = KNOWN
                    .iter()
                    .find(|k| k.geometry == geo && k.encoding == enc)
                    .map(|k| k.name.to_string())
                    .unwrap_or_else(|| {
                        format!(
                            "{} {}x{}x{}x{}",
                            enc.name(),
                            geo.cyls,
                            geo.heads,
                            geo.sectors,
                            geo.size
                        )
                    });
                Some(Layout {
                    name,
                    encoding: enc,
                    geometry: geo,
                    order: SectorOrder::default_for(enc),
                })
            }
            None => infer_layout(&disk),
        };
        let layout = layout.map(|mut l| {
            if let Some(o) = opts.order {
                l.order = o;
            }
            if l.order == SectorOrder::ProDos && l.name.starts_with("Apple II DOS") {
                l.name = "Apple II ProDOS 140K (.po)".into();
            }
            l
        });
        let image = match &layout {
            Some(l) => Some(build_image(
                &mut disk,
                &l.geometry,
                Some(l.encoding),
                l.order,
            )?),
            None => None,
        };
        Ok(Decoded {
            disk,
            layout,
            image,
        })
    }

    pub fn report(&self) -> DiskReport {
        let extra = match &self.image {
            Some(img) => {
                let g = img.geometry;
                let code = g.size_code();
                self.disk
                    .sectors
                    .iter()
                    .filter(|s| {
                        self.layout
                            .as_ref()
                            .is_some_and(|l| l.encoding != s.encoding)
                            || s.size_code != code
                            || s.phys_head >= g.heads
                            || u16::from(s.cyl) >= g.cyls
                            || s.sector < g.first_sector
                            || usize::from(s.sector - g.first_sector) >= usize::from(g.sectors)
                    })
                    .count()
            }
            None => self.disk.sectors.len(),
        };
        DiskReport {
            input_format: self.disk.input_format.clone(),
            details: self.disk.details.iter().cloned().collect(),
            warnings: self.disk.warnings.clone(),
            layout: self.layout.clone(),
            totals: self.image.as_ref().map(Totals::of),
            extra_sectors: extra,
            tracks: self.disk.tracks.clone(),
            complete: self.disk.complete,
        }
    }
}
