// SPDX-License-Identifier: GPL-3.0-or-later
//! UDF volume structure: anchor, volume descriptor sequence, partition maps.
//!
//! # Provenance
//!
//! Written from ECMA-167 3rd edition and OSTA UDF 2.60:
//! - 3/8.4.2.1 anchor points at sector 256, N - 256 and N (the last sector);
//! - 3/10.2 AVDP (main and reserve VDS extents), 3/7.1 extent_ad;
//! - 3/8.4.2 / 3/8.4.3 the volume descriptor sequence, prevailing descriptors
//!   (highest volume descriptor sequence number), 3/10.3 volume descriptor
//!   pointer, 3/10.9 terminating descriptor;
//! - 3/10.1 PVD, 3/10.5 PD, 3/10.6 LVD field positions; 3/10.7.2 Type 1 and
//!   3/10.7.3 Type 2 partition maps;
//! - UDF 2.2.4.4 domain identifier `*OSTA UDF Compliant` and revision suffix;
//! - UDF 2.2.8 virtual partition map and 2.2.11 VAT (2.00+: header length,
//!   entries; 1.50: entries then `*UDF Virtual Alloc Tbl` regid and the previous
//!   VAT location), 6.13 (the VAT ICB is in the last recorded sector);
//! - UDF 2.2.9 sparable partition map and 2.2.12 sparing table;
//! - UDF 2.2.10 metadata partition map, 2.2.13 metadata files (file types 250,
//!   251, 252).
//!
//! No UDF implementation's source code was read.

use std::collections::BTreeMap;
use std::io::{Read, Seek};

use crate::bytes::{le16, le32, slice, u8_at};
use crate::image::{DiscImage, ReadError, SECTOR};
use crate::report::{ExtentKind, Issue, Severity};

use super::desc::{
    check_tag, dstring, regid_ident, TagError, TAG_AVDP, TAG_LVD, TAG_PD, TAG_PVD, TAG_TD, TAG_VDP,
};
use super::icb::{file_map, parse_icb, FT_VAT};
use super::part::{Kind, Map, Partitions, Run};

const AREA: &str = "udf";
/// Most sectors read from one volume descriptor sequence.
const MAX_VDS_SECTORS: u64 = 256;
/// How far back from the end of the image to look for the VAT.
const VAT_SEARCH: u64 = 32;

/// An anchor: where the volume descriptor sequences are.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Anchor {
    pub sector: u64,
    pub main: (u32, u32),
    pub reserve: (u32, u32),
}

/// Find a readable anchor volume descriptor pointer. Problems with the anchor
/// positions are reported only when UDF is `expected`; otherwise they are
/// ordinary file data or lie outside a small image.
pub(crate) fn find_anchor<R: Read + Seek>(
    img: &mut DiscImage<R>,
    expected: bool,
    issues: &mut Vec<Issue>,
) -> Option<Anchor> {
    let n = img.sectors();
    let mut cands = vec![256u64];
    if n > 512 {
        cands.push(n - 256);
    }
    if n > 257 {
        cands.push(n - 1);
    }
    let mut notes = Vec::new();
    for s in cands {
        let b = match img.read_sectors(s, 1) {
            Ok(b) => b,
            Err(e) => {
                notes.push(Issue::new(
                    Severity::Error,
                    AREA,
                    Some(s),
                    format!("anchor volume descriptor pointer at sector {s}: {e}"),
                ));
                continue;
            }
        };
        match check_tag(&b, &[TAG_AVDP]) {
            Ok(t) => {
                if u64::from(t.location) != s {
                    issues.push(Issue::new(
                        Severity::Warning,
                        AREA,
                        Some(s),
                        format!(
                            "anchor at sector {s} says it is at sector {} (wrong image offset?)",
                            t.location
                        ),
                    ));
                }
                let a = Anchor {
                    sector: s,
                    main: (le32(&b, 16).unwrap_or(0), le32(&b, 20).unwrap_or(0)),
                    reserve: (le32(&b, 24).unwrap_or(0), le32(&b, 28).unwrap_or(0)),
                };
                // UDF is evidently present: earlier anchor problems count.
                if !expected {
                    issues.push(Issue::new(
                        Severity::Warning,
                        AREA,
                        Some(s),
                        format!(
                            "UDF anchor found at sector {s} although the volume recognition \
                             sequence (as far as readable) does not announce UDF"
                        ),
                    ));
                }
                if s != 256 || !notes.is_empty() {
                    issues.append(&mut notes);
                    issues.push(Issue::new(
                        Severity::Warning,
                        AREA,
                        Some(s),
                        format!("using the anchor at sector {s}"),
                    ));
                }
                return Some(a);
            }
            Err(TagError::Corrupt(m)) => notes.push(Issue::new(
                Severity::Error,
                AREA,
                Some(s),
                format!("anchor at sector {s}: {m}"),
            )),
            Err(TagError::Absent(_)) => {}
        }
    }
    if expected {
        issues.append(&mut notes);
        issues.push(Issue::new(
            Severity::Error,
            AREA,
            Some(256),
            "no readable UDF anchor volume descriptor pointer (sector 256, N-256, N)",
        ));
    }
    None
}

/// Prevailing descriptors of one sequence.
#[derive(Debug, Clone, Default)]
pub(crate) struct Vds {
    pub pvd: Option<(u32, Vec<u8>)>,
    pub lvd: Option<(u32, Vec<u8>, u64)>,
    pub pds: Vec<(u32, Vec<u8>, u64)>,
}

impl Vds {
    fn complete(&self) -> bool {
        self.pvd.is_some() && self.lvd.is_some() && !self.pds.is_empty()
    }

    fn merge(&mut self, other: Vds) {
        if self.pvd.is_none() {
            self.pvd = other.pvd;
        }
        if self.lvd.is_none() {
            self.lvd = other.lvd;
        }
        for pd in other.pds {
            let num = le16(&pd.1, 22);
            if !self.pds.iter().any(|p| le16(&p.1, 22) == num) {
                self.pds.push(pd);
            }
        }
    }
}

/// Read one volume descriptor sequence.
pub(crate) fn read_vds<R: Read + Seek>(
    img: &mut DiscImage<R>,
    extent: (u32, u32),
    label: &str,
    issues: &mut Vec<Issue>,
) -> Vds {
    let mut v = Vds::default();
    let (len, loc) = extent;
    let mut s = u64::from(loc);
    let mut end = s + (u64::from(len) / SECTOR).min(MAX_VDS_SECTORS);
    let mut hops = 0;
    let mut read = 0;
    if end == s {
        issues.push(Issue::new(
            Severity::Error,
            AREA,
            Some(s),
            format!("{label} volume descriptor sequence extent is empty"),
        ));
    }
    while s < end && read < MAX_VDS_SECTORS {
        read += 1;
        let b = match img.read_sectors(s, 1) {
            Ok(b) => b,
            Err(e) => {
                issues.push(Issue::new(
                    Severity::Error,
                    AREA,
                    Some(s),
                    format!("{label} volume descriptor sequence: sector {s} {e}"),
                ));
                if !matches!(e, ReadError::Bad(_)) {
                    break;
                }
                s += 1;
                continue;
            }
        };
        match check_tag(&b, &[TAG_PVD, TAG_VDP, 4, TAG_PD, TAG_LVD, 7, TAG_TD]) {
            Ok(t) => {
                if u64::from(t.location) != s {
                    issues.push(Issue::new(
                        Severity::Warning,
                        AREA,
                        Some(s),
                        format!("descriptor at sector {s} has tag location {}", t.location),
                    ));
                }
                let vdsn = le32(&b, 16).unwrap_or(0);
                match t.id {
                    TAG_PVD => {
                        if v.pvd.as_ref().is_none_or(|p| vdsn >= p.0) {
                            v.pvd = Some((vdsn, b));
                        }
                    }
                    TAG_LVD => {
                        if v.lvd.as_ref().is_none_or(|p| vdsn >= p.0) {
                            v.lvd = Some((vdsn, b, s));
                        }
                    }
                    TAG_PD => {
                        let num = le16(&b, 22);
                        match v.pds.iter_mut().find(|p| le16(&p.1, 22) == num) {
                            Some(p) if vdsn >= p.0 => *p = (vdsn, b, s),
                            Some(_) => {}
                            None => v.pds.push((vdsn, b, s)),
                        }
                    }
                    TAG_VDP => {
                        hops += 1;
                        let (nl, nloc) = (le32(&b, 20).unwrap_or(0), le32(&b, 24).unwrap_or(0));
                        if hops > 16 || nl == 0 {
                            break;
                        }
                        s = u64::from(nloc);
                        end = s + (u64::from(nl) / SECTOR).min(MAX_VDS_SECTORS);
                        continue;
                    }
                    TAG_TD => break,
                    _ => {}
                }
            }
            Err(TagError::Absent(0)) => break,
            Err(TagError::Absent(id)) => issues.push(Issue::new(
                Severity::Warning,
                AREA,
                Some(s),
                format!("{label} volume descriptor sequence: unexpected tag {id} at sector {s}"),
            )),
            Err(TagError::Corrupt(m)) => issues.push(Issue::new(
                Severity::Error,
                AREA,
                Some(s),
                format!("{label} volume descriptor sequence: sector {s}: {m}"),
            )),
        }
        s += 1;
    }
    v
}

/// Read the main sequence, and the reserve one where the main lacks something.
pub(crate) fn read_sequences<R: Read + Seek>(
    img: &mut DiscImage<R>,
    a: &Anchor,
    issues: &mut Vec<Issue>,
) -> Vds {
    let mut v = read_vds(img, a.main, "main", issues);
    if !v.complete() {
        let r = read_vds(img, a.reserve, "reserve", issues);
        let had = (v.pvd.is_some(), v.lvd.is_some(), v.pds.len());
        v.merge(r);
        if had != (v.pvd.is_some(), v.lvd.is_some(), v.pds.len()) {
            issues.push(Issue::new(
                Severity::Warning,
                AREA,
                Some(u64::from(a.reserve.1)),
                "used descriptors from the reserve volume descriptor sequence",
            ));
        }
    }
    v
}

/// A partition map as recorded.
#[derive(Debug, Clone)]
pub(crate) enum RawMap {
    Type1 {
        part: u16,
    },
    Type2 {
        ident: String,
        part: u16,
        body: Vec<u8>,
    },
    Bad(String),
}

/// What the logical volume descriptor says.
#[derive(Debug, Clone)]
pub(crate) struct Lvd {
    pub block_size: u32,
    pub id: Option<String>,
    pub domain: String,
    pub revision: u16,
    pub fsd: (u16, u32),
    pub maps: Vec<RawMap>,
}

pub(crate) fn parse_lvd(b: &[u8]) -> Lvd {
    let n = le32(b, 268).unwrap_or(0);
    let mt_len = le32(b, 264).unwrap_or(0) as usize;
    let mut maps = Vec::new();
    let mut o = 440usize;
    let end = 440usize.saturating_add(mt_len).min(b.len());
    for _ in 0..n.min(64) {
        let (Some(ty), Some(len)) = (u8_at(b, o), u8_at(b, o + 1)) else {
            maps.push(RawMap::Bad("partition map table truncated".into()));
            break;
        };
        let len = usize::from(len);
        if len < 2 || o + len > end {
            maps.push(RawMap::Bad(format!(
                "partition map of length {len} is invalid"
            )));
            break;
        }
        let m = &b[o..o + len];
        maps.push(match (ty, len) {
            (1, 6) => RawMap::Type1 {
                part: le16(m, 4).unwrap_or(0),
            },
            (2, 64) => RawMap::Type2 {
                ident: regid_ident(slice(m, 4, 32).unwrap_or(&[])),
                part: le16(m, 38).unwrap_or(0),
                body: m.to_vec(),
            },
            _ => RawMap::Bad(format!(
                "partition map type {ty} of length {len} is unknown"
            )),
        });
        o += len;
    }
    Lvd {
        block_size: le32(b, 212).unwrap_or(0),
        id: slice(b, 84, 128).and_then(dstring),
        domain: regid_ident(slice(b, 216, 32).unwrap_or(&[])),
        revision: le16(b, 216 + 24).unwrap_or(0),
        fsd: (le16(b, 248 + 8).unwrap_or(0), le32(b, 248 + 4).unwrap_or(0)),
        maps,
    }
}

/// Public description of one partition map.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PartitionInfo {
    /// Partition reference number (index in the map table).
    pub reference: u16,
    /// Partition number.
    pub number: u16,
    /// `physical`, `sparable`, `virtual`, `metadata`, or `unusable: why`.
    pub kind: String,
    /// First sector of the physical partition.
    pub start_sector: u64,
    /// Sectors in the physical partition.
    pub sectors: u64,
}

/// Build the partition maps, loading sparing tables, the VAT and metadata files.
pub(crate) fn build_partitions<R: Read + Seek>(
    img: &mut DiscImage<R>,
    lvd: &Lvd,
    vds: &Vds,
    issues: &mut Vec<Issue>,
) -> (Partitions, Vec<PartitionInfo>) {
    let bs = u64::from(lvd.block_size);
    let pd = |num: u16| -> Option<(u64, u64)> {
        vds.pds
            .iter()
            .find(|p| le16(&p.1, 22) == Some(num))
            .map(|p| {
                (
                    u64::from(le32(&p.1, 188).unwrap_or(0)),
                    u64::from(le32(&p.1, 192).unwrap_or(0)),
                )
            })
    };
    let mut maps = Vec::new();
    let mut infos = Vec::new();
    for (i, raw) in lvd.maps.iter().enumerate() {
        let (number, kind) = match raw {
            RawMap::Bad(m) => (0, Kind::Unusable(m.clone())),
            RawMap::Type1 { part } => (*part, Kind::Physical),
            RawMap::Type2 { ident, part, body } => (
                *part,
                match ident.as_str() {
                    "*UDF Sparable Partition" => Kind::Sparable {
                        packet: u32::from(le16(body, 40).unwrap_or(32)),
                        table: BTreeMap::new(),
                    },
                    "*UDF Virtual Partition" => Kind::Virtual { vat: Vec::new() },
                    "*UDF Metadata Partition" => Kind::Metadata {
                        main: None,
                        mirror: None,
                    },
                    other => Kind::Unusable(format!("unsupported partition map '{other}'")),
                },
            ),
        };
        let (start, length, kind) = match pd(number) {
            Some((s, l)) => (s, l, kind),
            None => (
                0,
                0,
                Kind::Unusable(format!(
                    "partition descriptor for partition {number} is missing or unreadable"
                )),
            ),
        };
        if let Kind::Unusable(m) = &kind {
            issues.push(Issue::new(
                Severity::Error,
                AREA,
                None,
                format!("partition reference {i}: {m}"),
            ));
        }
        maps.push(Map {
            kind,
            number,
            start,
            length,
        });
    }

    // Second pass: structures that live inside the physical partition.
    for i in 0..maps.len() {
        let base = Partitions::new(
            vec![Map {
                kind: Kind::Physical,
                ..maps[i].clone()
            }],
            bs,
        );
        let body = match &lvd.maps[i] {
            RawMap::Type2 { body, .. } => body.clone(),
            _ => Vec::new(),
        };
        let new_kind = match &maps[i].kind {
            Kind::Sparable { packet, .. } => Some(load_sparing(img, *packet, &body, issues)),
            Kind::Virtual { .. } => Some(match load_vat(img, &base, maps[i].start) {
                Ok(vat) => Kind::Virtual { vat },
                Err(m) => Kind::Unusable(format!("virtual partition: {m}")),
            }),
            Kind::Metadata { .. } => Some(load_metadata(img, &base, &body, issues)),
            _ => None,
        };
        if let Some(k) = new_kind {
            if let Kind::Unusable(m) = &k {
                issues.push(Issue::new(
                    Severity::Error,
                    AREA,
                    None,
                    format!("partition reference {i}: {m}"),
                ));
            }
            maps[i].kind = k;
        }
    }
    for (i, m) in maps.iter().enumerate() {
        infos.push(PartitionInfo {
            reference: i as u16,
            number: m.number,
            kind: match &m.kind {
                Kind::Physical => "physical".into(),
                Kind::Sparable { table, .. } => {
                    format!("sparable ({} relocated packets)", table.len())
                }
                Kind::Virtual { vat } => format!("virtual (VAT, {} entries)", vat.len()),
                Kind::Metadata { main, mirror } => format!(
                    "metadata (main file {}, mirror {})",
                    if main.is_some() { "ok" } else { "unreadable" },
                    if mirror.is_some() {
                        "ok"
                    } else {
                        "unavailable"
                    }
                ),
                Kind::Unusable(m) => format!("unusable: {m}"),
            },
            start_sector: m.start,
            sectors: m.length,
        });
    }
    (Partitions::new(maps, bs), infos)
}

fn load_sparing<R: Read + Seek>(
    img: &mut DiscImage<R>,
    packet: u32,
    body: &[u8],
    issues: &mut Vec<Issue>,
) -> Kind {
    let n = u8_at(body, 42).unwrap_or(0).min(4);
    let size = u64::from(le32(body, 44).unwrap_or(0)).min(1 << 20);
    let mut errs = Vec::new();
    for k in 0..usize::from(n) {
        let Some(loc) = le32(body, 48 + 4 * k) else {
            break;
        };
        let b = match img.read_meta(u64::from(loc) * SECTOR, size.max(56)) {
            Ok(b) => b,
            Err(e) => {
                errs.push(format!("sparing table {k} at sector {loc}: {e}"));
                continue;
            }
        };
        if let Err(e) = check_tag(&b, &[0]) {
            errs.push(format!("sparing table {k} at sector {loc}: {e}"));
            continue;
        }
        if regid_ident(slice(&b, 16, 32).unwrap_or(&[])) != "*UDF Sparing Table" {
            errs.push(format!(
                "sparing table {k} at sector {loc} has a wrong identifier"
            ));
            continue;
        }
        let entries = le16(&b, 48).unwrap_or(0);
        let mut table = BTreeMap::new();
        for e in 0..usize::from(entries) {
            let (Some(orig), Some(mapped)) = (le32(&b, 56 + 8 * e), le32(&b, 60 + 8 * e)) else {
                break;
            };
            if orig < 0xFFFF_FFF0 {
                table.insert(orig, mapped);
            }
        }
        for m in errs {
            issues.push(Issue::new(Severity::Warning, AREA, None, m));
        }
        return Kind::Sparable { packet, table };
    }
    if errs.is_empty() {
        errs.push("no sparing table listed".into());
    }
    Kind::Unusable(format!("sparable partition: {}", errs.join("; ")))
}

/// Read a whole (small) file's content through its extents.
fn read_content<R: Read + Seek>(
    img: &mut DiscImage<R>,
    extents: &[crate::report::Extent],
) -> Result<Vec<u8>, String> {
    let total: u64 = extents.iter().map(|x| x.length).sum();
    if total > crate::image::MAX_METADATA_READ {
        return Err(format!("{total} bytes is too large"));
    }
    let mut out = Vec::with_capacity(total as usize);
    for x in extents {
        match x.disc_offset {
            Some(d) => out.extend(img.read_meta(d, x.length).map_err(|e| e.to_string())?),
            None => out.resize(out.len() + x.length as usize, 0),
        }
    }
    Ok(out)
}

fn load_vat<R: Read + Seek>(
    img: &mut DiscImage<R>,
    base: &Partitions,
    part_start: u64,
) -> Result<Vec<u32>, String> {
    let Some(last) = img.sectors().checked_sub(1) else {
        return Err("empty image".into());
    };
    for s in (last.saturating_sub(VAT_SEARCH)..=last).rev() {
        if s < part_start {
            break;
        }
        let Ok(b) = img.read_sectors(s, 1) else {
            continue;
        };
        let Ok(icb) = parse_icb(&b) else { continue };
        if icb.file_type != FT_VAT && icb.file_type != 0 {
            continue;
        }
        let Ok(fm) = file_map(img, base, &icb, 0, s * SECTOR) else {
            continue;
        };
        let Ok(data) = read_content(img, &fm.extents) else {
            continue;
        };
        let entries: &[u8] = if icb.file_type == FT_VAT {
            let h = usize::from(le16(&data, 0).unwrap_or(0));
            data.get(h..).unwrap_or(&[])
        } else {
            // UDF 1.50 VAT: entries, then the regid and the previous VAT location.
            let Some(n) = data.len().checked_sub(36) else {
                continue;
            };
            if regid_ident(&data[n..n + 32]) != "*UDF Virtual Alloc Tbl" {
                continue;
            }
            &data[..n]
        };
        return Ok(entries
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect());
    }
    Err(format!(
        "no VAT found in the last {} sectors of the image",
        VAT_SEARCH + 1
    ))
}

fn metadata_runs<R: Read + Seek>(
    img: &mut DiscImage<R>,
    base: &Partitions,
    lbn: u32,
    what: &str,
) -> Result<Vec<Run>, String> {
    if lbn == u32::MAX {
        return Err(format!("no {what}"));
    }
    let (b, abs) = base
        .read(img, 0, lbn, base.bs)
        .map_err(|e| format!("{what} entry: {e}"))?;
    let icb = parse_icb(&b).map_err(|e| format!("{what} entry: {e}"))?;
    let fm = file_map(img, base, &icb, 0, abs).map_err(|e| format!("{what}: {e}"))?;
    Ok(fm
        .extents
        .iter()
        .map(|x| Run {
            file_off: x.file_offset,
            abs: match x.kind {
                ExtentKind::Sparse => None,
                _ => x.disc_offset,
            },
            len: x.length,
        })
        .collect())
}

fn load_metadata<R: Read + Seek>(
    img: &mut DiscImage<R>,
    base: &Partitions,
    body: &[u8],
    issues: &mut Vec<Issue>,
) -> Kind {
    let main_loc = le32(body, 40).unwrap_or(u32::MAX);
    let mirror_loc = le32(body, 44).unwrap_or(u32::MAX);
    let main = metadata_runs(img, base, main_loc, "metadata file");
    let mirror = if mirror_loc == main_loc {
        Err("mirror is the main file".to_string())
    } else {
        metadata_runs(img, base, mirror_loc, "metadata mirror file")
    };
    match (main, mirror) {
        (Ok(m), Ok(r)) => Kind::Metadata {
            main: Some(m),
            mirror: Some(r),
        },
        (Ok(m), Err(e)) => {
            issues.push(Issue::new(Severity::Warning, AREA, None, e));
            Kind::Metadata {
                main: Some(m),
                mirror: None,
            }
        }
        (Err(e), Ok(r)) => {
            issues.push(Issue::new(
                Severity::Warning,
                AREA,
                None,
                format!("{e}; using the metadata mirror file"),
            ));
            Kind::Metadata {
                main: Some(r),
                mirror: None,
            }
        }
        (Err(a), Err(b)) => Kind::Unusable(format!("metadata partition: {a}; {b}")),
    }
}
