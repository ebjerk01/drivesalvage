// SPDX-License-Identifier: GPL-3.0-or-later
//! The Files page's state machine, free of any toolkit: open a disk image
//! or rescued disk with its mapfile (also qcow2, VMDK, VDI, E01, VHD(X) and
//! `.dsvol` RAID/LVM volume files), a ZFS pool from member images (dataset,
//! snapshot, txg rewind) or an Android image; list partitions and files
//! with intact / damaged / deleted ratings; copy chosen files out into a
//! new or empty folder.
//!
//! Provenance: original code over appcore's `diskfiles` and `sources`; the
//! feature set is that of the 1.0.0-rc2 desktop app's Files page.
#![forbid(unsafe_code)]

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use drivesalvage_appcore::diskfiles::{self, Copied, Pick, Scanned, State, SEARCH_MAX};
use drivesalvage_appcore::sources::{minimal, Detected, PoolView, Source, ZfsTarget};

use crate::backend::pages_b::JobEvent;
use crate::backup::Tone;
use crate::human;

/// Where the files come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// A disk image or rescued disk, a virtual disk or a `.dsvol` volume.
    #[default]
    Image,
    Zfs,
    Android,
}

impl Mode {
    pub fn index(self) -> i32 {
        match self {
            Mode::Image => 0,
            Mode::Zfs => 1,
            Mode::Android => 2,
        }
    }

    pub fn of(i: i32) -> Mode {
        match i {
            1 => Mode::Zfs,
            2 => Mode::Android,
            _ => Mode::Image,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Job {
    Scan,
    Copy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Idle,
    Working,
    Stopping,
    Done,
    Problems,
    Failed,
}

/// The tone of a file's state.
pub fn state_tone(s: State) -> Tone {
    match s {
        State::Volume => Tone::Neutral,
        State::Intact | State::Good => Tone::Good,
        State::Damaged | State::Partial => Tone::Warn,
        State::Unknown | State::Poor => Tone::Bad,
    }
}

/// One visible row of the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub index: usize,
    pub depth: usize,
    pub has_children: bool,
    pub expanded: bool,
    pub name: String,
    pub status: String,
    pub tone: Tone,
    pub size: String,
    pub detail: String,
    /// Marked for copying (Space).
    pub marked: bool,
}

/// The preview of the selected photo.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Preview {
    pub node: usize,
    pub name: String,
    pub size: String,
    pub loading: bool,
    /// The PNG; `None` while loading or when it could not be made.
    pub png: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Default)]
pub struct Files {
    pub mode: Mode,
    pub image: Option<PathBuf>,
    pub map: Option<PathBuf>,
    pub detected: Option<Detected>,
    pub detecting: bool,
    pub search: bool,
    /// ZFS: the member images, the pool they show, the txg (None: newest)
    /// and dataset (None: the root dataset) chosen.
    pub members: Vec<PathBuf>,
    pub pool: Option<Result<PoolView, String>>,
    pub pool_busy: bool,
    pub txg: Option<u64>,
    pub dataset: Option<String>,
    /// Android: the metadata slot of a `super` image.
    pub slot: u32,
    pub job: Option<Job>,
    pub phase: Phase,
    pub fraction: Option<f64>,
    pub progress: String,
    pub scanned: Option<(Source, Arc<Scanned>)>,
    pub error: Option<String>,
    expanded: HashSet<usize>,
    /// The visible rows: (node, depth).
    flat: Vec<(usize, usize)>,
    pub query: String,
    pub deleted: bool,
    pub current: usize,
    pub out: Option<PathBuf>,
    /// The output folder was chosen by the user (not the default).
    pub out_chosen: bool,
    pub copied: Option<Copied>,
    /// Marked rows (tree nodes) to copy together.
    pub marked: BTreeSet<usize>,
    pub preview: Option<Preview>,
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

impl Files {
    pub fn busy(&self) -> bool {
        matches!(self.phase, Phase::Working | Phase::Stopping)
    }

    pub fn set_mode(&mut self, m: Mode) {
        if !self.busy() {
            self.mode = m;
        }
    }

    /// A new image or rescued disk was chosen; what it is and its map come
    /// later ([`Files::set_detected`]).
    pub fn set_image(&mut self, p: PathBuf) {
        if self.busy() {
            return;
        }
        self.image = Some(p);
        self.map = None;
        self.detected = None;
        self.detecting = true;
        if !self.out_chosen {
            self.out = None;
        }
    }

    /// What the image is and its map. A ZFS member or an Android image
    /// switches to that entry point. Returns false for a late answer.
    pub fn set_detected(&mut self, p: &Path, d: Detected, map: Option<PathBuf>) -> bool {
        if self.image.as_deref() != Some(p) {
            return false;
        }
        self.detecting = false;
        match &d {
            Detected::ZfsMember(_) if self.mode != Mode::Zfs => {
                self.mode = Mode::Zfs;
                if !self.members.iter().any(|m| m == p) {
                    self.members.push(p.to_owned());
                    self.pool = None;
                }
            }
            Detected::Android(_) => self.mode = Mode::Android,
            _ => {}
        }
        self.map = map;
        self.detected = Some(d);
        true
    }

    pub fn set_map(&mut self, m: Option<PathBuf>) {
        self.map = m;
    }

    /// Add ZFS member images; returns whether the pool is to be read.
    pub fn add_members(&mut self, ps: Vec<PathBuf>) -> bool {
        let mut any = false;
        for p in ps {
            if !self.members.contains(&p) {
                self.members.push(p);
                any = true;
            }
        }
        if any {
            self.pool = None;
            self.txg = None;
            self.dataset = None;
            if !self.out_chosen {
                self.out = None;
            }
        }
        any && !self.members.is_empty()
    }

    pub fn clear_members(&mut self) {
        self.members.clear();
        self.pool = None;
        self.txg = None;
        self.dataset = None;
    }

    /// Read the pool (at the chosen txg): the members and txg.
    pub fn read_pool(&mut self) -> Option<(Vec<PathBuf>, Option<u64>)> {
        if self.members.is_empty() || self.pool_busy {
            return None;
        }
        self.pool_busy = true;
        Some((self.members.clone(), self.txg))
    }

    pub fn set_pool(&mut self, members: &[PathBuf], r: Result<PoolView, String>) -> bool {
        self.pool_busy = false;
        if members != self.members.as_slice() {
            return false;
        }
        if let Ok(p) = &r {
            // Keep the dataset when it is still there.
            if self
                .dataset
                .as_ref()
                .is_some_and(|d| !p.datasets.iter().any(|x| &x.name == d))
            {
                self.dataset = None;
            }
        }
        self.pool = Some(r);
        true
    }

    pub fn pool_view(&self) -> Option<&PoolView> {
        self.pool.as_ref().and_then(|r| r.as_ref().ok())
    }

    /// Choose txg `i` of the list (0: the newest that reads); returns
    /// whether the pool is to be read again.
    pub fn set_txg(&mut self, i: usize) -> bool {
        let t = if i == 0 {
            None
        } else {
            self.pool_view()
                .and_then(|p| p.txgs.get(i - 1))
                .map(|t| t.txg)
        };
        if t == self.txg {
            return false;
        }
        self.txg = t;
        true
    }

    /// The txg list: "Newest readable" and then every txg.
    pub fn txg_options(&self) -> Vec<String> {
        let mut v = vec![match self.pool_view().and_then(|p| p.active) {
            Some(a) if self.txg.is_none() => format!("Newest that reads (txg {a})"),
            _ => "Newest that reads".to_owned(),
        }];
        if let Some(p) = self.pool_view() {
            v.extend(p.txgs.iter().map(|t| {
                format!(
                    "txg {} · {}{}",
                    t.txg,
                    t.time,
                    if t.valid { "" } else { " · bad checksum" }
                )
            }));
        }
        v
    }

    pub fn txg_index(&self) -> usize {
        match (self.txg, self.pool_view()) {
            (Some(t), Some(p)) => p.txgs.iter().position(|x| x.txg == t).map_or(0, |i| i + 1),
            _ => 0,
        }
    }

    /// The dataset list (index 0: the pool's root dataset).
    pub fn dataset_options(&self) -> Vec<String> {
        let mut v = vec!["Root dataset".to_owned()];
        if let Some(p) = self.pool_view() {
            v.extend(p.datasets.iter().map(|d| {
                format!(
                    "{} · {} · {}{}",
                    d.name,
                    d.kind,
                    human::bytes(d.referenced),
                    if d.encrypted { " · encrypted" } else { "" }
                )
            }));
        }
        v
    }

    pub fn dataset_index(&self) -> usize {
        match (&self.dataset, self.pool_view()) {
            (Some(d), Some(p)) => p
                .datasets
                .iter()
                .position(|x| &x.name == d)
                .map_or(0, |i| i + 1),
            _ => 0,
        }
    }

    pub fn set_dataset(&mut self, i: usize) {
        self.dataset = if i == 0 {
            None
        } else {
            self.pool_view()
                .and_then(|p| p.datasets.get(i - 1))
                .map(|d| d.name.clone())
        };
    }

    pub fn set_slot(&mut self, s: u32) {
        self.slot = s.min(1);
    }

    /// What the page reads, from the entry point's settings.
    pub fn source(&self) -> Option<Source> {
        match self.mode {
            Mode::Image => Some(Source::Image {
                image: self.image.clone()?,
                map: self.map.clone(),
            }),
            Mode::Android => Some(Source::Android {
                image: self.image.clone()?,
                slot: self.slot,
            }),
            Mode::Zfs => (!self.members.is_empty()).then(|| {
                Source::Zfs(ZfsTarget {
                    members: self.members.clone(),
                    // "Newest that reads": the txg the pool was read at, so
                    // the listing, its header and the pool panel name the
                    // same one.
                    txg: self.txg.or_else(|| self.pool_view().and_then(|p| p.active)),
                    dataset: self.dataset.clone(),
                    deleted: true,
                })
            }),
        }
    }

    /// The chosen dataset when it is a ZFS volume (a zvol: a disk image of
    /// its own, copied out rather than listed).
    pub fn volume(&self) -> Option<ZfsTarget> {
        if self.mode != Mode::Zfs {
            return None;
        }
        let d = self.dataset.as_ref()?;
        let p = self.pool_view()?;
        if !p
            .datasets
            .iter()
            .any(|x| &x.name == d && x.kind == "volume")
        {
            return None;
        }
        match self.source()? {
            Source::Zfs(t) => Some(t),
            _ => None,
        }
    }

    /// Why the files cannot be read now.
    pub fn scan_blocker(&self) -> Option<String> {
        if self.busy() {
            return Some("A job is running".into());
        }
        match self.mode {
            Mode::Image | Mode::Android if self.image.is_none() => {
                return Some("Choose an image or a rescued disk".into())
            }
            Mode::Image | Mode::Android if self.detecting => {
                return Some("Looking at the image…".into())
            }
            Mode::Zfs if self.members.is_empty() => {
                return Some("Add the pool's member images".into())
            }
            Mode::Zfs if self.pool_busy || self.pool.is_none() => {
                return Some("Reading the pool…".into())
            }
            Mode::Zfs => {
                if let Some(Err(e)) = &self.pool {
                    return Some(format!("The pool cannot be read: {e}"));
                }
                let enc = self.pool_view().is_some_and(|p| {
                    p.datasets
                        .iter()
                        .any(|d| d.encrypted && Some(&d.name) == self.dataset.as_ref())
                });
                if enc {
                    return Some(
                        "This dataset is encrypted: it is listed, not decrypted (no keys are used)"
                            .into(),
                    );
                }
                if self.volume().is_some() {
                    return Some(
                        "This dataset is a volume (a disk image of its own): copy it out, then its files are read from that image"
                            .into(),
                    );
                }
            }
            _ => {}
        }
        None
    }

    /// Start reading the files.
    pub fn scan(&mut self) -> Option<(Source, bool)> {
        if self.scan_blocker().is_some() {
            return None;
        }
        let s = self.source()?;
        self.job = Some(Job::Scan);
        self.phase = Phase::Working;
        self.fraction = None;
        self.progress = "Reading the partitions and file systems…".into();
        self.error = None;
        self.copied = None;
        Some((s, self.search))
    }

    pub fn stop(&mut self) -> bool {
        if self.phase != Phase::Working {
            return false;
        }
        self.phase = Phase::Stopping;
        true
    }

    pub fn event(&mut self, e: JobEvent) {
        match e {
            JobEvent::Fraction(f, s) => {
                self.fraction = f.map(|f| f.clamp(0.0, 1.0));
                self.progress = s;
            }
            JobEvent::Step(s) => self.progress = s,
            _ => {}
        }
    }

    fn has_problems(s: &Scanned) -> bool {
        s.tree
            .nodes
            .iter()
            .any(|n| !n.deleted && matches!(n.state, State::Damaged | State::Unknown))
    }

    pub fn scanned(&mut self, src: Source, r: Result<Scanned, String>) {
        self.job = None;
        match r {
            Ok(s) => {
                self.phase = if s.empty || Self::has_problems(&s) {
                    Phase::Problems
                } else {
                    Phase::Done
                };
                self.expanded.clear();
                if s.tree.roots.len() <= 4 {
                    self.expanded.extend(s.tree.roots.iter().copied());
                }
                self.current = 0;
                self.marked.clear();
                self.preview = None;
                self.scanned = Some((src, Arc::new(s)));
                self.reflow();
            }
            Err(e) => {
                self.phase = Phase::Failed;
                self.error = Some(e);
            }
        }
    }

    pub fn tree(&self) -> Option<&Scanned> {
        self.scanned.as_ref().map(|(_, s)| s.as_ref())
    }

    /// Recompute the visible rows (after expand, search or the deleted
    /// switch).
    fn reflow(&mut self) {
        self.flat.clear();
        let Some((_, s)) = &self.scanned else {
            return;
        };
        let t = &s.tree;
        if !self.query.trim().is_empty() {
            self.flat = t
                .search(&self.query, self.deleted, SEARCH_MAX)
                .into_iter()
                .map(|i| (i, 0))
                .collect();
        } else {
            let mut stack: Vec<(usize, usize)> = t.roots.iter().rev().map(|&r| (r, 0)).collect();
            while let Some((i, d)) = stack.pop() {
                if !t.visible(i, self.deleted) {
                    continue;
                }
                self.flat.push((i, d));
                if self.expanded.contains(&i) {
                    for c in t.children(i, self.deleted).into_iter().rev() {
                        stack.push((c, d + 1));
                    }
                }
            }
        }
        self.current = self.current.min(self.flat.len().saturating_sub(1));
    }

    pub fn len(&self) -> usize {
        self.flat.len()
    }

    pub fn is_empty(&self) -> bool {
        self.flat.is_empty()
    }

    pub fn set_query(&mut self, q: &str) {
        self.query = q.to_owned();
        self.current = 0;
        self.reflow();
    }

    pub fn set_deleted(&mut self, v: bool) {
        self.deleted = v;
        self.reflow();
    }

    /// Open or close row `row`; returns whether anything changed.
    pub fn toggle(&mut self, row: usize) -> bool {
        let Some(&(i, _)) = self.flat.get(row) else {
            return false;
        };
        let has = self
            .tree()
            .is_some_and(|s| !s.tree.children(i, self.deleted).is_empty());
        if !has || !self.query.trim().is_empty() {
            return false;
        }
        if !self.expanded.remove(&i) {
            self.expanded.insert(i);
        }
        self.reflow();
        true
    }

    /// Rows `first .. first + count`.
    pub fn rows(&self, first: usize, count: usize) -> Vec<Row> {
        let Some(s) = self.tree() else {
            return Vec::new();
        };
        let t = &s.tree;
        let searching = !self.query.trim().is_empty();
        (first.min(self.flat.len())..(first + count).min(self.flat.len()))
            .map(|k| {
                let (i, depth) = self.flat[k];
                let n = &t.nodes[i];
                let kids = !t.children(i, self.deleted).is_empty();
                let name = if searching && n.state != State::Volume {
                    n.path.trim_start_matches('/').to_owned()
                } else {
                    n.name.clone()
                };
                let (status, detail) = if n.state == State::Volume {
                    ("VOLUME".to_owned(), n.detail.clone())
                } else if n.dir && n.state == State::Intact {
                    (
                        String::new(),
                        n.mtime.as_deref().map(mtime).unwrap_or_default(),
                    )
                } else {
                    let mut d = n.mtime.as_deref().map(mtime).unwrap_or_default();
                    if !n.detail.is_empty() {
                        if !d.is_empty() {
                            d.push_str(" · ");
                        }
                        d.push_str(&n.detail);
                    }
                    (n.state.label().to_owned(), d)
                };
                Row {
                    index: k,
                    depth,
                    has_children: kids && !searching,
                    expanded: self.expanded.contains(&i),
                    name: if n.made_up || n.reconstructed {
                        format!("{name} (rebuilt)")
                    } else {
                        name
                    },
                    status,
                    tone: state_tone(n.state),
                    size: if n.dir {
                        String::new()
                    } else {
                        n.size.map(human::bytes).unwrap_or_default()
                    },
                    detail,
                    marked: self.marked.contains(&i),
                }
            })
            .collect()
    }

    /// Space: mark or unmark row `row` for copying.
    pub fn mark(&mut self, row: usize) -> bool {
        let Some(&(i, _)) = self.flat.get(row) else {
            return false;
        };
        if self.busy() {
            return false;
        }
        if !self.marked.remove(&i) {
            self.marked.insert(i);
        }
        true
    }

    pub fn clear_marks(&mut self) {
        self.marked.clear();
    }

    /// "Copy 3 marked" or "Copy selected".
    pub fn copy_text(&self) -> String {
        match self.marked.len() {
            0 => "Copy selected".into(),
            n => format!("Copy {n} marked"),
        }
    }

    /// The photo to preview now: the selected row, an intact photo of a
    /// disk image.
    fn preview_node(&self) -> Option<usize> {
        let (src, s) = self.scanned.as_ref()?;
        if !matches!(src, Source::Image { .. }) {
            return None;
        }
        let (i, _) = *self.flat.get(self.current)?;
        let n = s.tree.nodes.get(i)?;
        (n.is_photo() && matches!(n.state, State::Intact | State::Good)).then_some(i)
    }

    /// Ask for the selected photo's preview when the selection changed:
    /// (source, scan, node).
    pub fn preview_request(&mut self) -> Option<(Source, Arc<Scanned>, usize)> {
        let Some(i) = self.preview_node() else {
            self.preview = None;
            return None;
        };
        if self.preview.as_ref().is_some_and(|p| p.node == i) {
            return None;
        }
        let (src, s) = self.scanned.clone()?;
        let n = &s.tree.nodes[i];
        self.preview = Some(Preview {
            node: i,
            name: n.name.clone(),
            size: n.size.map(human::bytes).unwrap_or_default(),
            loading: true,
            png: None,
        });
        Some((src, s, i))
    }

    /// The preview of node `node` arrived (ignored when the selection moved
    /// on).
    pub fn preview_done(&mut self, node: usize, r: Result<Vec<u8>, String>) {
        if let Some(p) = self.preview.as_mut().filter(|p| p.node == node) {
            p.loading = false;
            p.png = r.ok();
        }
    }

    pub fn set_current(&mut self, row: usize) {
        self.current = row.min(self.flat.len().saturating_sub(1));
    }

    /// The selected node.
    pub fn selected(&self) -> Option<&diskfiles::Node> {
        let (i, _) = *self.flat.get(self.current)?;
        self.tree()?.tree.nodes.get(i)
    }

    /// "Selected: /DCIM/IMG_0001.JPG (Damaged — parts could not be read)".
    pub fn selection_text(&self) -> String {
        if !self.marked.is_empty() {
            let Some(s) = self.tree() else {
                return String::new();
            };
            let folders = self
                .marked
                .iter()
                .filter(|&&i| s.tree.nodes.get(i).is_some_and(|n| n.dir))
                .count();
            let files = self.marked.len() - folders;
            let mut parts = Vec::new();
            if files > 0 {
                parts.push(human::plural(files as u64, "file", "files"));
            }
            if folders > 0 {
                parts.push(human::plural(folders as u64, "folder", "folders"));
            }
            return format!(
                "Marked: {} (Space marks or unmarks a row)",
                parts.join(" and ")
            );
        }
        match self.selected() {
            Some(n) if n.state == State::Volume => {
                format!("Selected: {} (everything on it)", n.name)
            }
            Some(n) => format!(
                "Selected: {}{}",
                n.path,
                if n.state.explain().is_empty() || n.state == State::Intact {
                    String::new()
                } else {
                    format!(" — {}", n.state.explain())
                }
            ),
            None => String::new(),
        }
    }

    /// Where copies go now: the chosen folder or the default next to the
    /// image (`default` computes it).
    pub fn out_or(&mut self, default: impl FnOnce(&Path) -> PathBuf) -> Option<PathBuf> {
        if self.out.is_none() {
            let base = self.tree().map(|s| s.image.clone())?;
            self.out = Some(default(&base));
        }
        self.out.clone()
    }

    pub fn set_out(&mut self, p: PathBuf) {
        self.out = Some(p);
        self.out_chosen = true;
    }

    /// Why nothing can be copied now.
    pub fn copy_blocker(&self) -> Option<String> {
        if self.busy() {
            return Some("A job is running".into());
        }
        match self.tree() {
            None => Some("Read the files first".into()),
            Some(s) if s.empty => Some("There are no files to copy".into()),
            _ => None,
        }
    }

    /// Start a copy of the selection (`all`: everything) into `out`.
    pub fn copy(
        &mut self,
        all: bool,
        out: PathBuf,
    ) -> Option<(Source, Arc<Scanned>, Vec<Pick>, bool)> {
        if self.copy_blocker().is_some() {
            return None;
        }
        let (src, s) = self.scanned.clone()?;
        let picks: Vec<Pick> = if all {
            s.tree
                .roots
                .iter()
                .map(|&r| Pick::of(&s.tree.nodes[r]))
                .collect()
        } else if !self.marked.is_empty() {
            minimal(
                &self
                    .marked
                    .iter()
                    .filter_map(|&i| s.tree.nodes.get(i))
                    .map(Pick::of)
                    .collect::<Vec<_>>(),
            )
        } else {
            vec![Pick::of(self.selected()?)]
        };
        self.out = Some(out);
        self.job = Some(Job::Copy);
        self.phase = Phase::Working;
        self.fraction = None;
        self.progress = "Copying…".into();
        self.error = None;
        self.copied = None;
        Some((src, s, picks, self.deleted))
    }

    pub fn copy_done(&mut self, r: Result<Copied, String>) {
        self.job = None;
        match r {
            Ok(c) => {
                self.phase = if c.damaged == 0 && c.errors.is_empty() && !c.cancelled {
                    Phase::Done
                } else {
                    Phase::Problems
                };
                self.copied = Some(c);
                // The next copy needs a new folder.
                if !self.out_chosen {
                    self.out = None;
                } else {
                    self.out_chosen = false;
                    self.out = None;
                }
            }
            Err(e) => {
                self.phase = Phase::Failed;
                self.error = Some(e);
            }
        }
    }

    pub fn headline(&self) -> (String, Tone) {
        match self.phase {
            Phase::Working => (self.progress.clone(), Tone::Accent),
            Phase::Stopping => ("Stopping after the current file…".into(), Tone::Warn),
            Phase::Failed => (
                self.error.clone().unwrap_or_else(|| "Failed".into()),
                Tone::Bad,
            ),
            Phase::Done | Phase::Problems => {
                let tone = if self.phase == Phase::Done {
                    Tone::Good
                } else {
                    Tone::Warn
                };
                match (&self.copied, self.tree()) {
                    (Some(c), _) => (c.verdict.clone(), tone),
                    (None, Some(s)) => (s.summary.clone(), tone),
                    _ => (String::new(), Tone::Neutral),
                }
            }
            Phase::Idle => (
                self.scan_blocker().unwrap_or_else(|| {
                    "Ready: Read files lists every partition and file, with what could be read of each.".into()
                }),
                Tone::Neutral,
            ),
        }
    }

    pub fn status(&self) -> crate::status::Status {
        use crate::status::Status;
        match self.phase {
            Phase::Idle => Status::idle(
                false,
                self.scan_blocker().is_none() || self.copy_blocker().is_none(),
            ),
            Phase::Working => Status::Working,
            Phase::Stopping => Status::Stopping,
            Phase::Done => Status::Complete,
            Phase::Problems if self.copied.as_ref().is_some_and(|c| c.cancelled) => Status::Stopped,
            Phase::Problems => Status::Damaged,
            Phase::Failed => Status::Failed,
        }
    }

    pub fn word(&self) -> (&'static str, Tone) {
        self.status().pair()
    }

    /// What the source panel says about the input.
    pub fn source_text(&self) -> String {
        match self.mode {
            Mode::Zfs => match &self.pool {
                Some(Ok(p)) => format!(
                    "Pool {} · {} member{} · {} txg{} · {} dataset{}{}",
                    p.name,
                    self.members.len(),
                    if self.members.len() == 1 { "" } else { "s" },
                    p.txgs.len(),
                    if p.txgs.len() == 1 { "" } else { "s" },
                    p.datasets.len(),
                    if p.datasets.len() == 1 { "" } else { "s" },
                    p.notes
                        .first()
                        .map(|n| format!("\n{n}"))
                        .unwrap_or_default()
                ),
                Some(Err(e)) => e.clone(),
                None if self.pool_busy => "Reading the labels and uberblocks…".into(),
                None => String::new(),
            },
            _ => match (&self.detected, self.detecting) {
                (_, true) => "Looking at the image…".into(),
                (Some(d), _) => d.text(),
                _ => String::new(),
            },
        }
    }

    pub fn map_text(&self) -> String {
        match (&self.map, &self.detected) {
            (Some(m), _) => file_name(m),
            (None, Some(Detected::Container(_) | Detected::Volume)) => {
                "Not used: the container or the volume's members carry their own damage".into()
            }
            _ => String::new(),
        }
    }

    /// The figures of the copy.
    pub fn copy_stats(&self) -> Vec<(String, String, Tone)> {
        let Some(c) = &self.copied else {
            return Vec::new();
        };
        vec![
            ("Copied".into(), human::count(c.files), Tone::Good),
            (
                "With unreadable parts".into(),
                human::count(c.damaged),
                if c.damaged > 0 {
                    Tone::Warn
                } else {
                    Tone::Neutral
                },
            ),
            (
                "Deleted, recovered".into(),
                human::count(c.deleted),
                Tone::Neutral,
            ),
            ("Left out".into(), human::count(c.skipped), Tone::Neutral),
            (
                "Problems".into(),
                human::count(c.errors.len() as u64),
                if c.errors.is_empty() {
                    Tone::Neutral
                } else {
                    Tone::Bad
                },
            ),
        ]
    }
}

/// A PNG as RGBA pixels: (width, height, pixels); `None` when it does not
/// decode or is unreasonably large.
pub fn png_rgba(png: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut d = ::png::Decoder::new(std::io::Cursor::new(png));
    d.set_transformations(::png::Transformations::EXPAND | ::png::Transformations::STRIP_16);
    let mut r = d.read_info().ok()?;
    let (w, h) = (r.info().width, r.info().height);
    if w == 0 || h == 0 || w > 4096 || h > 4096 {
        return None;
    }
    let mut buf = vec![0; r.output_buffer_size()?];
    let info = r.next_frame(&mut buf).ok()?;
    let src = &buf[..info.line_size * h as usize];
    let mut out = Vec::with_capacity((w * h * 4) as usize);
    for row in src.chunks(info.line_size) {
        let px = row;
        match info.color_type {
            ::png::ColorType::Rgba => out.extend_from_slice(&px[..w as usize * 4]),
            ::png::ColorType::Rgb => {
                for c in px[..w as usize * 3].chunks(3) {
                    out.extend_from_slice(&[c[0], c[1], c[2], 255]);
                }
            }
            ::png::ColorType::GrayscaleAlpha => {
                for c in px[..w as usize * 2].chunks(2) {
                    out.extend_from_slice(&[c[0], c[0], c[0], c[1]]);
                }
            }
            ::png::ColorType::Grayscale => {
                for &g in &px[..w as usize] {
                    out.extend_from_slice(&[g, g, g, 255]);
                }
            }
            ::png::ColorType::Indexed => return None,
        }
    }
    Some((w, h, out))
}

/// `2024-05-01T10:11:12Z` → `2024-05-01 10:11`.
fn mtime(s: &str) -> String {
    s.replace('T', " ").chars().take(16).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivesalvage_appcore::sources::{tree_of, DatasetRow, Item, Txg};

    fn scan_of(items: Vec<Item>) -> Scanned {
        Scanned {
            image: "/img/disk.img".into(),
            map: None,
            table: "gpt".into(),
            volumes: Vec::new(),
            tree: tree_of(vec![("Partition 1".into(), "FAT32".into(), items)]),
            summary: "3 files".into(),
            notes: Vec::new(),
            empty: false,
            searched: false,
        }
    }

    fn item(p: &str, dir: bool, state: State, deleted: bool) -> Item {
        Item {
            components: p
                .trim_start_matches('/')
                .split('/')
                .map(str::to_owned)
                .collect(),
            dir,
            size: (!dir).then_some(2048),
            state,
            deleted,
            mtime: Some("2024-05-01T10:11:12Z".into()),
            detail: String::new(),
        }
    }

    #[test]
    fn image_tree_expand_search_select_and_copy() {
        let mut f = Files::default();
        assert!(f.scan().is_none());
        f.set_image("/img/disk.img".into());
        assert_eq!(f.scan_blocker().unwrap(), "Looking at the image…");
        assert!(!f.set_detected(Path::new("/other"), Detected::Raw, None));
        assert!(f.set_detected(
            Path::new("/img/disk.img"),
            Detected::Raw,
            Some("/img/disk.map".into())
        ));
        let (src, _) = f.scan().unwrap();
        assert_eq!(
            src,
            Source::Image {
                image: "/img/disk.img".into(),
                map: Some("/img/disk.map".into())
            }
        );
        f.event(JobEvent::Fraction(
            Some(0.5),
            "Reading volume 1 of 2…".into(),
        ));
        assert_eq!(f.headline().0, "Reading volume 1 of 2…");
        f.scanned(
            src,
            Ok(scan_of(vec![
                item("/DCIM", true, State::Intact, false),
                item("/DCIM/a.jpg", false, State::Intact, false),
                item("/DCIM/b.jpg", false, State::Damaged, false),
                item("/old.txt", false, State::Good, true),
            ])),
        );
        assert_eq!(f.phase, Phase::Problems);
        // The volume is open (one root): volume, DCIM.
        assert_eq!(f.len(), 2);
        assert!(f.toggle(1));
        assert_eq!(f.len(), 4);
        let rows = f.rows(0, 10);
        assert_eq!(rows[3].status, "Damaged");
        assert_eq!(rows[3].tone, Tone::Warn);
        assert_eq!(rows[2].detail, "2024-05-01 10:11");
        f.set_deleted(true);
        assert_eq!(f.len(), 5);
        f.set_query("B.JPG");
        assert_eq!(f.len(), 1);
        assert_eq!(f.rows(0, 1)[0].name, "DCIM/b.jpg");
        f.set_current(0);
        assert!(f.selection_text().contains("/DCIM/b.jpg"));
        let out = f.out_or(|i| i.with_file_name("disk-files")).unwrap();
        assert_eq!(out, PathBuf::from("/img/disk-files"));
        let (_, _, picks, deleted) = f.copy(false, out.clone()).unwrap();
        assert!(deleted);
        assert_eq!(picks[0].path, "/DCIM/b.jpg");
        assert!(f.copy(true, out).is_none(), "busy");
        f.copy_done(Ok(Copied {
            files: 1,
            damaged: 1,
            verdict: "Copied 1 file".into(),
            ..Copied::default()
        }));
        assert_eq!(f.phase, Phase::Problems);
        assert_eq!(f.headline().0, "Copied 1 file");
        assert!(f.out.is_none(), "a new folder next time");
        let (_, _, picks, _) = f.copy(true, "/x".into()).unwrap();
        assert_eq!(picks[0].path, "/");
    }

    #[test]
    fn marks_copy_together_and_photos_preview() {
        let mut f = Files::default();
        f.set_image("/img/disk.img".into());
        f.set_detected(Path::new("/img/disk.img"), Detected::Raw, None);
        let (src, _) = f.scan().unwrap();
        f.scanned(
            src,
            Ok(scan_of(vec![
                item("/DCIM", true, State::Intact, false),
                item("/DCIM/a.jpg", false, State::Intact, false),
                item("/DCIM/b.jpg", false, State::Damaged, false),
                item("/notes.txt", false, State::Intact, false),
            ])),
        );
        f.toggle(1);
        // volume, DCIM, a.jpg, b.jpg, notes.txt
        assert_eq!(f.len(), 5);
        assert_eq!(f.copy_text(), "Copy selected");
        // The volume row has no preview.
        assert!(f.preview_request().is_none());
        f.set_current(2);
        let (_, _, node) = f.preview_request().unwrap();
        assert!(f.preview.as_ref().unwrap().loading);
        assert!(f.preview_request().is_none(), "asked once");
        f.preview_done(node, Ok(vec![1, 2, 3]));
        assert_eq!(
            f.preview.as_ref().unwrap().png.as_deref(),
            Some(&[1u8, 2, 3][..])
        );
        // A damaged photo and a text file: none.
        f.set_current(3);
        assert!(f.preview_request().is_none());
        assert!(f.preview.is_none());
        f.preview_done(node, Ok(vec![9]));
        assert!(f.preview.is_none(), "late answers are dropped");
        // Mark a.jpg, notes.txt and DCIM: a.jpg is inside DCIM.
        assert!(f.mark(2));
        assert!(f.mark(4));
        assert!(f.mark(1));
        assert!(!f.mark(99));
        assert_eq!(f.copy_text(), "Copy 3 marked");
        assert!(f.rows(0, 5)[2].marked);
        assert!(!f.rows(0, 5)[3].marked);
        assert_eq!(
            f.selection_text(),
            "Marked: 2 files and 1 folder (Space marks or unmarks a row)"
        );
        let (_, _, picks, _) = f.copy(false, "/out".into()).unwrap();
        let mut paths: Vec<_> = picks.iter().map(|p| p.path.as_str()).collect();
        paths.sort();
        assert_eq!(paths, ["/DCIM", "/notes.txt"]);
        assert!(!f.mark(2), "not while copying");
        f.copy_done(Ok(Copied::default()));
        f.mark(1);
        assert_eq!(f.copy_text(), "Copy 2 marked");
        f.clear_marks();
        assert_eq!(f.copy_text(), "Copy selected");
    }

    #[test]
    fn png_decodes_to_rgba() {
        let mut png = Vec::new();
        {
            let mut e = ::png::Encoder::new(&mut png, 2, 1);
            e.set_color(::png::ColorType::Rgb);
            e.set_depth(::png::BitDepth::Eight);
            let mut w = e.write_header().unwrap();
            w.write_image_data(&[255, 0, 0, 0, 0, 255]).unwrap();
        }
        let (w, h, px) = png_rgba(&png).unwrap();
        assert_eq!((w, h), (2, 1));
        assert_eq!(px, [255, 0, 0, 255, 0, 0, 255, 255]);
        assert!(png_rgba(b"not a png").is_none());
    }

    #[test]
    fn zfs_members_txg_and_datasets() {
        let mut f = Files::default();
        f.set_image("/img/m1.img".into());
        f.set_detected(
            Path::new("/img/m1.img"),
            Detected::ZfsMember("tank".into()),
            None,
        );
        assert_eq!(f.mode, Mode::Zfs);
        assert_eq!(f.members.len(), 1);
        assert!(f.add_members(vec!["/img/m2.img".into(), "/img/m1.img".into()]));
        assert_eq!(f.scan_blocker().unwrap(), "Reading the pool…");
        let (m, t) = f.read_pool().unwrap();
        assert!(t.is_none());
        assert!(f.read_pool().is_none());
        let view = PoolView {
            name: "tank".into(),
            txgs: vec![
                Txg {
                    txg: 90,
                    time: "t2".into(),
                    valid: true,
                },
                Txg {
                    txg: 80,
                    time: "t1".into(),
                    valid: false,
                },
            ],
            active: Some(90),
            datasets: vec![
                DatasetRow {
                    name: "tank/home".into(),
                    kind: "filesystem".into(),
                    referenced: 10,
                    created: String::new(),
                    encrypted: false,
                },
                DatasetRow {
                    name: "tank/secret".into(),
                    kind: "filesystem".into(),
                    referenced: 10,
                    created: String::new(),
                    encrypted: true,
                },
            ],
            notes: Vec::new(),
        };
        assert!(f.set_pool(&m, Ok(view)));
        assert_eq!(f.txg_options().len(), 3);
        assert!(f.txg_options()[0].contains("txg 90"));
        // "Newest that reads" lists the txg the pool was read at.
        match f.source() {
            Some(Source::Zfs(t)) => assert_eq!(t.txg, Some(90)),
            _ => panic!("not zfs"),
        }
        assert!(f.set_txg(2));
        assert_eq!(f.txg, Some(80));
        assert_eq!(f.txg_index(), 2);
        f.set_dataset(2);
        assert!(f.scan_blocker().unwrap().contains("encrypted"));
        f.set_dataset(1);
        assert_eq!(f.dataset_index(), 1);
        let (src, _) = f.scan().unwrap();
        match src {
            Source::Zfs(t) => {
                assert_eq!(t.txg, Some(80));
                assert_eq!(t.dataset.as_deref(), Some("tank/home"));
                assert_eq!(t.members.len(), 2);
            }
            _ => panic!("not zfs"),
        }
        f.scanned(
            Source::Image {
                image: "/x".into(),
                map: None,
            },
            Err("no MOS".into()),
        );
        assert_eq!(f.headline(), ("no MOS".into(), Tone::Bad));
    }
}
