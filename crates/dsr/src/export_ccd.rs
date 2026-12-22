// SPDX-License-Identifier: GPL-3.0-or-later
//! CloneCD export: `.ccd` control file and `.img` main channel (2352 bytes per
//! sector, sector `n` = LBA `n`, from LBA 0 to the last lead-out, the gaps
//! between sessions included), with a GNU ddrescue mapfile of the IMG.
//!
//! The TOC is the drive's raw TOC (READ TOC format 0010b, kept in the
//! project's layout by `optical read --project`) when it was recorded: every
//! entry, B0h/C0h and the lead-in times included. Otherwise it is synthesized
//! from the layout (A0h/A1h/A2h and one entry per track for each session) and
//! the report says so.
//!
//! Provenance: our own design over `drivesalvage-formats::ccd` (written from
//! public descriptions of the CloneCD format); MMC-6 Table 483 for the raw TOC.

use std::io::{BufWriter, Write};

use drivesalvage_cdsector::SECTOR_SIZE;
use drivesalvage_formats::layout::TocEntry;
use drivesalvage_formats::{ccd, DiscLayout, DiscType, Extent, ExtentData, ImageFile};
use drivesalvage_image::BlockStatus;
use serde_json::Value;

use crate::error::{io_err, Error, Result};
use crate::export::{finish, mapfile_of, Created, ExportKind, ExportPaths, ExportReport};
use crate::fsutil::{create_new, write_new};
use crate::manifest::Resolved;
use crate::project::Project;

/// The raw TOC entries kept in a layout's `raw.raw_toc` (as `optical read`
/// records them). `None` when absent or malformed (every field must be a byte).
pub fn toc_from_raw(raw: Option<&Value>) -> Option<Vec<TocEntry>> {
    let entries = raw?.get("raw_toc")?.get("entries")?.as_array()?;
    let byte = |e: &Value, k: &str| -> Option<u8> { u8::try_from(e.get(k)?.as_u64()?).ok() };
    let mut out = Vec::with_capacity(entries.len());
    for e in entries {
        out.push(TocEntry {
            session: byte(e, "session")?,
            point: byte(e, "point")?,
            adr: byte(e, "adr")?,
            control: byte(e, "control")?,
            track_no: byte(e, "tno")?,
            amin: byte(e, "min")?,
            asec: byte(e, "sec")?,
            aframe: byte(e, "frame")?,
            zero: byte(e, "zero")?,
            pmin: byte(e, "pmin")?,
            psec: byte(e, "psec")?,
            pframe: byte(e, "pframe")?,
        });
    }
    (!out.is_empty() && out.len() <= 4096).then_some(out)
}

impl Project {
    pub(crate) fn export_ccd(&self, r: &Resolved, paths: &ExportPaths) -> Result<ExportReport> {
        if r.sector_size as usize != SECTOR_SIZE {
            return Err(Error::Invalid(format!(
                "CloneCD needs raw 2352-byte sectors; the project has {}-byte sectors (export \
                 --format image or user-data instead)",
                r.sector_size
            )));
        }
        let statuses = self.resolved_statuses(r)?;
        let first_mode = self.first_data_mode(r, &statuses)?;
        let tracks = self.cue_tracks(r, first_mode)?;
        let hi = tracks[tracks.len() - 1].end;
        if tracks[0].first < 0 || r.first_lba > 0 || r.end_lba < hi {
            return Err(Error::Invalid(format!(
                "a CloneCD image covers LBA 0..{hi}; the resolved image covers {}..{}. Merge \
                 with --range 0..{hi}",
                r.first_lba, r.end_lba
            )));
        }
        let img = paths.image.with_extension("img");
        if img == paths.image || img == paths.mapfile {
            return Err(Error::Invalid(
                "the ccd, IMG and mapfile paths must differ (give the .ccd path)".into(),
            ));
        }
        let img_name = img
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or_else(|| Error::Invalid("the ccd path has no file name".into()))?;
        let extents = tracks
            .iter()
            .enumerate()
            .map(|(i, t)| Extent {
                start: t.first,
                sectors: (t.end - t.first) as u64,
                track: i,
                data: ExtentData::Stored {
                    file: 0,
                    offset: t.first as u64 * SECTOR_SIZE as u64,
                },
            })
            .collect();
        let layout_m = self.manifest().layout.clone();
        let mut layout = DiscLayout {
            files: vec![ImageFile::binary(
                &img_name,
                img.clone(),
                hi as u64 * SECTOR_SIZE as u64,
            )],
            tracks,
            extents,
            ..DiscLayout::default()
        };
        crate::export::apply_codes(layout_m.as_ref(), &mut layout);
        layout.rebuild_sessions(&[]);
        if let Some(l) = &layout_m {
            for s in &mut layout.sessions {
                if let Some(ms) = l.sessions.iter().find(|m| m.number == s.number) {
                    if let Some(t) = ms.disc_type.and_then(DiscType::from_code) {
                        s.disc_type = t;
                    }
                }
            }
        }
        let raw_toc = toc_from_raw(layout_m.as_ref().and_then(|l| l.raw.as_ref()));
        let from_drive = raw_toc.is_some();
        layout.toc = raw_toc.unwrap_or_default();
        let (file, notes) = ccd::from_layout(&layout)
            .map_err(|e| Error::Invalid(format!("cannot write a CloneCD control file: {e}")))?;
        let text = ccd::to_text(&file);

        let mut created = Created(Vec::new(), false);
        let f = create_new(&img)?;
        created.0.push(img.clone());
        let mut w = BufWriter::with_capacity(1 << 20, f);
        let skip = (0 - r.first_lba) as u64;
        let n = hi as u64;
        self.each_resolved_sector(r, |i, s| {
            if i >= skip && i < skip + n {
                w.write_all(s)
                    .map_err(io_err(format!("cannot write {}", img.display())))?;
            }
            Ok(())
        })?;
        finish(w, &img)?;
        write_new(&paths.image, text.as_bytes())?;
        created.0.push(paths.image.clone());
        let img_status: Vec<BlockStatus> = statuses[skip as usize..(skip + n) as usize].to_vec();
        let map = mapfile_of(
            &img_status,
            SECTOR_SIZE as u64,
            0,
            "IMG of the CloneCD image",
        );
        write_new(&paths.mapfile, map.to_canonical_string().as_bytes())?;
        created.0.push(paths.mapfile.clone());
        let mut rep = self.base_report(ExportKind::Ccd, r);
        rep.first_lba = 0;
        rep.sectors = n;
        rep.not_recovered = img_status
            .iter()
            .filter(|s| **s != BlockStatus::Finished)
            .count() as u64;
        if !from_drive {
            rep.dropped.extend(notes);
        }
        rep.dropped.push(
            "subchannel (.sub): not recorded by the reads; readers generate it from the TOC".into(),
        );
        if r.first_lba < 0 || r.end_lba > hi {
            rep.dropped.push(format!(
                "resolved sectors outside LBA 0..{hi} (LBA {}..0 and {hi}..{})",
                r.first_lba, r.end_lba
            ));
        }
        if layout_m.is_none() {
            rep.dropped
                .push("track structure (no TOC recorded: one data track assumed)".into());
        }
        rep.outputs = vec![
            paths.image.display().to_string(),
            img.display().to_string(),
            paths.mapfile.display().to_string(),
        ];
        created.1 = true;
        Ok(rep)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn raw_toc_entries_are_read_and_hostile_ones_refused() {
        let e = json!({"session": 2, "adr": 1, "control": 4, "tno": 0, "point": 0xb0,
            "min": 3, "sec": 4, "frame": 5, "zero": 0, "pmin": 79, "psec": 59, "pframe": 74});
        let v = json!({"raw_toc": {"first_session": 1, "last_session": 2, "entries": [e]}});
        let t = toc_from_raw(Some(&v)).unwrap();
        assert_eq!(
            (t[0].session, t[0].point, t[0].amin, t[0].pframe),
            (2, 0xb0, 3, 74)
        );
        assert!(toc_from_raw(None).is_none());
        let text = v.to_string();
        // Truncations and bit flips never panic; a non-byte field is refused.
        for n in 0..text.len() {
            if let Ok(x) = serde_json::from_str::<Value>(&text[..n]) {
                let _ = toc_from_raw(Some(&x));
            }
            for bit in 0..7 {
                let mut b = text.clone().into_bytes();
                b[n] ^= 1 << bit;
                if let Ok(x) = serde_json::from_slice::<Value>(&b) {
                    let _ = toc_from_raw(Some(&x));
                }
            }
        }
        let bad = json!({"raw_toc": {"entries": [{"session": 300}]}});
        assert!(toc_from_raw(Some(&bad)).is_none());
        let empty = json!({"raw_toc": {"entries": []}});
        assert!(toc_from_raw(Some(&empty)).is_none());
    }
}
