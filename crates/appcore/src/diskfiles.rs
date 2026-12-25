// SPDX-License-Identifier: GPL-3.0-or-later
//! Files: the file systems of a rescued disk or memory card image (FAT,
//! exFAT, NTFS, ext, btrfs, XFS, HFS+, APFS) as one tree per volume, with each file's state
//! (intact, damaged, deleted and how likely it comes back), and copying a
//! selection out into a new folder. The image and its map are only read.
//!
//! Provenance: original code over the CLI library's `disk` module.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use drivesalvage::disk::diskfs::partition::PartitionTable;
use drivesalvage::disk::{
    self, ExtractOpts, FsEntry, FsEntryKind, Opened, Progress, Recovery, Select, Status, Volume,
};
use serde_json::json;

use crate::{human, jobs, Result, Update};

/// Previews are made of photos up to this size.
pub const PREVIEW_MAX: u64 = 24 << 20;
/// Search results listed at most.
pub const SEARCH_MAX: usize = 2000;

/// What a file or folder looks like now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum State {
    /// A volume (the tree's top rows).
    Volume,
    Intact,
    Damaged,
    /// Where its data is, is unknown.
    Unknown,
    /// Deleted; its space is still free: very likely comes back whole.
    Good,
    /// Deleted; some of its space was reused or its layout was guessed.
    Partial,
    /// Deleted; its space was reused.
    Poor,
}

impl State {
    pub fn label(self) -> &'static str {
        match self {
            State::Volume => "",
            State::Intact => "Intact",
            State::Damaged => "Damaged",
            State::Unknown => "Lost",
            State::Good => "Deleted, recoverable",
            State::Partial => "Deleted, partly recoverable",
            State::Poor => "Deleted, overwritten",
        }
    }

    /// A longer explanation, for tooltips.
    pub fn explain(self) -> &'static str {
        match self {
            State::Volume => "",
            State::Intact => "Every byte was read",
            State::Damaged => {
                "Parts of the file could not be read; a copy has zeros there and a .damage.json lists them"
            }
            State::Unknown => "The file system no longer records where this file's data is",
            State::Good => {
                "Deleted, but its space was not used again: it very likely comes back whole"
            }
            State::Partial => {
                "Deleted, and some of its space was used again or its layout had to be guessed: parts may be wrong"
            }
            State::Poor => "Deleted, and its space holds other data now: it cannot be copied out",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            State::Volume => "drive-harddisk-symbolic",
            State::Intact => "object-select-symbolic",
            State::Damaged => "dialog-warning-symbolic",
            State::Unknown => "dialog-error-symbolic",
            State::Good | State::Partial | State::Poor => "user-trash-symbolic",
        }
    }

    /// A style class for the state's text.
    pub fn class(self) -> Option<&'static str> {
        match self {
            State::Intact | State::Good => Some("success"),
            State::Damaged | State::Partial => Some("warning"),
            State::Unknown | State::Poor => Some("error"),
            State::Volume => None,
        }
    }

    fn of(e: &FsEntry) -> State {
        if e.deleted {
            return match e.recovery {
                Some(Recovery::Good) => State::Good,
                Some(Recovery::Partial) => State::Partial,
                _ => State::Poor,
            };
        }
        match e.status {
            Status::Intact => State::Intact,
            Status::Damaged { .. } => State::Damaged,
            Status::Unknown { .. } => State::Unknown,
        }
    }
}

/// Where a node's entry is: volume, deleted list or not, index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryRef {
    pub volume: usize,
    pub deleted: bool,
    pub index: usize,
}

/// One row of the tree.
#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    pub name: String,
    /// Path in its volume (`/` for a volume row).
    pub path: String,
    pub volume: usize,
    pub dir: bool,
    pub size: Option<u64>,
    pub state: State,
    pub deleted: bool,
    /// Rebuilt from orphaned data (lost clusters, an inode or MFT scan).
    pub reconstructed: bool,
    /// A folder the reader made up for files found without a folder
    /// (`LOST.DIR`, `lost+found-recovered`, `deleted-unnamed`).
    pub made_up: bool,
    pub mtime: Option<String>,
    /// More for people: "FAT32 · 31.9 GB · 1,204 files" on a volume row.
    pub detail: String,
    pub entry: Option<EntryRef>,
    pub children: Vec<usize>,
}

impl Node {
    pub fn is_photo(&self) -> bool {
        !self.dir && disk::is_photo(&self.path)
    }

    pub fn is_video(&self) -> bool {
        !self.dir && disk::is_video(&self.path)
    }

    pub fn icon(&self) -> &'static str {
        if self.state == State::Volume {
            "drive-harddisk-symbolic"
        } else if self.made_up {
            "folder-saved-search-symbolic"
        } else if self.dir {
            "folder-symbolic"
        } else if self.is_photo() {
            "image-x-generic-symbolic"
        } else if self.is_video() {
            "video-x-generic-symbolic"
        } else {
            "text-x-generic-symbolic"
        }
    }
}

/// Top-level folders the readers make up for files found without a folder.
pub fn made_up_folder(path: &str) -> bool {
    use drivesalvage::disk::diskfs::{btrfs, ext};
    let top = path.strip_prefix('/').unwrap_or(path);
    top == ext::LOST_DIR
        || top == ext::UNNAMED_DIR
        || top == btrfs::UNLINKED_SUBVOLS
        || path == "/LOST.DIR"
        || path
            .strip_prefix("/LOST.DIR.")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Every volume's files as one tree.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Tree {
    pub nodes: Vec<Node>,
    /// The volume rows.
    pub roots: Vec<usize>,
}

fn volume_title(v: &Volume) -> String {
    let mut title = match v.partition.number {
        _ if v.partition.found_by_search => format!(
            "Lost volume at {}",
            human::bytes(v.partition.offset).replace(' ', "\u{a0}")
        ),
        0 => "Whole disk".to_string(),
        n => format!("Partition {n}"),
    };
    if let Some(l) = v
        .file_system
        .as_ref()
        .and_then(|r| r.label.as_deref())
        .filter(|l| !l.trim().is_empty())
    {
        title.push_str(&format!(" “{}”", l.trim()));
    }
    title
}

impl Tree {
    pub fn build(vols: &[Volume]) -> Tree {
        let mut t = Tree::default();
        for (vi, v) in vols.iter().enumerate() {
            let Some(r) = &v.file_system else { continue };
            let tot = disk::totals(std::slice::from_ref(v));
            let detail = format!(
                "{} · {} · {} file{}",
                r.kind.name(),
                human::bytes(r.size_bytes),
                tot.files,
                if tot.files == 1 { "" } else { "s" }
            );
            let root = t.push(Node {
                name: volume_title(v),
                path: "/".into(),
                volume: vi,
                dir: true,
                size: None,
                state: State::Volume,
                deleted: false,
                reconstructed: false,
                made_up: false,
                mtime: None,
                detail,
                entry: None,
                children: Vec::new(),
            });
            t.roots.push(root);
            // (parent, name, deleted) → folder node.
            let mut index: HashMap<(usize, String, bool), usize> = HashMap::new();
            for (deleted, list) in [(false, &r.entries), (true, &r.deleted)] {
                for (i, e) in list.iter().enumerate() {
                    if e.components.is_empty() {
                        continue;
                    }
                    let mut parent = root;
                    let last = e.components.len() - 1;
                    for (k, c) in e.components.iter().enumerate() {
                        if k < last {
                            // A deleted file sits in a deleted folder when
                            // there is one of that name, else in the live one.
                            let found = if deleted {
                                index
                                    .get(&(parent, c.clone(), true))
                                    .or_else(|| index.get(&(parent, c.clone(), false)))
                            } else {
                                index.get(&(parent, c.clone(), false))
                            };
                            parent = match found {
                                Some(&n) => n,
                                None => {
                                    let path = format!("/{}", e.components[..=k].join("/"));
                                    let n = t.push(Node {
                                        name: c.clone(),
                                        made_up: k == 0 && made_up_folder(&path),
                                        path,
                                        volume: vi,
                                        dir: true,
                                        size: None,
                                        state: if deleted { State::Good } else { State::Intact },
                                        deleted,
                                        reconstructed: false,
                                        mtime: None,
                                        detail: String::new(),
                                        entry: None,
                                        children: Vec::new(),
                                    });
                                    t.nodes[parent].children.push(n);
                                    index.insert((parent, c.clone(), deleted), n);
                                    n
                                }
                            };
                            continue;
                        }
                        let dir = e.kind == FsEntryKind::Directory;
                        let key = (parent, c.clone(), deleted);
                        let node = Node {
                            name: c.clone(),
                            path: e.path.clone(),
                            volume: vi,
                            dir,
                            size: if dir { None } else { e.size },
                            state: State::of(e),
                            deleted,
                            reconstructed: e.reconstructed,
                            made_up: dir && k == 0 && made_up_folder(&e.path),
                            mtime: e.mtime.clone(),
                            detail: e.notes.first().cloned().unwrap_or_default(),
                            entry: Some(EntryRef {
                                volume: vi,
                                deleted,
                                index: i,
                            }),
                            children: Vec::new(),
                        };
                        // A folder made for files listed before the folder
                        // itself takes the folder's details.
                        let existing = index
                            .get(&key)
                            .copied()
                            .filter(|&n| dir && t.nodes[n].entry.is_none());
                        match existing {
                            Some(n) => {
                                let kids = std::mem::take(&mut t.nodes[n].children);
                                t.nodes[n] = Node {
                                    children: kids,
                                    ..node
                                };
                            }
                            None => {
                                let n = t.push(node);
                                t.nodes[parent].children.push(n);
                                if dir {
                                    index.entry(key).or_insert(n);
                                }
                            }
                        }
                    }
                }
            }
        }
        // Folders first, then by name; live before deleted.
        for i in 0..t.nodes.len() {
            let mut kids = std::mem::take(&mut t.nodes[i].children);
            kids.sort_by(|&a, &b| {
                let (x, y) = (&t.nodes[a], &t.nodes[b]);
                y.dir
                    .cmp(&x.dir)
                    .then(x.made_up.cmp(&y.made_up))
                    .then_with(|| x.name.to_lowercase().cmp(&y.name.to_lowercase()))
                    .then(x.deleted.cmp(&y.deleted))
            });
            t.nodes[i].children = kids;
        }
        t
    }

    fn push(&mut self, n: Node) -> usize {
        self.nodes.push(n);
        self.nodes.len() - 1
    }

    /// Whether node `i` is listed: deleted ones only with `deleted`.
    pub fn visible(&self, i: usize, deleted: bool) -> bool {
        deleted || !self.nodes[i].deleted
    }

    /// The listed children of node `i`.
    pub fn children(&self, i: usize, deleted: bool) -> Vec<usize> {
        self.nodes[i]
            .children
            .iter()
            .copied()
            .filter(|&c| self.visible(c, deleted))
            .collect()
    }

    /// Up to `max` listed nodes whose name contains `query` (any case).
    pub fn search(&self, query: &str, deleted: bool, max: usize) -> Vec<usize> {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut stack: Vec<usize> = self.roots.iter().rev().copied().collect();
        while let Some(i) = stack.pop() {
            if out.len() >= max {
                break;
            }
            let n = &self.nodes[i];
            if n.state != State::Volume && n.name.to_lowercase().contains(&q) {
                out.push(i);
            }
            stack.extend(self.children(i, deleted).into_iter().rev());
        }
        out
    }
}

/// What a scan found.
#[derive(Debug, Clone)]
pub struct Scanned {
    pub image: PathBuf,
    pub map: Option<PathBuf>,
    /// `mbr`, `gpt`, `none` or `unknown`.
    pub table: String,
    pub volumes: Vec<Volume>,
    pub tree: Tree,
    /// One line for people: "1,204 photos intact, 12 damaged, ...".
    pub summary: String,
    /// More lines: the map, the table, volumes without a readable file system.
    pub notes: Vec<String>,
    /// No file system found.
    pub empty: bool,
    /// Lost partitions were searched for.
    pub searched: bool,
}

fn scan_progress<'a>(
    update: &'a mut dyn FnMut(Update),
    stop: &'a AtomicBool,
) -> impl FnMut(Progress) -> bool + 'a {
    move |p| {
        match p {
            Progress::Search { done, total } => update(Update::Fraction(
                Some(done as f64 / total.max(1) as f64),
                format!("Searching for lost partitions… {}", human::bytes(done)),
            )),
            Progress::Volume { index, total, .. } => update(Update::Fraction(
                Some(index.saturating_sub(1) as f64 / total.max(1) as f64),
                format!("Reading volume {index} of {total}…"),
            )),
            Progress::Extract { .. } => {}
        }
        !stop.load(Ordering::Relaxed)
    }
}

fn argv(words: &[&str], image: &Path, map: Option<&Path>) -> Vec<String> {
    let mut v: Vec<String> = words.iter().map(|s| s.to_string()).collect();
    v.insert(2.min(v.len()), image.to_string_lossy().into_owned());
    if let Some(m) = map {
        v.extend(["--map".into(), m.to_string_lossy().into_owned()]);
    }
    v
}

fn fs_count(v: &[Volume]) -> usize {
    v.iter().filter(|v| v.file_system.is_some()).count()
}

/// Read the partitions and file systems of `image` (with `map`, else one
/// found next to it), deleted files included. Searches for lost partitions
/// when `search`, or when no file system turns up otherwise.
pub fn scan(
    image: &Path,
    map: Option<&Path>,
    search: bool,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<Scanned> {
    let folder = jobs::state_job_folder("files")?;
    let label = image
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    jobs::run(
        "files",
        &label,
        &folder,
        json!({"image": image, "map": map, "search": search}),
        stop,
        update,
        |c| {
            let mut o = disk::open(image, map, true)?;
            let map_used = o.map.clone();
            let mut words = vec!["disk", "files", "--deleted"];
            if search {
                words.push("--search");
            }
            let t = c.step("List the files", &argv(&words, image, map_used.as_deref()))?;
            let (mut table, mut vols) = {
                let up = &mut *c.update;
                disk::scan(
                    &mut o,
                    search,
                    Select::All,
                    true,
                    &mut scan_progress(up, c.stop),
                )?
            };
            c.end(
                "List the files",
                t,
                &json!({"volumes": vols.len(), "file_systems": fs_count(&vols)}),
            )?;
            let mut searched = search;
            if fs_count(&vols) == 0 && !search {
                let words = ["disk", "files", "--deleted", "--search"];
                let t = c.step(
                    "Search for lost partitions",
                    &argv(&words, image, map_used.as_deref()),
                )?;
                c.check()?;
                let up = &mut *c.update;
                (table, vols) = disk::scan(
                    &mut o,
                    true,
                    Select::All,
                    true,
                    &mut scan_progress(up, c.stop),
                )?;
                searched = true;
                c.end(
                    "Search for lost partitions",
                    t,
                    &json!({"volumes": vols.len(), "file_systems": fs_count(&vols)}),
                )?;
            }
            Ok(scanned(&o, image, &table, vols, searched))
        },
        |s| s.summary.clone(),
    )
}

/// A scan's result for people.
pub fn scanned(
    o: &Opened,
    image: &Path,
    table: &PartitionTable,
    vols: Vec<Volume>,
    searched: bool,
) -> Scanned {
    let tree = Tree::build(&vols);
    let t = disk::totals(&vols);
    let empty = fs_count(&vols) == 0;
    let summary = if empty {
        if searched {
            "No readable file system found, not even by searching the whole image".to_string()
        } else {
            "No readable file system found (try searching for lost partitions)".to_string()
        }
    } else {
        let s = disk::plain_summary(&t, true);
        let mut c = s.chars();
        c.next()
            .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
            .unwrap_or_default()
    };
    let mut notes = Vec::new();
    notes.push(match (&o.map, o.rescued_bytes) {
        (Some(m), Some(r)) => format!(
            "Map {}: {} of {} were read",
            m.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            human::bytes(r),
            human::bytes(o.size)
        ),
        _ => "No map: every byte counts as read".into(),
    });
    notes.push(match table.scheme.as_str() {
        "mbr" => "Partition table: MBR".to_string(),
        "gpt" => "Partition table: GPT".to_string(),
        "none" => "No partition table: the file system starts at the first byte".to_string(),
        _ if searched && !empty => {
            "No partition table: the volumes were found by searching".to_string()
        }
        _ => "No partition table found".to_string(),
    });
    for v in vols.iter().filter(|v| v.file_system.is_none()) {
        notes.push(format!(
            "{} ({}, {}): no file system this app reads",
            volume_title(v),
            v.partition
                .type_name
                .clone()
                .unwrap_or_else(|| v.partition.type_id.clone()),
            human::bytes(v.partition.length)
        ));
    }
    Scanned {
        image: image.to_owned(),
        map: o.map.clone(),
        table: table.scheme.clone(),
        volumes: vols,
        tree,
        summary,
        notes,
        empty,
        searched,
    }
}

/// One chosen row: whole folders bring everything listed in them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pick {
    pub volume: usize,
    pub path: String,
    pub deleted: bool,
    pub folder: bool,
}

impl Pick {
    pub fn of(n: &Node) -> Pick {
        Pick {
            volume: n.volume,
            path: n.path.clone(),
            deleted: n.deleted,
            folder: n.dir,
        }
    }
}

/// What to copy.
#[derive(Debug, Clone)]
pub struct Copy {
    pub image: PathBuf,
    pub map: Option<PathBuf>,
    pub volumes: Vec<Volume>,
    pub picks: Vec<Pick>,
    /// Deleted files are listed (and so copied with their folders).
    pub deleted: bool,
    /// A new or empty folder.
    pub out: PathBuf,
}

/// What copying did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Copied {
    pub out: PathBuf,
    pub files: u64,
    pub damaged: u64,
    pub deleted: u64,
    pub skipped: u64,
    pub errors: Vec<String>,
    pub cancelled: bool,
    pub verdict: String,
}

fn under(path: &str, prefix: &str) -> bool {
    prefix == "/"
        || path == prefix
        || (path.starts_with(prefix) && path.as_bytes().get(prefix.len()) == Some(&b'/'))
}

/// Whether a pick chooses entry `e` of volume `v`.
pub fn picked(picks: &[Pick], v: usize, e: &FsEntry, deleted: bool) -> bool {
    picks.iter().any(|p| {
        p.volume == v
            && if p.folder {
                // A live folder brings its live files (and, when deleted
                // files are shown, the deleted ones); a deleted folder
                // brings its deleted files.
                under(&e.path, &p.path) && (deleted || !e.deleted) && (!p.deleted || e.deleted)
            } else {
                e.path == p.path && e.deleted == p.deleted
            }
    })
}

/// `NAME-files` next to the image, numbered when that exists and is not
/// empty.
pub fn default_out(image: &Path) -> PathBuf {
    let dir = image.parent().unwrap_or(Path::new("."));
    let stem = image
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "disk".into());
    let free = |p: &Path| {
        !p.exists()
            || fs::read_dir(p)
                .map(|mut d| d.next().is_none())
                .unwrap_or(false)
    };
    let mut p = dir.join(format!("{stem}-files"));
    let mut n = 2;
    while !free(&p) {
        p = dir.join(format!("{stem}-files-{n}"));
        n += 1;
    }
    p
}

/// Copy the chosen files into `c.out`: damaged files with zeros where
/// nothing could be read (and a `.damage.json`), deleted files under
/// `_deleted/` (with a `.recovery.json`); overwritten deleted files are
/// left out. Several volumes go into one folder each.
pub fn copy(c: &Copy, stop: &AtomicBool, update: &mut dyn FnMut(Update)) -> Result<Copied> {
    let folder = jobs::state_job_folder("files-copy")?;
    let label = c
        .image
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let picks: Vec<_> = c
        .picks
        .iter()
        .map(|p| json!({"volume": p.volume, "path": p.path, "deleted": p.deleted, "folder": p.folder}))
        .collect();
    jobs::run(
        "files-copy",
        &label,
        &folder,
        json!({"image": c.image, "map": c.map, "out": c.out, "picks": picks, "deleted": c.deleted}),
        stop,
        update,
        |j| {
            let mut o = disk::open(&c.image, c.map.as_deref(), false)?;
            let mut vols: Vec<usize> = c.picks.iter().map(|p| p.volume).collect();
            vols.sort_unstable();
            vols.dedup();
            let mut res = Copied {
                out: c.out.clone(),
                ..Copied::default()
            };
            for &vi in &vols {
                let Some(v) = c.volumes.get(vi) else { continue };
                let Some(r) = &v.file_system else { continue };
                let opts = ExtractOpts {
                    include_damaged: true,
                    force: false,
                    deleted: c.deleted || c.picks.iter().any(|p| p.volume == vi && p.deleted),
                    path: None,
                };
                let pick = |e: &FsEntry| picked(&c.picks, vi, e, c.deleted);
                let entries = disk::plan(r, &opts, Some(&pick));
                let out = if vols.len() > 1 {
                    c.out.join(disk::volume_dir(&v.partition))
                } else {
                    c.out.clone()
                };
                let mut words = vec![
                    "disk".to_string(),
                    "extract".into(),
                    c.image.to_string_lossy().into_owned(),
                    "-o".into(),
                    out.to_string_lossy().into_owned(),
                    "--include-damaged".into(),
                ];
                if v.partition.number > 0 && !v.partition.found_by_search {
                    words.extend(["--partition".into(), v.partition.number.to_string()]);
                } else {
                    words.extend(["--offset".into(), v.partition.offset.to_string()]);
                }
                if opts.deleted {
                    words.push("--deleted".into());
                }
                if let Some(m) = &c.map {
                    words.extend(["--map".into(), m.to_string_lossy().into_owned()]);
                }
                let t = j.step("Copy the files out", &words)?;
                let x = {
                    let up = &mut *j.update;
                    disk::extract(&mut o, v, &entries, &out, &opts, &mut |p| {
                        if let Progress::Extract {
                            index,
                            total,
                            path,
                            bytes,
                        } = p
                        {
                            up(Update::Fraction(
                                Some(index.saturating_sub(1) as f64 / total.max(1) as f64),
                                format!("{index} of {total}: {path} ({})", human::bytes(bytes)),
                            ));
                        }
                        !stop.load(Ordering::Relaxed)
                    })?
                };
                res.files += x.report.written.len() as u64;
                res.damaged += x.report.written.iter().filter(|w| w.damaged).count() as u64;
                res.deleted += x.deleted_written;
                res.skipped += x.report.skipped.len() as u64;
                res.errors.extend(
                    x.report
                        .errors
                        .iter()
                        .map(|e| format!("{}: {}", e.path, e.reason)),
                );
                res.cancelled |= x.cancelled;
                j.end(
                    "Copy the files out",
                    t,
                    &json!({"written": x.report.written.len(), "deleted": x.deleted_written,
                            "skipped": x.report.skipped.len(), "errors": x.report.errors.len(),
                            "bytes": x.report.bytes_written, "cancelled": x.cancelled}),
                )?;
                if x.cancelled {
                    break;
                }
            }
            res.verdict = copied_verdict(&res);
            Ok(res)
        },
        |r| (r.verdict.clone(), r.damaged > 0 || !r.errors.is_empty()),
    )
}

/// The verdict of a copy in plain words.
pub fn copied_verdict(r: &Copied) -> String {
    let plural = |n: u64, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    let mut s = if r.cancelled {
        format!("Stopped after {}", plural(r.files, "file", "files"))
    } else {
        format!("Copied {}", plural(r.files, "file", "files"))
    };
    let mut extra = Vec::new();
    if r.damaged > 0 {
        extra.push(format!(
            "{} with unreadable parts filled with zeros",
            r.damaged
        ));
    }
    if r.deleted > 0 {
        extra.push(format!("{} deleted, in _deleted", r.deleted));
    }
    if r.skipped > 0 {
        extra.push(format!("{} left out", r.skipped));
    }
    if !r.errors.is_empty() {
        extra.push(plural(r.errors.len() as u64, "problem", "problems"));
    }
    if !extra.is_empty() {
        s.push_str(&format!(" ({})", extra.join(", ")));
    }
    s
}

/// The entry of a node.
pub fn entry(vols: &[Volume], r: EntryRef) -> Option<&FsEntry> {
    let fs = vols.get(r.volume)?.file_system.as_ref()?;
    if r.deleted {
        fs.deleted.get(r.index)
    } else {
        fs.entries.get(r.index)
    }
}

/// The bytes of an intact photo for its preview (up to [`PREVIEW_MAX`]).
pub fn preview(image: &Path, map: Option<&Path>, v: &Volume, e: &FsEntry) -> Result<Vec<u8>> {
    if e.size.unwrap_or(0) > PREVIEW_MAX {
        return Err("too large for a preview".into());
    }
    let mut o = disk::open(image, map, false)?;
    disk::read_file(&mut o, &v.partition, e, PREVIEW_MAX)
}

#[doc(hidden)]
pub mod demo;
#[cfg(test)]
mod tests;
