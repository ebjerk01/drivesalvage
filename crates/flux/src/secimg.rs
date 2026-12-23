// SPDX-License-Identifier: GPL-3.0-or-later
//! Sector images made by other tools (IMD, TD0), as decoded sectors.
//!
//! Provenance: original code (shared types and the conversion to the
//! decode result that [`crate::disk`] lays out).

use std::collections::BTreeMap;

use crate::disk::{DiskDecode, TrackReport};
use crate::track::Encoding;
use crate::vote::{Sector, SectorStatus};

/// One sector as the image records it.
#[derive(Debug, Clone)]
pub struct SecRecord {
    pub cyl: u8,
    pub head: u8,
    pub sector: u8,
    pub size_code: u8,
    /// Good, Bad (the imaging tool saw a CRC error) or NoData.
    pub status: SectorStatus,
    pub deleted: bool,
    pub data: Vec<u8>,
}

/// One track as the image records it.
#[derive(Debug, Clone)]
pub struct SecTrack {
    pub cyl: u8,
    pub head: u8,
    pub encoding: Encoding,
    pub rate_kbps: Option<f64>,
    pub sectors: Vec<SecRecord>,
}

/// A whole sector image.
#[derive(Debug, Clone, Default)]
pub struct SectorImage {
    pub format_name: &'static str,
    pub details: Vec<(String, String)>,
    pub warnings: Vec<String>,
    pub tracks: Vec<SecTrack>,
}

impl SectorImage {
    /// The image as a decode result (one "revolution" per track).
    pub fn to_decode(&self) -> DiskDecode {
        let mut d = DiskDecode {
            input_format: self.format_name.to_string(),
            details: self.details.clone(),
            warnings: self.warnings.clone(),
            complete: true,
            ..Default::default()
        };
        for t in &self.tracks {
            d.source_tracks.push((t.cyl, t.head));
            let mut best: BTreeMap<(u8, u8, u8, u8), Sector> = BTreeMap::new();
            for r in &t.sectors {
                let size = 128usize << r.size_code.min(7);
                let mut data = r.data.clone();
                data.resize(size, 0);
                let s = Sector {
                    encoding: t.encoding,
                    phys_cyl: t.cyl,
                    phys_head: t.head,
                    cyl: r.cyl,
                    head: r.head,
                    sector: r.sector,
                    size_code: r.size_code,
                    status: r.status,
                    data,
                    tags: Vec::new(),
                    deleted: r.deleted,
                    ids: 1,
                    copies: u32::from(r.status != SectorStatus::NoData),
                    good_copies: u32::from(r.status == SectorStatus::Good),
                    rev: (r.status == SectorStatus::Good).then_some(0),
                    weak_bits: 0,
                    conflicting: false,
                };
                let k = (r.cyl, r.head, r.sector, r.size_code);
                if best.get(&k).is_none_or(|b| s.status < b.status) {
                    best.insert(k, s);
                }
            }
            let sectors: Vec<Sector> = best.into_values().collect();
            let count = |st: SectorStatus| sectors.iter().filter(|s| s.status == st).count();
            let mut ids: Vec<u8> = sectors.iter().map(|s| s.sector).collect();
            ids.sort_unstable();
            ids.dedup();
            d.tracks.push(TrackReport {
                cyl: t.cyl,
                head: t.head,
                encoding: (!sectors.is_empty()).then_some(t.encoding),
                revolutions: 1,
                rpm: None,
                data_rate_kbps: t.rate_kbps,
                sectors: sectors.len(),
                good: count(SectorStatus::Good),
                voted: 0,
                weak: 0,
                bad: count(SectorStatus::Bad),
                no_data: count(SectorStatus::NoData),
                missing: 0,
                ids,
                note: sectors
                    .is_empty()
                    .then(|| "no sectors recorded".to_string()),
            });
            d.sectors.extend(sectors);
        }
        d
    }
}
