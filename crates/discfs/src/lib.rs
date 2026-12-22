// SPDX-License-Identifier: GPL-3.0-or-later
//! Damage-aware reader for optical disc file systems.
//!
//! Given a disc image of 2048-byte sectors (possibly with holes) and the GNU
//! ddrescue mapfile that says which sectors were rescued, [`analyze`] lists every
//! file of the ISO 9660 (with Joliet and Rock Ridge) and UDF file systems, with
//! its extents and whether each byte was rescued; [`extract::extract`] copies the
//! files out.
//!
//! # Provenance
//!
//! Written from public standards only: ECMA-119 4th edition (ISO 9660), the
//! Microsoft Joliet specification (1995), IEEE P1281 / P1282 draft 1.12 (SUSP /
//! Rock Ridge), El Torito 1.0, ECMA-167 3rd edition, and OSTA UDF 1.02, 2.01,
//! 2.50 and 2.60. Each module cites the clauses it uses. No code from other file
//! system implementations (Linux isofs / udf, libcdio, libudfread, 7-Zip, ...)
//! was read or copied. The ddrescue mapfile semantics come from the GNU ddrescue
//! manual via `drivesalvage-image`.
//!
//! # Safety
//!
//! The image is only read (`Read + Seek`). Metadata is used only from sectors the
//! mapfile marks as rescued; a structure in a bad area is reported as unreadable,
//! never parsed. Parsing is bounds-checked throughout and does not panic on
//! garbage (see the fuzz tests).

mod bytes;
pub mod extract;
pub mod hfs;
pub mod image;
pub mod iso9660;
pub mod report;
pub mod scan;
pub mod session;
mod susp;
pub mod testkit;
pub mod udf;
pub mod xa;

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};

use serde::Serialize;

pub use extract::{
    extract, extract_entries, extract_with, read_entry_data, write_entry_data, ExtractOptions,
    ExtractReport,
};
pub use hfs::{HfsInfo, HfsVolume};
pub use image::{BadRanges, ByteRange, DiscImage, ReadError, SECTOR};
pub use iso9660::{IsoInfo, IsoVolume};
pub use report::{
    CrossCheck, Entry, EntryKind, Extent, ExtentKind, Issue, Mismatch, Recovery, Severity, Source,
    Status, Summary,
};
pub use scan::{ScanInfo, ScanMode};
pub use session::{SessionSpec, SessionsReport};
pub use udf::{PartitionInfo, UdfInfo, UdfVolume};

/// Which listing to report.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum View {
    /// UDF when its tree is readable, else the best ISO 9660 tree (Rock Ridge,
    /// then Joliet, then plain).
    #[default]
    Auto,
    /// UDF only.
    Udf,
    /// The best ISO 9660 tree.
    Iso,
    /// HFS or HFS+ (whole-volume image, Apple partition map, or the HFS side
    /// of a hybrid ISO/HFS disc).
    Hfs,
}

/// Analysis options.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Options {
    /// Which listing to report.
    pub view: View,
    /// Fill gaps in the chosen listing (unreadable file entries, lost directory
    /// areas) from the other views of the same disc. On by default via
    /// [`analyze`].
    pub no_fill: bool,
    /// First sector of the session whose ISO 9660 volume descriptors are used
    /// (they start at this + 16). 0 for a single-session disc; the start of
    /// the last session (its first track) for a multi-session CD. See
    /// [`iso9660::read_at`].
    pub session_start: u64,
    /// When to scan the image for directories and file entries (damaged
    /// metadata; see [`scan`]).
    pub scan: ScanMode,
}

/// The full analysis of one image.
#[derive(Debug, Clone, Serialize)]
pub struct DiscReport {
    /// Disc bytes in the image.
    pub image_bytes: u64,
    /// Whole 2048-byte sectors in the image.
    pub sectors: u64,
    /// Bytes of the image the mapfile marks as not rescued.
    pub unrescued_bytes: u64,
    /// Volume recognition sequence identifiers found from sector 16.
    pub recognition: Vec<String>,
    /// ISO 9660 descriptors, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iso9660: Option<IsoInfo>,
    /// UDF descriptors, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub udf: Option<UdfInfo>,
    /// HFS / HFS+ volume (and Apple partition map), when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hfs: Option<HfsInfo>,
    /// The view the listing comes from (`None`: no readable file system).
    pub listing: Option<Source>,
    /// Totals.
    pub summary: Summary,
    /// Files and directories, in tree order.
    pub entries: Vec<Entry>,
    /// The scan for directories and file entries, when it ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scan: Option<ScanInfo>,
    /// UDF against ISO 9660 on a bridge disc.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cross_check: Option<CrossCheck>,
    /// Problems, worst first.
    pub issues: Vec<Issue>,
}

/// Volume recognition sequence (ECMA-119 8.1 / ECMA-167 2/8.3): identifiers of
/// the descriptors from sector 16 of the session (`start` + 16; UDF 2.01 6.10.2
/// and ISO 9660 multi-session both record it in the last session), up to
/// `TEA01` or the first blank sector. Sectors `not_data` says hold no data
/// (audio) end the sequence without an issue: an audio session has none.
fn recognition<R: Read + Seek>(
    img: &mut DiscImage<R>,
    start: u64,
    not_data: &dyn Fn(u64) -> bool,
    issues: &mut Vec<Issue>,
) -> Vec<String> {
    let mut ids = Vec::new();
    let first = start.saturating_add(iso9660::VD_START);
    for s in first..first.saturating_add(64) {
        if not_data(s) {
            break;
        }
        let b = match img.read_sectors(s, 1) {
            Ok(b) => b,
            Err(ReadError::Bad(_)) => {
                ids.push("?".into());
                issues.push(Issue::new(
                    Severity::Error,
                    "image",
                    Some(s),
                    "volume recognition sector unreadable",
                ));
                continue;
            }
            Err(_) => break,
        };
        match iso9660::vd_ident(&b) {
            Some(id) => {
                let id = String::from_utf8_lossy(&id).into_owned();
                let end = id == "TEA01";
                if ids.last() != Some(&id) || id != "CD001" {
                    ids.push(id);
                }
                if end {
                    break;
                }
            }
            None => break,
        }
    }
    ids
}

/// Analyse with default options.
pub fn analyze<R: Read + Seek>(img: &mut DiscImage<R>) -> DiscReport {
    analyze_with(img, Options::default())
}

/// Analyse an image: read both file systems, choose a listing, assess damage,
/// cross-check a bridge disc.
pub fn analyze_with<R: Read + Seek>(img: &mut DiscImage<R>, opts: Options) -> DiscReport {
    analyze_layout(img, opts, &|_| false)
}

/// [`analyze_with`], knowing which sectors hold no data (audio tracks of a
/// raw image): no volume descriptors are looked for there.
pub fn analyze_layout<R: Read + Seek>(
    img: &mut DiscImage<R>,
    opts: Options,
    not_data: &dyn Fn(u64) -> bool,
) -> DiscReport {
    let mut issues = Vec::new();
    let rec = recognition(img, opts.session_start, not_data, &mut issues);
    let nsr = rec.iter().find(|i| i.starts_with("NSR")).cloned();
    let iso = iso9660::read_at(img, opts.session_start.saturating_add(iso9660::VD_START));
    // ECMA-167 2/9.1-9.3: an extended area (BEA01 .. TEA01) holding an NSR
    // descriptor announces UDF. Without any of them the disc is ISO 9660 only and
    // the UDF anchor positions hold ordinary data; look, but do not complain.
    let announced = rec
        .iter()
        .any(|i| matches!(i.as_str(), "BEA01" | "NSR02" | "NSR03" | "TEA01"));
    let udf = udf::read_with(img, nsr.as_deref(), announced || opts.view == View::Udf);
    if udf.is_none() && !announced && rec.iter().any(|i| i == "?") {
        issues.push(Issue::new(
            Severity::Info,
            "udf",
            None,
            "no UDF anchor found; part of the volume recognition sequence is unreadable, so \
             whether the disc has UDF at all is unknown",
        ));
    }

    let hfs = hfs::read(img);

    let mut views: Vec<(Source, Vec<Entry>)> = Vec::new();
    if let Some(t) = udf.as_ref().and_then(|u| u.tree.clone()) {
        views.push((Source::Udf, t));
    }
    if let Some(iso) = &iso {
        if let Some((s, t)) = iso.best() {
            views.push((s, t.clone()));
        }
        // The other ISO tree, as a fallback for filling gaps.
        let other = match iso.best().map(|b| b.0) {
            Some(Source::Joliet) => iso.primary.clone().map(|t| {
                (
                    if iso.info.rock_ridge {
                        Source::RockRidge
                    } else {
                        Source::Iso9660
                    },
                    t,
                )
            }),
            Some(_) => iso.joliet.clone().map(|t| (Source::Joliet, t)),
            None => None,
        };
        if let Some(o) = other {
            views.push(o);
        }
    }
    if let Some((s, t)) = hfs
        .as_ref()
        .and_then(|h| h.tree.clone().map(|t| (h.source(), t)))
    {
        views.push((s, t));
    }
    for (_, t) in &mut views {
        for e in t.iter_mut() {
            report::assess(e, img);
        }
    }

    let mut pick = match opts.view {
        View::Auto => views.first().map(|v| v.0),
        View::Udf => views.iter().find(|v| v.0 == Source::Udf).map(|v| v.0),
        View::Iso => views
            .iter()
            .find(|v| matches!(v.0, Source::Iso9660 | Source::RockRidge | Source::Joliet))
            .map(|v| v.0),
        View::Hfs => views
            .iter()
            .find(|v| matches!(v.0, Source::Hfs | Source::HfsPlus))
            .map(|v| v.0),
    };
    if let (Some(p), Some(h)) = (pick, &hfs) {
        if !matches!(p, Source::Hfs | Source::HfsPlus) {
            if let Some(t) = &h.tree {
                let files = t.iter().filter(|e| e.kind == EntryKind::File).count();
                issues.push(Issue::new(
                    Severity::Info,
                    "hfs",
                    None,
                    format!(
                        "hybrid disc: the {} side lists {files} file(s) (resource forks as \
                         AppleDouble ._ files); use --view hfs to list and extract them",
                        h.source().name()
                    ),
                ));
            }
        }
    }
    let cross_check = cross_check(&views);
    let mut entries = Vec::new();
    if let Some(p) = pick {
        if let Some(i) = views.iter().position(|v| v.0 == p) {
            let (_, chosen) = views.remove(i);
            entries = chosen;
            if !opts.no_fill {
                fill_gaps(&mut entries, p, &views, &mut issues);
            }
        }
    } else {
        issues.push(Issue::new(
            Severity::Error,
            "image",
            None,
            match opts.view {
                View::Auto => "no readable ISO 9660 or UDF file tree found",
                View::Udf => "no readable UDF file tree found",
                View::Iso => "no readable ISO 9660 file tree found",
                View::Hfs => "no readable HFS or HFS+ file tree found",
            },
        ));
    }
    let mut scan_info = None;
    if !matches!(pick, Some(Source::Hfs | Source::HfsPlus)) {
        let s = Summary::of(&entries);
        let reason = match opts.scan {
            ScanMode::Never => None,
            ScanMode::Always => Some("requested"),
            ScanMode::Auto if pick.is_none() => Some("no readable file tree"),
            ScanMode::Auto if s.lost_areas + s.unreadable_directories > 0 => {
                Some("the file tree has unreadable directories")
            }
            ScanMode::Auto => None,
        };
        if let Some(reason) = reason {
            // UDF trees are rebuilt only on physical partitions (or when the
            // partition maps are unknown).
            let udf_ok = opts.view != View::Iso
                && udf
                    .as_ref()
                    .is_none_or(|u| u.info.partitions.iter().all(|p| p.kind == "physical"));
            let (src, info) = merge_scan(
                img,
                &mut entries,
                pick,
                opts.view,
                udf_ok,
                reason,
                &mut issues,
            );
            if pick.is_none() {
                pick = src;
            }
            scan_info = Some(info);
        }
    }
    if let Some(c) = &cross_check {
        for m in c.mismatches.iter().take(100) {
            issues.push(Issue::new(
                Severity::Warning,
                "bridge",
                None,
                format!("{}: UDF and ISO 9660 disagree: {}", m.path, m.reason),
            ));
        }
    }
    if let Some(i) = &iso {
        issues.extend(i.issues.iter().cloned());
    }
    if let Some(u) = &udf {
        issues.extend(u.issues.iter().cloned());
    }
    if let Some(h) = &hfs {
        issues.extend(h.issues.iter().cloned());
    }
    issues.sort_by_key(|i| std::cmp::Reverse(i.severity));

    DiscReport {
        image_bytes: img.size(),
        sectors: img.sectors(),
        unrescued_bytes: img.bad().total_below(img.size()),
        recognition: rec,
        iso9660: iso.map(|i| i.info),
        udf: udf.map(|u| u.info),
        hfs: hfs.map(|h| h.info),
        listing: pick,
        summary: Summary::of(&entries),
        entries,
        scan: scan_info,
        cross_check,
        issues,
    }
}

/// Scan the image and add what the listing lacks: everything when there is
/// no listing, else the files whose data the listing does not already cover
/// (with the directories leading to them).
fn merge_scan<R: Read + Seek>(
    img: &mut DiscImage<R>,
    entries: &mut Vec<Entry>,
    pick: Option<Source>,
    view: View,
    udf: bool,
    reason: &str,
    issues: &mut Vec<Issue>,
) -> (Option<Source>, ScanInfo) {
    let prefer = pick.or(match view {
        View::Udf => Some(Source::Udf),
        _ => None,
    });
    let mut sc = scan::scan(img, prefer, udf, reason, &mut |_, _| false);
    issues.append(&mut sc.issues);
    let Some((src, mut tree)) = sc.tree.take() else {
        return (None, sc.info);
    };
    // Only the view asked for.
    let fits = match view {
        View::Auto => true,
        View::Udf => src == Source::Udf,
        View::Iso => src != Source::Udf,
        View::Hfs => false,
    };
    if !fits {
        return (None, sc.info);
    }
    for e in tree.iter_mut() {
        report::assess(e, img);
    }
    let before = entries.len();
    if entries.is_empty() {
        *entries = tree;
    } else {
        let paths: HashSet<String> = entries.iter().map(|e| e.path.clone()).collect();
        let starts: HashSet<(u64, Option<u64>)> = entries
            .iter()
            .filter(|e| e.kind == EntryKind::File)
            .filter_map(|e| {
                e.extents
                    .first()
                    .map(|x| (x.disc_offset.unwrap_or(0), e.size))
            })
            .collect();
        let mut add: Vec<Entry> = tree
            .iter()
            .filter(|e| e.kind == EntryKind::File && !paths.contains(&e.path))
            .filter(|e| {
                e.extents
                    .first()
                    .is_none_or(|x| !starts.contains(&(x.disc_offset.unwrap_or(0), e.size)))
            })
            .cloned()
            .collect();
        let mut need: HashSet<String> = HashSet::new();
        for e in &add {
            for i in 1..e.components.len() {
                need.insert(report::join_path(&e.components[..i]));
            }
        }
        add.extend(
            tree.into_iter()
                .filter(|e| e.kind == EntryKind::Directory)
                .filter(|e| need.contains(&e.path) && !paths.contains(&e.path)),
        );
        entries.extend(add);
        entries.sort_by(|a, b| a.components.cmp(&b.components));
    }
    sc.info.entries_added = (entries.len() - before) as u64;
    if sc.info.entries_added > 0 {
        issues.push(Issue::new(
            Severity::Warning,
            "scan",
            None,
            format!(
                "{} entr(ies) rebuilt by scanning the image for {} structures ({reason}); \
                 they are marked reconstructed: names, places and sizes may be incomplete",
                sc.info.entries_added,
                src.name()
            ),
        ));
    }
    (Some(src), sc.info)
}

/// Whether paths of views `a` and `b` may be paired ignoring letter case: only
/// when one of them is plain ISO 9660, whose level 1 / 2 names are upper-case
/// d-characters (ECMA-119 7.4.1, 7.5.1) and so do not keep the original case.
/// Rock Ridge, Joliet and UDF names keep it and are matched exactly.
fn case_folds(a: Source, b: Source) -> bool {
    a == Source::Iso9660 || b == Source::Iso9660
}

/// Pair the entries of two views by path: `a` and `b` are `(index, path)`;
/// returns `(a index, b index)` pairs, sorted.
///
/// A path pairs exactly when it occurs once on each side. With `fold`, the
/// entries left over are then paired by case-folded path, but only when exactly
/// one left-over entry on each side has that folded path: two distinct entries
/// that both have exact partners are never paired with each other, and an
/// ambiguous fold (`Foo` and `foo` against one `FOO`) pairs nothing.
fn pair_paths(a: &[(usize, &str)], b: &[(usize, &str)], fold: bool) -> Vec<(usize, usize)> {
    fn group(
        v: &[(usize, &str)],
        skip: &HashSet<usize>,
        fold: bool,
    ) -> HashMap<String, Vec<usize>> {
        let mut m: HashMap<String, Vec<usize>> = HashMap::new();
        for &(i, p) in v.iter().filter(|x| !skip.contains(&x.0)) {
            let k = if fold {
                p.to_lowercase()
            } else {
                p.to_string()
            };
            m.entry(k).or_default().push(i);
        }
        m
    }
    let unique = |m: &HashMap<String, Vec<usize>>, k: &str| match m.get(k).map(Vec::as_slice) {
        Some(&[i]) => Some(i),
        _ => None,
    };
    let mut out = Vec::new();
    let none = HashSet::new();
    let (ea, eb) = (group(a, &none, false), group(b, &none, false));
    for k in ea.keys() {
        if let (Some(i), Some(j)) = (unique(&ea, k), unique(&eb, k)) {
            out.push((i, j));
        }
    }
    if fold {
        let (da, db): (HashSet<usize>, HashSet<usize>) = (
            out.iter().map(|p| p.0).collect(),
            out.iter().map(|p| p.1).collect(),
        );
        let (fa, fb) = (group(a, &da, true), group(b, &db, true));
        for k in fa.keys() {
            if let (Some(i), Some(j)) = (unique(&fa, k), unique(&fb, k)) {
                out.push((i, j));
            }
        }
    }
    out.sort_unstable();
    out
}

/// Merge contiguous data runs: `(disc offset, length)` for each recorded run, or
/// `None` when the data is not all recorded in sectors (embedded).
fn runs(e: &Entry) -> Option<Vec<(u64, u64)>> {
    let mut v: Vec<(u64, u64)> = Vec::new();
    let mut x: Vec<&Extent> = e.extents.iter().collect();
    x.sort_by_key(|x| x.file_offset);
    for x in x {
        match x.kind {
            ExtentKind::Embedded | ExtentKind::Synthetic => return None,
            ExtentKind::Sparse => continue,
            ExtentKind::Data => {}
        }
        let d = x.disc_offset?;
        match v.last_mut() {
            Some((a, l)) if *a + *l == d => *l += x.length,
            _ => v.push((d, x.length)),
        }
    }
    Some(v)
}

fn show_runs(r: &[(u64, u64)]) -> String {
    let mut s: Vec<String> = r
        .iter()
        .take(3)
        .map(|(d, l)| format!("sector {} +{} bytes", d / SECTOR, l))
        .collect();
    if r.len() > 3 {
        s.push(format!("... ({} runs)", r.len()));
    }
    if s.is_empty() {
        "no data".into()
    } else {
        s.join(", ")
    }
}

/// Compare the UDF listing with the best ISO 9660 one, file by file.
fn cross_check(views: &[(Source, Vec<Entry>)]) -> Option<CrossCheck> {
    let udf = views.iter().find(|v| v.0 == Source::Udf)?;
    let iso = views
        .iter()
        .find(|v| matches!(v.0, Source::Iso9660 | Source::RockRidge | Source::Joliet))?;
    fn files(t: &[Entry]) -> Vec<(usize, &str)> {
        t.iter()
            .enumerate()
            .filter(|(_, e)| e.kind == EntryKind::File)
            .map(|(i, e)| (i, e.path.as_str()))
            .collect()
    }
    let (uf, isf) = (files(&udf.1), files(&iso.1));
    let pairs: HashMap<usize, usize> = pair_paths(&uf, &isf, case_folds(Source::Udf, iso.0))
        .into_iter()
        .collect();
    let mut c = CrossCheck {
        iso_view: Some(iso.0),
        ..CrossCheck::default()
    };
    for &(i, _) in &uf {
        let u = &udf.1[i];
        let Some(&j) = pairs.get(&i) else {
            c.only_in_udf_count += 1;
            if c.only_in_udf.len() < 100 {
                c.only_in_udf.push(u.path.clone());
            }
            continue;
        };
        let s = &iso.1[j];
        if u.is_unknown() || s.is_unknown() {
            continue;
        }
        c.compared += 1;
        let reason = if u.size != s.size {
            Some(format!(
                "size: UDF {} bytes, ISO {} bytes",
                u.size.unwrap_or(0),
                s.size.unwrap_or(0)
            ))
        } else {
            match (runs(u), runs(s)) {
                (Some(a), Some(b)) if a != b => Some(format!(
                    "extents: UDF {}; ISO {}",
                    show_runs(&a),
                    show_runs(&b)
                )),
                _ => None,
            }
        };
        match reason {
            Some(r) => c.mismatches.push(Mismatch {
                path: u.path.clone(),
                reason: r,
            }),
            None => c.agree += 1,
        }
    }
    let paired: HashSet<usize> = pairs.values().copied().collect();
    let mut iso_only: Vec<&Entry> = isf
        .iter()
        .filter(|(j, _)| !paired.contains(j))
        .map(|&(j, _)| &iso.1[j])
        .collect();
    iso_only.sort_by(|a, b| a.path.cmp(&b.path));
    c.only_in_iso_count = iso_only.len() as u64;
    c.only_in_iso = iso_only.iter().take(100).map(|e| e.path.clone()).collect();
    Some(c)
}

/// Fill unknown entries and lost directory areas of `entries` from the other
/// views.
fn fill_gaps(
    entries: &mut Vec<Entry>,
    src: Source,
    others: &[(Source, Vec<Entry>)],
    issues: &mut Vec<Issue>,
) {
    if !entries.iter().any(Entry::is_unknown) {
        return;
    }
    // Directories whose listing in `src` lost entries; entries from another view
    // are added only inside these (and inside directories added from there), so
    // differently named views (8.3 vs long names) do not duplicate good entries.
    let parent = |p: &str| -> String { p.rsplit_once('/').map_or("", |(a, _)| a).to_string() };
    let mut open: HashSet<String> = entries
        .iter()
        .filter(|e| e.kind == EntryKind::Lost)
        .map(|e| parent(&e.path))
        .collect();
    let mut replaced = 0;
    let mut added = 0;
    for (alt, tree) in others {
        // Entries of `src` (including those added from an earlier view) paired
        // with entries of this view; see `pair_paths`.
        let pairs: HashMap<usize, usize> = {
            let mine: Vec<(usize, &str)> = entries
                .iter()
                .enumerate()
                .filter(|(_, e)| e.kind != EntryKind::Lost)
                .map(|(i, e)| (i, e.path.as_str()))
                .collect();
            let theirs: Vec<(usize, &str)> = tree
                .iter()
                .enumerate()
                .filter(|(_, e)| e.kind != EntryKind::Lost)
                .map(|(j, e)| (j, e.path.as_str()))
                .collect();
            pair_paths(&mine, &theirs, case_folds(src, *alt))
                .into_iter()
                .map(|(i, j)| (j, i))
                .collect()
        };
        // This view's directory paths -> the paired `src` directory paths.
        let dirs: HashMap<&str, String> = pairs
            .iter()
            .filter(|(&j, &i)| {
                tree[j].kind == EntryKind::Directory && entries[i].kind == EntryKind::Directory
            })
            .map(|(&j, &i)| (tree[j].path.as_str(), entries[i].path.clone()))
            .collect();
        let mut present: HashSet<String> = entries
            .iter()
            .filter(|e| e.kind != EntryKind::Lost)
            .map(|e| e.path.clone())
            .collect();
        for (j, a) in tree.iter().enumerate() {
            if a.kind == EntryKind::Lost || a.is_unknown() {
                continue;
            }
            if let Some(&i) = pairs.get(&j) {
                let e = &mut entries[i];
                if e.is_unknown() && e.kind == a.kind {
                    let why = match &e.status {
                        Status::Unknown { reason } => reason.clone(),
                        _ => String::new(),
                    };
                    e.extents = a.extents.clone();
                    e.size = a.size;
                    e.status = a.status.clone();
                    e.source = *alt;
                    e.notes.push(format!(
                        "{} entry unusable ({why}); extents taken from {}",
                        src.name(),
                        alt.name()
                    ));
                    replaced += 1;
                }
                continue;
            }
            let p = parent(&a.path);
            let in_src = dirs.get(p.as_str()).cloned().unwrap_or(p);
            if !open.contains(&in_src) || present.contains(&a.path) {
                continue;
            }
            let mut e = a.clone();
            e.notes.push(format!(
                "listed only by {}: the {} directory holding it is damaged",
                alt.name(),
                src.name()
            ));
            if e.kind == EntryKind::Directory {
                open.insert(e.path.clone());
            }
            present.insert(e.path.clone());
            entries.push(e);
            added += 1;
        }
    }
    if replaced + added > 0 {
        issues.push(Issue::new(
            Severity::Warning,
            "bridge",
            None,
            format!(
                "{replaced} unreadable {} entr(ies) resolved and {added} missing entr(ies) added \
                 from the other file system view(s)",
                src.name()
            ),
        ));
        // Keep tree order: sort by path components.
        entries.sort_by(|a, b| a.components.cmp(&b.components));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_pair_exactly_then_by_unambiguous_fold() {
        let a = [
            (0, "/A.TXT"),
            (1, "/a.txt"),
            (2, "/b.txt"),
            (3, "/Foo"),
            (4, "/foo"),
        ];
        let b = [(10, "/A.TXT"), (11, "/B.TXT"), (12, "/FOO")];
        // Case-preserving views: exact only.
        assert_eq!(pair_paths(&a, &b, false), [(0, 10)]);
        // Plain ISO 9660 on one side: /a.txt is not paired with /A.TXT, which
        // has its exact partner; /b.txt folds to /B.TXT; /Foo and /foo are
        // ambiguous against /FOO.
        assert_eq!(pair_paths(&a, &b, true), [(0, 10), (2, 11)]);
        // A path listed twice on one side pairs with nothing.
        let dup = [(0, "/X"), (1, "/X")];
        assert!(pair_paths(&dup, &[(5, "/X")], true).is_empty());
        assert!(pair_paths(&[(5, "/x")], &dup, true).is_empty());
        assert!(case_folds(Source::Udf, Source::Iso9660));
        assert!(!case_folds(Source::Udf, Source::RockRidge));
        assert!(!case_folds(Source::Joliet, Source::Udf));
    }
}
