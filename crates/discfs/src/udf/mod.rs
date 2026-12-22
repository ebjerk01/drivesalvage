// SPDX-License-Identifier: GPL-3.0-or-later
//! UDF (ECMA-167 / OSTA UDF 1.02-2.60) reader.
//!
//! # Provenance
//!
//! Written from ECMA-167 3rd edition (June 1997), "Volume and File Structure for
//! Write-Once and Rewritable Media using Non-Sequential Recording for Information
//! Interchange", and OSTA "Universal Disk Format Specification" revisions 1.02,
//! 2.01, 2.50 and 2.60 (free PDFs from osta.org). Each submodule names the
//! clauses it uses. No UDF implementation's source code (Linux kernel udf,
//! udftools, libudfread, 7-Zip, ...) was read.
//!
//! Supported: anchors at 256 / N-256 / N, main and reserve volume descriptor
//! sequences, Type 1 maps, Type 2 metadata (with mirror fallback per sector),
//! sparable and virtual (VAT) maps, FE and EFE with strategy 4, short / long /
//! extended allocation descriptors with continuation, embedded data, FIDs, CS0
//! names, tag checksum and CRC verification. Not supported: ICB strategy 4096,
//! named streams, multiple volumes.

pub(crate) mod desc;
mod icb;
mod part;
pub(crate) mod scan;
mod tree;
mod volume;

use std::io::{Read, Seek};

use serde::Serialize;

use crate::bytes::{le16, le32, slice};
use crate::image::{DiscImage, SECTOR};
use crate::report::{Entry, Issue, Severity};

pub use volume::PartitionInfo;

const AREA: &str = "udf";

/// What the UDF descriptors say.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct UdfInfo {
    /// UDF revision from the domain identifier, e.g. `2.50`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// NSR descriptor found in the volume recognition sequence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nsr: Option<String>,
    /// Volume identifier (PVD).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume_id: Option<String>,
    /// Logical volume identifier (LVD).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logical_volume_id: Option<String>,
    /// File set identifier (FSD).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_set_id: Option<String>,
    /// Logical block size.
    pub block_size: u32,
    /// Sector of the anchor used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor_sector: Option<u64>,
    /// Partition maps.
    pub partitions: Vec<PartitionInfo>,
    /// Metadata sectors read from the metadata mirror because the main copy
    /// was not rescued.
    pub mirror_reads: u64,
}

/// The UDF side of a disc.
#[derive(Debug, Clone, Default)]
pub struct UdfVolume {
    /// Descriptor summary.
    pub info: UdfInfo,
    /// The file tree, when the root directory could be read.
    pub tree: Option<Vec<Entry>>,
    /// Problems found.
    pub issues: Vec<Issue>,
}

/// Read the UDF side. `nsr` is the NSR identifier found by the volume recognition
/// sequence scan, if any; UDF is expected when there is one (see [`read_with`]).
/// `None` when there is no sign of UDF.
pub fn read<R: Read + Seek>(img: &mut DiscImage<R>, nsr: Option<&str>) -> Option<UdfVolume> {
    read_with(img, nsr, nsr.is_some())
}

/// Read the UDF side. `expected`: the volume recognition sequence announces UDF
/// (ECMA-167 2/9: `BEA01`, `NSR02` / `NSR03`, `TEA01`) or the caller asks for
/// the UDF view. A missing or unreadable anchor is reported only then; on an
/// ISO 9660-only disc the anchor positions hold file data (or lie past the end
/// of a small image), which says nothing about damage. An anchor that is found
/// is used either way (it may outlive a damaged recognition sequence).
pub fn read_with<R: Read + Seek>(
    img: &mut DiscImage<R>,
    nsr: Option<&str>,
    expected: bool,
) -> Option<UdfVolume> {
    let mut v = UdfVolume::default();
    v.info.nsr = nsr.map(str::to_string);
    let anchor = volume::find_anchor(img, expected, &mut v.issues);
    let Some(anchor) = anchor else {
        return expected.then_some(v);
    };
    v.info.anchor_sector = Some(anchor.sector);
    let vds = volume::read_sequences(img, &anchor, &mut v.issues);
    if let Some((_, pvd)) = &vds.pvd {
        v.info.volume_id = slice(pvd, 24, 32).and_then(desc::dstring);
    }
    let Some((_, lvd_raw, lvd_sector)) = &vds.lvd else {
        v.issues.push(Issue::new(
            Severity::Error,
            AREA,
            None,
            "no readable logical volume descriptor; the UDF file tree cannot be found",
        ));
        return Some(v);
    };
    let lvd = volume::parse_lvd(lvd_raw);
    v.info.logical_volume_id = lvd.id.clone();
    v.info.block_size = lvd.block_size;
    if lvd.domain == "*OSTA UDF Compliant" {
        v.info.revision = Some(format!(
            "{:x}.{:02x}",
            lvd.revision >> 8,
            lvd.revision & 0xFF
        ));
    } else {
        v.issues.push(Issue::new(
            Severity::Warning,
            AREA,
            Some(*lvd_sector),
            format!(
                "domain identifier is '{}', not *OSTA UDF Compliant",
                lvd.domain
            ),
        ));
    }
    if !lvd.block_size.is_power_of_two() || !(512..=65536).contains(&lvd.block_size) {
        v.issues.push(Issue::new(
            Severity::Error,
            AREA,
            Some(*lvd_sector),
            format!("logical block size {} is invalid", lvd.block_size),
        ));
        return Some(v);
    }
    if u64::from(lvd.block_size) != SECTOR {
        v.issues.push(Issue::new(
            Severity::Info,
            AREA,
            Some(*lvd_sector),
            format!(
                "logical block size {} differs from the sector size",
                lvd.block_size
            ),
        ));
    }
    let (parts, infos) = volume::build_partitions(img, &lvd, &vds, &mut v.issues);
    v.info.partitions = infos;

    // File set descriptor (4/14.1).
    let (fsd_pref, fsd_lbn) = lvd.fsd;
    let fsd = parts
        .read(img, fsd_pref, fsd_lbn, parts.bs)
        .map_err(|e| e.to_string())
        .and_then(|(b, _)| {
            desc::check_tag(&b, &[desc::TAG_FSD])
                .map(|_| b)
                .map_err(|e| e.to_string())
        });
    let fsd = match fsd {
        Ok(b) => b,
        Err(e) => {
            v.issues.push(Issue::new(
                Severity::Error,
                AREA,
                parts
                    .locate(fsd_pref, fsd_lbn, 1)
                    .ok()
                    .and_then(|r| r.first().map(|x| x.0 / SECTOR)),
                format!("file set descriptor: {e}; the UDF file tree cannot be found"),
            ));
            v.info.mirror_reads = parts.mirror_reads.get();
            return Some(v);
        }
    };
    v.info.file_set_id = slice(&fsd, 304, 32).and_then(desc::dstring);
    let root = (le16(&fsd, 408).unwrap_or(0), le32(&fsd, 404).unwrap_or(0));
    let mut w = tree::Walk::new(img, &parts);
    let ok = w.run(root);
    v.issues.append(&mut w.issues);
    if ok {
        v.tree = Some(w.entries);
    }
    v.info.mirror_reads = parts.mirror_reads.get();
    if v.info.mirror_reads > 0 {
        v.issues.push(Issue::new(
            Severity::Warning,
            AREA,
            None,
            format!(
                "{} metadata sector(s) were not rescued and were read from the metadata \
                 mirror instead",
                v.info.mirror_reads
            ),
        ));
    }
    Some(v)
}
