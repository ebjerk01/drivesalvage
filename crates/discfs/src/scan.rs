// SPDX-License-Identifier: GPL-3.0-or-later
//! Rebuilding a file tree when the volume descriptors, path tables, root
//! directory or UDF descriptors cannot be read: every rescued sector is
//! examined for ISO 9660 directories and UDF file entries, and the trees they
//! form are put together again. Directories that no root reaches go to
//! `/lost+found/dir-<sector>`. Every entry found this way is marked
//! [`Entry::reconstructed`].
//!
//! # Provenance
//!
//! Original code from ECMA-119 4th edition 6.8.2.2 (each directory starts with
//! two records: its own, with the identifier 00h, and its parent's, with 01h;
//! the root is its own parent) and 9.1 (directory record layout), with the
//! record parser of [`crate::iso9660`] and Rock Ridge names (`NM`, IEEE P1282
//! 4.1.4) through [`crate::susp`]; Joliet identifiers are UCS-2 (Joliet
//! specification), so a directory whose names contain 00h bytes belongs to the
//! Joliet tree. UDF: see [`crate::udf::scan`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek};

use serde::Serialize;

use crate::image::{DiscImage, SECTOR};
use crate::iso9660::{decode_name, iso_date, parse_record, DirRecord};
use crate::report::{Entry, EntryKind, Extent, Issue, Severity, Source};
use crate::udf::scan as udf_scan;

/// When [`crate::analyze_with`] scans.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanMode {
    /// When no tree is readable, or the tree has lost areas or unreadable
    /// directories.
    #[default]
    Auto,
    /// Always (also adds files that only an older, overwritten tree lists).
    Always,
    /// Never.
    Never,
}

/// What a scan found.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ScanInfo {
    /// Why it ran.
    pub reason: String,
    /// Sectors examined.
    pub sectors_scanned: u64,
    /// ISO 9660 directories found (all trees).
    pub iso_directories: u64,
    /// UDF file entries found.
    pub udf_file_entries: u64,
    /// UDF partition start inferred from the file entries' tag locations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub udf_partition_start: Option<u64>,
    /// The view the rebuilt tree uses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rebuilt_view: Option<Source>,
    /// Entries added to the listing.
    pub entries_added: u64,
    /// The scan stopped early (cancelled).
    pub stopped: bool,
}

/// A scanned tree.
pub struct Scanned {
    /// Summary.
    pub info: ScanInfo,
    /// The best tree found (ISO 9660 flavour or UDF).
    pub tree: Option<(Source, Vec<Entry>)>,
    /// Problems.
    pub issues: Vec<Issue>,
}

const MAX_DIR_BYTES: u64 = 16 << 20;
const MAX_DIRS: usize = 1 << 20;
const MAX_ENTRIES: usize = 4 << 20;

struct IsoDir {
    parent: u32,
    joliet: bool,
    rr_names: bool,
    /// (name bytes, rock ridge name, record)
    children: Vec<(String, DirRecord)>,
}

/// Scan the image. `prefer` picks the flavour of the ISO 9660 tree when several
/// exist (the listing the caller has). `progress(done, total)` returning
/// `true` stops early.
/// `udf`: rebuild UDF trees too (only sound on physical partitions, see
/// [`crate::udf::scan`]).
pub fn scan<R: Read + Seek>(
    img: &mut DiscImage<R>,
    prefer: Option<Source>,
    udf: bool,
    reason: &str,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Scanned {
    let n = img.sectors();
    let mut info = ScanInfo {
        reason: reason.to_string(),
        ..ScanInfo::default()
    };
    let mut issues = Vec::new();
    let mut iso_starts: Vec<(u64, DirRecord)> = Vec::new();
    let mut fes = Vec::new();
    for s in 0..n {
        if s % 4096 == 0 && progress(s, n) {
            info.stopped = true;
            break;
        }
        info.sectors_scanned += 1;
        let Ok(b) = img.read_sectors(s, 1) else {
            continue;
        };
        if let Some(r) = parse_record(&b) {
            // A directory's first record: identifier 00h, directory flag, and
            // it points at this very sector.
            if r.name == [0]
                && r.flags & 0x02 != 0
                && u64::from(r.location) + u64::from(r.xar_len) == s
                && r.data_len > 0
                && iso_starts.len() < MAX_DIRS
            {
                iso_starts.push((s, r));
                continue;
            }
        }
        if udf && (b[0] != 0 || b[1] != 0) {
            if let Some(f) = udf_scan::file_entry_at(&b, s) {
                fes.push(f);
            }
        }
    }
    info.udf_file_entries = fes.len() as u64;

    // ISO 9660 directories.
    let mut dirs: BTreeMap<u32, IsoDir> = BTreeMap::new();
    for (s, dot) in &iso_starts {
        if let Some(d) = read_iso_dir(img, *s, dot) {
            dirs.insert(*s as u32, d);
        }
    }
    info.iso_directories = dirs.len() as u64;
    // An empty directory takes the flavour of its parent.
    for _ in 0..4 {
        let fl: HashMap<u32, (bool, bool)> = dirs
            .iter()
            .map(|(l, d)| (*l, (d.joliet, d.rr_names)))
            .collect();
        for d in dirs.values_mut() {
            if d.children.is_empty() {
                if let Some(&(j, r)) = fl.get(&d.parent) {
                    d.joliet = j;
                    d.rr_names = r;
                }
            }
        }
    }
    let mut best: Option<(Source, Vec<Entry>)> = None;
    let flavours: Vec<(Source, bool)> = {
        let rr = dirs.values().any(|d| !d.joliet && d.rr_names);
        let j = dirs.values().any(|d| d.joliet);
        let plain = dirs.values().any(|d| !d.joliet);
        let mut v = Vec::new();
        if rr {
            v.push((Source::RockRidge, false));
        }
        if j {
            v.push((Source::Joliet, true));
        }
        if plain && !rr {
            v.push((Source::Iso9660, false));
        }
        // The caller's flavour first, then Rock Ridge, Joliet, plain.
        if let Some(p) = prefer {
            if let Some(i) = v.iter().position(|x| x.0 == p) {
                let x = v.remove(i);
                v.insert(0, x);
            }
        }
        v
    };
    if let Some(&(src, joliet)) = flavours.first() {
        best = Some((src, build_iso_tree(&dirs, joliet, src)));
    }
    // UDF, when no ISO tree was found or the caller lists UDF.
    if !fes.is_empty() && (best.is_none() || prefer == Some(Source::Udf)) {
        if let Some(r) = udf_scan::rebuild(img, &fes) {
            info.udf_partition_start = Some(r.partition_start);
            issues.extend(r.issues);
            let _ = r.directories;
            if !r.entries.is_empty() {
                best = Some((Source::Udf, r.entries));
            }
        }
    }
    if let Some((s, t)) = best.as_mut() {
        info.rebuilt_view = Some(*s);
        t.truncate(MAX_ENTRIES);
        for e in t.iter_mut() {
            e.reconstructed = true;
            e.notes
                .push("found by scanning the image for file system structures".into());
        }
        t.sort_by(|a, b| a.components.cmp(&b.components));
    } else if !info.stopped {
        issues.push(Issue::new(
            Severity::Warning,
            "scan",
            None,
            "scan: no ISO 9660 directory or UDF file entry found in the rescued sectors",
        ));
    }
    Scanned {
        info,
        tree: best,
        issues,
    }
}

/// Read the records of the directory starting at sector `s`.
fn read_iso_dir<R: Read + Seek>(img: &mut DiscImage<R>, s: u64, dot: &DirRecord) -> Option<IsoDir> {
    let len = u64::from(dot.data_len).min(MAX_DIR_BYTES);
    let mut parent = None;
    let mut children = Vec::new();
    let (mut joliet, mut rr) = (false, false);
    for k in 0..len.div_ceil(SECTOR) {
        let Ok(b) = img.read_sectors(s + k, 1) else {
            continue;
        };
        let mut o = 0usize;
        while o < b.len() {
            let l = usize::from(b[o]);
            if l == 0 {
                break; // ECMA-119 6.8.1.1: rest of the sector unused.
            }
            let Some(r) = parse_record(&b[o..]) else {
                break;
            };
            o += l;
            if r.name == [0] {
                continue;
            }
            if r.name == [1] {
                parent.get_or_insert(r.location);
                continue;
            }
            if r.name.contains(&0) {
                joliet = true;
            }
            let nm = rr_name(img, &r);
            rr |= nm.is_some();
            let name = nm.unwrap_or_default();
            children.push((name, r));
        }
    }
    Some(IsoDir {
        parent: parent?,
        joliet,
        rr_names: rr && !joliet,
        children,
    })
}

/// The Rock Ridge `NM` name of a record (assuming `LEN_SKP` 0), if any.
fn rr_name<R: Read + Seek>(img: &mut DiscImage<R>, r: &DirRecord) -> Option<String> {
    if r.su.len() < 5 {
        return None;
    }
    let i = crate::susp::parse(img, &r.su, 0, SECTOR);
    i.nm.filter(|n| !n.is_empty() && n != "." && n != "..")
}

fn build_iso_tree(dirs: &BTreeMap<u32, IsoDir>, joliet: bool, src: Source) -> Vec<Entry> {
    let mine: BTreeMap<u32, &IsoDir> = dirs
        .iter()
        .filter(|(_, d)| d.joliet == joliet)
        .map(|(l, d)| (*l, d))
        .collect();
    let count_below = |r: u32| mine.values().filter(|d| d.parent == r).count();
    let roots: Vec<u32> = mine
        .iter()
        .filter(|(l, d)| d.parent == **l)
        .map(|(l, _)| *l)
        .collect();
    // The root with most directories below it (ties: the newest).
    let main = roots.iter().copied().max_by_key(|&r| (count_below(r), r));
    let mut out = Vec::new();
    let mut visited: HashSet<u32> = HashSet::new();
    let use_rr = src == Source::RockRidge;
    if let Some(r) = main {
        walk(
            &mine,
            r,
            Vec::new(),
            joliet,
            use_rr,
            src,
            &mut visited,
            &mut out,
        );
    }
    let mut lost = Vec::new();
    for &l in mine.keys() {
        if visited.contains(&l) {
            continue;
        }
        let mut top = l;
        let mut steps = 0;
        while let Some(d) = mine.get(&top) {
            if d.parent == top
                || visited.contains(&d.parent)
                || !mine.contains_key(&d.parent)
                || steps > 4096
            {
                break;
            }
            top = d.parent;
            steps += 1;
        }
        if visited.contains(&top) {
            continue;
        }
        let name = if mine.get(&top).is_some_and(|d| d.parent == top) {
            format!("tree-{top}")
        } else {
            format!("dir-{top}")
        };
        let base = vec!["lost+found".to_string(), name];
        let mut d = Entry::new(base.clone(), EntryKind::Directory, src);
        d.notes.push(format!(
            "directory at sector {top} that no readable root reaches; its name is lost"
        ));
        out.push(d);
        lost.push(top);
        walk(
            &mine,
            top,
            base,
            joliet,
            use_rr,
            src,
            &mut visited,
            &mut out,
        );
    }
    if !lost.is_empty() {
        out.push(Entry::new(
            vec!["lost+found".into()],
            EntryKind::Directory,
            src,
        ));
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn walk(
    dirs: &BTreeMap<u32, &IsoDir>,
    root: u32,
    base: Vec<String>,
    joliet: bool,
    use_rr: bool,
    src: Source,
    visited: &mut HashSet<u32>,
    out: &mut Vec<Entry>,
) {
    let mut stack = vec![(root, base)];
    while let Some((l, comps)) = stack.pop() {
        if !visited.insert(l) || out.len() >= MAX_ENTRIES || comps.len() > 128 {
            continue;
        }
        let Some(d) = dirs.get(&l) else { continue };
        let mut pending: Option<Entry> = None;
        let mut names: HashSet<String> = HashSet::new();
        for (nm, r) in &d.children {
            let mut name = if use_rr && !nm.is_empty() {
                nm.clone()
            } else {
                decode_name(&r.name, joliet)
            };
            name = name.replace('/', "_");
            let pos = (u64::from(r.location) + u64::from(r.xar_len)) * SECTOR;
            // Multi-extent files (ECMA-119 6.5.1): sections of one name.
            if let Some(p) = pending.as_mut() {
                if p.components.last() == Some(&name) && r.flags & 0x02 == 0 {
                    let off = p.size.unwrap_or(0);
                    p.extents
                        .push(Extent::data(off, pos, u64::from(r.data_len)));
                    p.size = Some(off + u64::from(r.data_len));
                    if r.flags & 0x80 == 0 {
                        out.extend(pending.take());
                    }
                    continue;
                }
                out.extend(pending.take());
            }
            if r.flags & 0x04 != 0 || !names.insert(name.clone()) {
                continue; // associated file, or a duplicate
            }
            let mut c = comps.clone();
            c.push(name);
            if r.flags & 0x02 != 0 {
                let mut e = Entry::new(c.clone(), EntryKind::Directory, src);
                e.mtime = iso_date(&r.date);
                if !dirs.contains_key(&r.location) {
                    e.set_unknown(format!(
                        "directory at sector {} not found (not rescued or not a directory)",
                        r.location
                    ));
                } else {
                    stack.push((r.location, c));
                }
                out.push(e);
            } else {
                let mut e = Entry::new(c, EntryKind::File, src);
                e.mtime = iso_date(&r.date);
                e.size = Some(u64::from(r.data_len));
                if r.data_len > 0 {
                    e.extents.push(Extent::data(0, pos, u64::from(r.data_len)));
                }
                if r.flags & 0x80 != 0 {
                    pending = Some(e);
                } else {
                    out.push(e);
                }
            }
        }
        out.extend(pending.take());
    }
}
