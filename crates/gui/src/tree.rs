// SPDX-License-Identifier: GPL-3.0-or-later
//! The file tree of a backup's file report (`disc files --json`), flattened
//! to the visible rows of the TreeTable component. Folders show the worst
//! state of what they hold and open on demand; only the rows in view are
//! handed to the UI.
//!
//! Provenance: original code over the report format of
//! `drivesalvage-discfs` (docs/DISCFS.md).
#![forbid(unsafe_code)]

use std::collections::BTreeMap;

use serde_json::Value;

use crate::backup::Tone;
use crate::human;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum State {
    Intact,
    Unknown,
    Damaged,
    Lost,
}

impl State {
    pub fn label(self) -> &'static str {
        match self {
            State::Intact => "Intact",
            State::Unknown => "Unknown",
            State::Damaged => "Damaged",
            State::Lost => "Lost",
        }
    }

    pub fn tone(self) -> Tone {
        match self {
            State::Intact => Tone::Good,
            State::Unknown => Tone::Unknown,
            State::Damaged => Tone::Warn,
            State::Lost => Tone::Bad,
        }
    }
}

#[derive(Debug, Clone)]
struct Node {
    name: String,
    dir: bool,
    state: State,
    size: u64,
    bad_bytes: u64,
    detail: String,
    children: Vec<usize>,
    expanded: bool,
    depth: usize,
    parent: Option<usize>,
    /// An intact file is in it (folders) or it is one.
    any_intact: bool,
}

/// Which files the tree shows (the GTK app's "Show" choice).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Filter {
    #[default]
    All,
    /// Damaged, lost and unknown files (and the folders that hold them).
    Bad,
    /// Intact files only.
    Intact,
}

impl Filter {
    pub fn from_index(i: i32) -> Filter {
        match i {
            1 => Filter::Bad,
            2 => Filter::Intact,
            _ => Filter::All,
        }
    }

    pub fn index(self) -> i32 {
        match self {
            Filter::All => 0,
            Filter::Bad => 1,
            Filter::Intact => 2,
        }
    }
}

/// One visible row.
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
}

/// The most entries taken from a report (a hostile report cannot make the
/// app allocate without bound).
pub const MAX_ENTRIES: usize = 500_000;

#[derive(Debug, Clone, Default)]
pub struct FileTree {
    nodes: Vec<Node>,
    roots: Vec<usize>,
    /// The visible rows, as node indices.
    visible: Vec<usize>,
    filter: Filter,
}

impl FileTree {
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn len(&self) -> usize {
        self.visible.len()
    }

    /// Every file and folder of `report["entries"]`.
    pub fn from_report(report: &Value) -> FileTree {
        let mut t = FileTree::default();
        let mut by_path: BTreeMap<String, usize> = BTreeMap::new();
        let entries = report["entries"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for e in entries.iter().take(MAX_ENTRIES) {
            let Some(path) = e["path"].as_str() else {
                continue;
            };
            let kind = e["kind"].as_str().unwrap_or("file");
            let status = e["status"].as_str().unwrap_or("");
            let state = match (kind, status) {
                ("lost", _) => State::Lost,
                (_, "damaged") => State::Damaged,
                (_, "unknown") => State::Unknown,
                _ => State::Intact,
            };
            let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).take(64).collect();
            if parts.is_empty() {
                continue;
            }
            let mut parent: Option<usize> = None;
            let mut key = String::new();
            for (depth, part) in parts.iter().enumerate() {
                key.push('/');
                key.push_str(part);
                let last = depth + 1 == parts.len();
                let idx = match by_path.get(&key) {
                    Some(&i) => i,
                    None => {
                        let i = t.nodes.len();
                        t.nodes.push(Node {
                            name: (*part).chars().take(255).collect(),
                            dir: !last || kind == "directory",
                            state: State::Intact,
                            size: 0,
                            bad_bytes: 0,
                            detail: String::new(),
                            children: Vec::new(),
                            expanded: false,
                            depth,
                            parent,
                            any_intact: false,
                        });
                        by_path.insert(key.clone(), i);
                        match parent {
                            Some(p) => t.nodes[p].children.push(i),
                            None => t.roots.push(i),
                        }
                        i
                    }
                };
                if last {
                    let n = &mut t.nodes[idx];
                    n.dir = n.dir || kind == "directory";
                    n.state = n.state.max(state);
                    n.size = e["size"].as_u64().unwrap_or(0);
                    n.bad_bytes = e["bad_bytes"].as_u64().unwrap_or(0);
                    n.detail = match state {
                        State::Damaged => format!("{} unreadable", human::bytes(n.bad_bytes)),
                        State::Unknown => e["reason"]
                            .as_str()
                            .unwrap_or("")
                            .chars()
                            .take(200)
                            .collect(),
                        State::Lost => "directory could not be read".into(),
                        State::Intact => String::new(),
                    };
                }
                parent = Some(idx);
            }
        }
        // Folders: sizes and the worst state below them; children sorted,
        // folders first.
        for i in (0..t.nodes.len()).rev() {
            let kids = t.nodes[i].children.clone();
            if kids.is_empty() {
                let n = &mut t.nodes[i];
                n.any_intact = !n.dir && n.state == State::Intact;
                continue;
            }
            t.nodes[i].any_intact = kids.iter().any(|&k| t.nodes[k].any_intact);
            let (size, state, bad) = kids.iter().fold((0u64, State::Intact, 0u64), |acc, &k| {
                let n = &t.nodes[k];
                (
                    acc.0.saturating_add(n.size),
                    acc.1.max(n.state),
                    acc.2.saturating_add(n.bad_bytes),
                )
            });
            let n = &mut t.nodes[i];
            n.size = size;
            n.state = n.state.max(state);
            n.bad_bytes = bad;
            let damaged = kids
                .iter()
                .filter(|&&k| t.nodes[k].state > State::Intact)
                .count();
            t.nodes[i].detail = if damaged > 0 {
                format!("{} of {} not intact", damaged, kids.len())
            } else {
                human::plural(kids.len() as u64, "item", "items")
            };
        }
        let nodes = &t.nodes;
        let sort = |v: &mut Vec<usize>| {
            v.sort_by(|&a, &b| {
                (!nodes[a].dir, nodes[a].name.to_lowercase())
                    .cmp(&(!nodes[b].dir, nodes[b].name.to_lowercase()))
            })
        };
        let mut roots = t.roots.clone();
        sort(&mut roots);
        let mut all_children: Vec<Vec<usize>> =
            t.nodes.iter().map(|n| n.children.clone()).collect();
        for c in &mut all_children {
            sort(c);
        }
        t.roots = roots;
        for (n, c) in t.nodes.iter_mut().zip(all_children) {
            n.children = c;
        }
        // Open the folders that hold damage, so it shows at once.
        for n in &mut t.nodes {
            n.expanded = n.dir && n.state > State::Intact && n.depth < 2;
        }
        t.flatten();
        t
    }

    fn shown(&self, i: usize) -> bool {
        let n = &self.nodes[i];
        match self.filter {
            Filter::All => true,
            Filter::Bad => n.state > State::Intact,
            Filter::Intact => n.any_intact,
        }
    }

    fn flatten(&mut self) {
        let mut out = Vec::new();
        let mut stack: Vec<usize> = self.roots.iter().rev().copied().collect();
        while let Some(i) = stack.pop() {
            if !self.shown(i) {
                continue;
            }
            out.push(i);
            if self.nodes[i].expanded {
                stack.extend(self.nodes[i].children.iter().rev());
            }
        }
        self.visible = out;
    }

    pub fn filter(&self) -> Filter {
        self.filter
    }

    /// Show only some files; the folders that hold them open, so they
    /// show at once. Returns whether it changed.
    pub fn set_filter(&mut self, f: Filter) -> bool {
        if self.filter == f {
            return false;
        }
        self.filter = f;
        if f != Filter::All {
            for i in 0..self.nodes.len() {
                if self.nodes[i].dir && self.shown(i) {
                    self.nodes[i].expanded = true;
                }
            }
        }
        self.flatten();
        true
    }

    /// The path on the disc of visible row `row` (`/DCIM/IMG_0001.JPG`),
    /// whether it is a folder, and its state.
    pub fn path(&self, row: usize) -> Option<(String, bool, State)> {
        let &i = self.visible.get(row)?;
        let mut parts = Vec::new();
        let mut at = Some(i);
        while let Some(n) = at {
            parts.push(self.nodes[n].name.as_str());
            at = self.nodes[n].parent;
        }
        parts.reverse();
        let n = &self.nodes[i];
        Some((format!("/{}", parts.join("/")), n.dir, n.state))
    }

    /// Open or close the folder in visible row `row`.
    pub fn toggle(&mut self, row: usize) -> bool {
        let Some(&i) = self.visible.get(row) else {
            return false;
        };
        if self.nodes[i].children.is_empty() {
            return false;
        }
        self.nodes[i].expanded = !self.nodes[i].expanded;
        self.flatten();
        true
    }

    /// The rows `first .. first + count`.
    pub fn window(&self, first: usize, count: usize) -> Vec<Row> {
        self.visible
            .iter()
            .enumerate()
            .skip(first)
            .take(count.min(1000))
            .map(|(row, &i)| {
                let n = &self.nodes[i];
                Row {
                    index: row,
                    depth: n.depth,
                    has_children: !n.children.is_empty(),
                    expanded: n.expanded,
                    name: if n.dir {
                        format!("{}/", n.name)
                    } else {
                        n.name.clone()
                    },
                    status: n.state.label().into(),
                    tone: n.state.tone(),
                    size: if n.size > 0 {
                        human::bytes(n.size)
                    } else {
                        String::new()
                    },
                    detail: n.detail.clone(),
                }
            })
            .collect()
    }

    /// "53 files · 3 damaged".
    pub fn summary(&self) -> String {
        let files = self.nodes.iter().filter(|n| !n.dir).count() as u64;
        let bad = self
            .nodes
            .iter()
            .filter(|n| !n.dir && n.state > State::Intact)
            .count() as u64;
        if files == 0 {
            return String::new();
        }
        let mut s = human::plural(files, "file", "files");
        if bad > 0 {
            s.push_str(&format!(" · {} not intact", human::count(bad)));
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn report_becomes_a_tree() {
        let r = crate::backend::demo::demo_report(true);
        let mut t = FileTree::from_report(&r);
        // DCIM and VIDEO hold damage and are open; README is a file.
        let w = t.window(0, 200);
        assert_eq!(w[0].name, "DCIM/");
        assert!(w[0].expanded);
        assert_eq!(w[0].status, "Damaged");
        assert_eq!(w.last().unwrap().name, "README.TXT");
        assert_eq!(t.len(), 3 + 48 + 4);
        assert!(t.toggle(0));
        assert_eq!(t.len(), 3 + 4);
        assert!(!t.toggle(t.len() - 1), "files do not open");
        assert_eq!(t.summary(), "53 files · 3 not intact");
        let w = t.window(1, 2);
        assert_eq!(w[0].index, 1);
        assert_eq!(w.len(), 2);
        assert!(t.window(1000, 10).is_empty());
    }

    #[test]
    fn filters_and_paths() {
        let r = crate::backend::demo::demo_report(true);
        let mut t = FileTree::from_report(&r);
        let all = t.len();
        assert!(t.set_filter(Filter::Bad));
        assert!(!t.set_filter(Filter::Bad));
        let bad = t.window(0, 500);
        assert!(bad.len() < all);
        assert!(bad.iter().all(|r| r.status != "Intact"), "{bad:?}");
        let files: Vec<_> = (0..t.len())
            .filter_map(|i| t.path(i))
            .filter(|(_, dir, _)| !dir)
            .collect();
        assert_eq!(files.len(), 3, "{files:?}");
        assert!(files
            .iter()
            .all(|(p, _, s)| p.starts_with('/') && *s > State::Intact));
        assert!(t.set_filter(Filter::Intact));
        let good = t.window(0, 500);
        assert!(good
            .iter()
            .all(|r| r.status == "Intact" || r.name.ends_with('/')));
        assert!(t.set_filter(Filter::All));
        assert_eq!(t.len(), all);
        assert_eq!(t.path(t.len() - 1).unwrap().0, "/README.TXT");
        assert!(t.path(10_000).is_none());
        assert_eq!(Filter::from_index(2).index(), 2);
        assert_eq!(Filter::from_index(-5), Filter::All);
    }

    #[test]
    fn hostile_reports_do_not_hurt() {
        for r in [
            json!(null),
            json!({"entries": 5}),
            json!({"entries": [null, 1, {"path": 3}, {"path": ""}, {"path": "////"}]}),
            json!({"entries": [{"path": "/a/b", "kind": "file"}, {"path": "/a", "kind": "file"}, {"path": "/a/b/c", "kind": "lost"}]}),
        ] {
            let mut t = FileTree::from_report(&r);
            let _ = t.window(0, 100);
            let _ = t.toggle(0);
            let _ = t.summary();
        }
        let deep = format!("/{}", vec!["d"; 10_000].join("/"));
        let mut t = FileTree::from_report(&json!({"entries": [{"path": deep}]}));
        assert!(t.set_filter(Filter::Bad));
        assert!(t.set_filter(Filter::Intact));
        assert!(t.path(0).is_some_and(|(p, _, _)| p.len() < 200));
        let t = FileTree::from_report(&json!({"entries": [{"path": deep}]}));
        assert!(t.nodes.len() <= 64);
    }
}
