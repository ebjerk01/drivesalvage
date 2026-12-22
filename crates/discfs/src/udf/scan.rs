// SPDX-License-Identifier: GPL-3.0-or-later
//! Rebuilding a UDF file tree from file entries found by scanning, when the
//! anchor, the volume descriptor sequences, the file set descriptor or the
//! root directory cannot be read.
//!
//! # Provenance
//!
//! Written from ECMA-167 3rd edition: 3/7.2 descriptor tag (the tag location
//! is the entry's own logical block number in its partition, 3/7.2.8, so the
//! sector it was found at minus that number is the partition start for a
//! Type 1 partition), 4/14.9 and 4/14.17 (extended) file entries, 4/14.4 file
//! identifier descriptors (the FID with the parent flag, characteristics bit
//! 3, names the parent directory; the root's parent is itself, 4/8.6). The
//! directories are then walked with the ordinary reader ([`super::tree`]).
//!
//! Limits: only physical (Type 1) partitions are rebuilt; on discs with a
//! virtual (VAT) or metadata partition the tag locations are not physical
//! block numbers and the votes for a partition start do not agree.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Seek};

use crate::bytes::{le16, le32, u8_at};
use crate::image::{DiscImage, SECTOR};
use crate::report::{Entry, EntryKind, Issue, Severity, Source};

use super::desc::{check_tag, TAG_EFE, TAG_FE, TAG_FID};
use super::icb::{file_map, parse_icb, FT_DIR};
use super::part::{Kind, Map, Partitions};
use super::tree::Walk;
use super::AREA;

/// A file entry found at a sector: its tag location and whether it is a
/// directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Found {
    pub sector: u64,
    pub tag_location: u32,
    pub dir: bool,
}

/// Whether the sector `b` read at `sector` holds a (extended) file entry.
pub(crate) fn file_entry_at(b: &[u8], sector: u64) -> Option<Found> {
    let t = check_tag(b, &[TAG_FE, TAG_EFE]).ok()?;
    let icb = parse_icb(b).ok()?;
    Some(Found {
        sector,
        tag_location: t.location,
        dir: icb.file_type == FT_DIR,
    })
}

/// Outcome of a rebuild.
pub(crate) struct Rebuilt {
    pub entries: Vec<Entry>,
    pub issues: Vec<Issue>,
    pub partition_start: u64,
    pub directories: u64,
}

const MAX_LOST_TREES: usize = 10_000;

/// Rebuild from the file entries found.
pub(crate) fn rebuild<R: Read + Seek>(img: &mut DiscImage<R>, found: &[Found]) -> Option<Rebuilt> {
    // The partition start most entries agree on.
    let mut votes: HashMap<u64, u64> = HashMap::new();
    for f in found {
        if let Some(p) = f.sector.checked_sub(u64::from(f.tag_location)) {
            *votes.entry(p).or_default() += 1;
        }
    }
    let (&start, &n) = votes
        .iter()
        .max_by_key(|(p, n)| (**n, std::cmp::Reverse(**p)))?;
    // The entries must agree: on a virtual or metadata partition the tag
    // locations are not physical block numbers and the votes scatter.
    let all: u64 = votes.values().sum();
    if n < 2 || n * 4 < all * 3 {
        return None;
    }
    let parts = Partitions::new(
        vec![Map {
            kind: Kind::Physical,
            number: 0,
            start,
            length: img.sectors().saturating_sub(start),
        }],
        SECTOR,
    );
    // Each directory's parent, from its parent FID.
    let mut parent: BTreeMap<u32, Option<u32>> = BTreeMap::new();
    for f in found.iter().filter(|f| f.dir) {
        if f.sector.checked_sub(u64::from(f.tag_location)) != Some(start) {
            continue;
        }
        parent.insert(f.tag_location, parent_of(img, &parts, f));
    }
    let mut issues = Vec::new();
    let roots: Vec<u32> = parent
        .iter()
        .filter(|(l, p)| **p == Some(**l))
        .map(|(l, _)| *l)
        .collect();
    let mut entries = Vec::new();
    let dirs = parent.len() as u64;
    let mut w = Walk::new(img, &parts);
    // The root with the most directories below it is the volume's.
    let below = |r: u32| parent.values().filter(|p| **p == Some(r)).count();
    let main = roots.iter().copied().max_by_key(|&r| (below(r), r));
    if let Some(r) = main {
        w.run((0, r));
    } else {
        issues.push(Issue::new(
            Severity::Warning,
            AREA,
            None,
            "scan: no UDF root directory found; directories go to /lost+found",
        ));
    }
    let mut lost_dirs = Vec::new();
    let mut trees = 0;
    for &l in parent.keys() {
        if w.visited.contains(&(0, l)) {
            continue;
        }
        // Climb to the topmost directory not yet listed.
        let mut top = l;
        let mut steps = 0;
        while let Some(Some(p)) = parent.get(&top) {
            if *p == top || w.visited.contains(&(0, *p)) || !parent.contains_key(p) || steps > 4096
            {
                break;
            }
            top = *p;
            steps += 1;
        }
        if w.visited.contains(&(0, top)) || trees >= MAX_LOST_TREES {
            continue;
        }
        trees += 1;
        let name = format!("dir-{top}");
        w.base = vec!["lost+found".into(), name.clone()];
        w.run((0, top));
        lost_dirs.push(name);
    }
    entries.append(&mut w.entries);
    issues.append(&mut w.issues);
    if !lost_dirs.is_empty() {
        entries.push(Entry::new(
            vec!["lost+found".into()],
            EntryKind::Directory,
            Source::Udf,
        ));
        for n in lost_dirs {
            entries.push(Entry::new(
                vec!["lost+found".into(), n],
                EntryKind::Directory,
                Source::Udf,
            ));
        }
    }
    Some(Rebuilt {
        entries,
        issues,
        partition_start: start,
        directories: dirs,
    })
}

/// The directory's parent, from the parent FID at the start of its stream.
fn parent_of<R: Read + Seek>(img: &mut DiscImage<R>, parts: &Partitions, f: &Found) -> Option<u32> {
    let b = img.read_sectors(f.sector, 1).ok()?;
    let icb = parse_icb(&b).ok()?;
    let fm = file_map(img, parts, &icb, 0, f.sector * SECTOR).ok()?;
    let x = fm.extents.first()?;
    let d = x.disc_offset?;
    let len = x.length.min(SECTOR);
    let s = img.read_meta(d, len).ok()?;
    // ECMA-167 4/14.4: the parent FID comes first.
    check_tag(&s, &[TAG_FID]).ok()?;
    let ch = u8_at(&s, 18)?;
    if ch & 0x08 == 0 {
        return None;
    }
    let _ = le16(&s, 28)?;
    le32(&s, 24)
}
