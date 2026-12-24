// SPDX-License-Identifier: GPL-3.0-or-later
//! The members of an archive as a tree for the TreeTable component:
//! folders show the worst state of what they hold (lost, damaged,
//! encrypted or unsupported, intact) and open on demand; only the rows in
//! view are handed to the UI. Rows can be marked (Space) for a group
//! extraction.
//!
//! Provenance: original code over `drivesalvage-unpack`'s member list.
#![forbid(unsafe_code)]

use std::collections::{BTreeSet, HashMap};

use drivesalvage_appcore::archives::{Kind, Member, Status};

use crate::backup::Tone;
use crate::human;

/// A member's state, worst last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum State {
    Intact,
    Unsupported,
    Encrypted,
    Damaged,
    Lost,
}

impl State {
    pub fn of(s: Status) -> State {
        match s {
            Status::Intact => State::Intact,
            Status::Damaged => State::Damaged,
            Status::Lost => State::Lost,
            Status::Encrypted => State::Encrypted,
            Status::Unsupported => State::Unsupported,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            State::Intact => "Intact",
            State::Unsupported => "Unsupported",
            State::Encrypted => "Encrypted",
            State::Damaged => "Damaged",
            State::Lost => "Lost",
        }
    }

    pub fn tone(self) -> Tone {
        match self {
            State::Intact => Tone::Good,
            State::Unsupported | State::Encrypted => Tone::Unknown,
            State::Damaged => Tone::Warn,
            State::Lost => Tone::Bad,
        }
    }
}

/// Which members the tree shows (the "Show" choice).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Filter {
    #[default]
    All,
    /// Damaged, lost, encrypted and unsupported (and their folders).
    Problems,
    /// Intact files only.
    Intact,
}

impl Filter {
    pub fn from_index(i: i32) -> Filter {
        match i {
            1 => Filter::Problems,
            2 => Filter::Intact,
            _ => Filter::All,
        }
    }

    pub fn index(self) -> i32 {
        match self {
            Filter::All => 0,
            Filter::Problems => 1,
            Filter::Intact => 2,
        }
    }
}

#[derive(Debug, Clone)]
struct Node {
    name: String,
    dir: bool,
    state: State,
    size: u64,
    bad: u64,
    /// The member it is (the last one of that path).
    member: Option<usize>,
    children: Vec<usize>,
    expanded: bool,
    depth: usize,
    parent: Option<usize>,
    any_intact: bool,
    files: u64,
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
    pub marked: bool,
}

/// The most members put in the tree.
pub const MAX_MEMBERS: usize = 1_000_000;

#[derive(Debug, Clone, Default)]
pub struct ArchTree {
    nodes: Vec<Node>,
    roots: Vec<usize>,
    visible: Vec<usize>,
    filter: Filter,
    marked: BTreeSet<usize>,
}

fn parts(path: &str) -> Vec<&str> {
    path.split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .take(64)
        .collect()
}

impl ArchTree {
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Visible rows.
    pub fn len(&self) -> usize {
        self.visible.len()
    }

    pub fn from_members(members: &[Member]) -> ArchTree {
        let mut t = ArchTree::default();
        let mut by_path: HashMap<String, usize> = HashMap::new();
        for (mi, m) in members.iter().enumerate().take(MAX_MEMBERS) {
            let ps = parts(&m.path);
            if ps.is_empty() {
                continue;
            }
            let mut parent: Option<usize> = None;
            let mut key = String::new();
            for (depth, part) in ps.iter().enumerate() {
                key.push('/');
                key.push_str(part);
                let last = depth + 1 == ps.len();
                let idx = match by_path.get(&key) {
                    Some(&i) => i,
                    None => {
                        let i = t.nodes.len();
                        t.nodes.push(Node {
                            name: part.chars().take(255).collect(),
                            dir: !last,
                            state: State::Intact,
                            size: 0,
                            bad: 0,
                            member: None,
                            children: Vec::new(),
                            expanded: false,
                            depth,
                            parent,
                            any_intact: false,
                            files: 0,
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
                    n.dir = n.dir || m.kind == Kind::Dir;
                    n.member = Some(mi);
                    if m.kind != Kind::Dir {
                        n.state = State::of(m.status);
                        n.size = m.size;
                        n.bad = m.damaged_bytes();
                    } else {
                        n.state = n.state.max(State::of(m.status));
                    }
                }
                parent = Some(idx);
            }
        }
        for i in (0..t.nodes.len()).rev() {
            let kids = t.nodes[i].children.clone();
            if kids.is_empty() {
                let n = &mut t.nodes[i];
                n.any_intact = !n.dir && n.state == State::Intact;
                n.files = u64::from(!n.dir);
                continue;
            }
            let (size, state, bad, files, any) =
                kids.iter()
                    .fold((0u64, State::Intact, 0u64, 0u64, false), |a, &k| {
                        let n = &t.nodes[k];
                        (
                            a.0.saturating_add(n.size),
                            a.1.max(n.state),
                            a.2.saturating_add(n.bad),
                            a.3 + n.files,
                            a.4 || n.any_intact,
                        )
                    });
            let n = &mut t.nodes[i];
            n.dir = true;
            n.size = size;
            n.state = n.state.max(state);
            n.bad = bad;
            n.files = files;
            n.any_intact = any;
        }
        let names: Vec<(bool, String)> = t
            .nodes
            .iter()
            .map(|n| (!n.dir, n.name.to_lowercase()))
            .collect();
        let sort = |v: &mut Vec<usize>| v.sort_by(|&a, &b| names[a].cmp(&names[b]));
        sort(&mut t.roots);
        for n in &mut t.nodes {
            sort(&mut n.children);
        }
        // Open the folders that hold problems near the top, and a single
        // top folder (MTF: set-1).
        let single = t.roots.len() == 1;
        for (i, n) in t.nodes.iter_mut().enumerate() {
            n.expanded = n.dir
                && ((n.state > State::Intact && n.depth < 3)
                    || (single && n.depth == 0)
                    || (single && n.depth == 1 && i < 64));
        }
        t.flatten();
        t
    }

    fn shown(&self, i: usize) -> bool {
        let n = &self.nodes[i];
        match self.filter {
            Filter::All => true,
            Filter::Problems => n.state > State::Intact,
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

    /// Show only some members; the folders that hold them open. Returns
    /// whether it changed.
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

    /// Mark or unmark visible row `row`.
    pub fn mark(&mut self, row: usize) -> bool {
        let Some(&i) = self.visible.get(row) else {
            return false;
        };
        if !self.marked.remove(&i) {
            self.marked.insert(i);
        }
        true
    }

    pub fn marked(&self) -> usize {
        self.marked.len()
    }

    pub fn clear_marks(&mut self) {
        self.marked.clear();
    }

    /// The member index of visible row `row` (a file, or a folder that is
    /// itself a member).
    pub fn member(&self, row: usize) -> Option<usize> {
        self.nodes[*self.visible.get(row)?].member
    }

    /// The member paths of node `i` and everything under it.
    fn collect(&self, i: usize, members: &[Member], out: &mut Vec<String>) {
        let mut stack = vec![i];
        while let Some(n) = stack.pop() {
            if let Some(m) = self.nodes[n].member.and_then(|m| members.get(m)) {
                out.push(m.path.clone());
            }
            stack.extend(self.nodes[n].children.iter().copied());
        }
    }

    /// The member paths to extract: the marked rows' (with everything under
    /// a marked folder), else visible row `current`'s.
    pub fn chosen(&self, current: usize, members: &[Member]) -> Vec<String> {
        let mut out = Vec::new();
        if self.marked.is_empty() {
            if let Some(&i) = self.visible.get(current) {
                self.collect(i, members, &mut out);
            }
        } else {
            for &i in &self.marked {
                self.collect(i, members, &mut out);
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// The path in the tree of visible row `row` and whether it is a
    /// folder.
    pub fn path(&self, row: usize) -> Option<(String, bool)> {
        let &i = self.visible.get(row)?;
        let mut ps = Vec::new();
        let mut at = Some(i);
        while let Some(n) = at {
            ps.push(self.nodes[n].name.as_str());
            at = self.nodes[n].parent;
        }
        ps.reverse();
        Some((ps.join("/"), self.nodes[i].dir))
    }

    /// A folder row, for the detail pane: "12 files, 3 not intact".
    pub fn folder_text(&self, row: usize) -> Option<String> {
        let &i = self.visible.get(row)?;
        let n = &self.nodes[i];
        if !n.dir {
            return None;
        }
        let mut s = format!(
            "{}/\nFolder · {} · {}\nState: {}",
            self.path(row)?.0,
            human::plural(n.files, "file", "files"),
            human::bytes(n.size),
            n.state.label()
        );
        if n.bad > 0 {
            s.push_str(&format!(" ({} not recovered)", human::bytes(n.bad)));
        }
        Some(s)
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
                    size: if n.size > 0 || !n.dir {
                        human::bytes(n.size)
                    } else {
                        String::new()
                    },
                    detail: if n.bad > 0 {
                        format!("{} not recovered", human::bytes(n.bad))
                    } else if n.dir {
                        human::plural(n.files, "file", "files")
                    } else {
                        String::new()
                    },
                    marked: self.marked.contains(&i),
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivesalvage_appcore::archives::Range;

    fn m(path: &str, kind: Kind, size: u64, status: Status) -> Member {
        let mut x = Member::new(path, kind);
        x.size = size;
        x.status = status;
        if status == Status::Damaged {
            x.damaged = vec![Range::new(0, size / 2)];
        }
        x
    }

    fn sample() -> Vec<Member> {
        vec![
            m("set-1/C/Docs", Kind::Dir, 0, Status::Intact),
            m("set-1/C/Docs/a.txt", Kind::File, 100, Status::Intact),
            m("set-1/C/Docs/b.bin", Kind::File, 1000, Status::Damaged),
            m("set-1/C/z.txt", Kind::File, 10, Status::Intact),
            m("set-2/D/s.doc", Kind::File, 500, Status::Encrypted),
            m("./top.txt", Kind::File, 5, Status::Lost),
        ]
    }

    #[test]
    fn members_become_a_tree_with_the_worst_state_up() {
        let ms = sample();
        let mut t = ArchTree::from_members(&ms);
        let w = t.window(0, 100);
        let names: Vec<&str> = w.iter().map(|r| r.name.as_str()).collect();
        // Folders first; problem folders open.
        assert_eq!(names[0], "set-1/");
        assert_eq!(w[0].status, "Damaged");
        assert!(names.contains(&"b.bin"), "{names:?}");
        assert!(names.contains(&"top.txt"), "./ is dropped: {names:?}");
        let s2 = w.iter().find(|r| r.name == "set-2/").unwrap();
        assert_eq!(s2.status, "Encrypted");
        assert_eq!(s2.tone, Tone::Unknown);
        // A folder takes everything under it, with its own member.
        let row = w.iter().position(|r| r.name == "Docs/").unwrap();
        assert_eq!(
            t.chosen(row, &ms),
            ["set-1/C/Docs", "set-1/C/Docs/a.txt", "set-1/C/Docs/b.bin"]
        );
        assert!(t.folder_text(row).unwrap().contains("2 files"));
        // Marks win over the current row.
        let top = w.iter().position(|r| r.name == "top.txt").unwrap();
        let a = w.iter().position(|r| r.name == "a.txt").unwrap();
        assert!(t.mark(top) && t.mark(a));
        assert_eq!(t.marked(), 2);
        assert_eq!(t.chosen(row, &ms), ["./top.txt", "set-1/C/Docs/a.txt"]);
        assert!(t.window(0, 100)[top].marked);
        assert!(t.mark(top));
        assert_eq!(t.marked(), 1);
        t.clear_marks();
        assert_eq!(t.member(a), Some(1));
        assert_eq!(t.path(a).unwrap(), ("set-1/C/Docs/a.txt".to_owned(), false));
    }

    #[test]
    fn filters_and_toggles() {
        let ms = sample();
        let mut t = ArchTree::from_members(&ms);
        let all = t.len();
        assert!(t.set_filter(Filter::Problems));
        assert!(!t.set_filter(Filter::Problems));
        let w = t.window(0, 100);
        assert!(w.iter().all(|r| r.status != "Intact"), "{w:?}");
        assert!(t.set_filter(Filter::Intact));
        let w = t.window(0, 100);
        assert!(
            w.iter()
                .all(|r| r.status == "Intact" || r.name.ends_with('/')),
            "{w:?}"
        );
        assert!(t.set_filter(Filter::All));
        assert!(t.len() >= all);
        assert!(t.toggle(0));
        assert!(!t.toggle(t.len() - 1));
        assert_eq!(Filter::from_index(1).index(), 1);
        assert_eq!(Filter::from_index(9), Filter::All);
    }

    #[test]
    fn hostile_member_lists_do_not_hurt() {
        let deep = format!("/{}", vec!["d"; 10_000].join("/"));
        let ms = vec![
            m("", Kind::File, 1, Status::Intact),
            m("////", Kind::File, 1, Status::Intact),
            m("a/b", Kind::File, 1, Status::Intact),
            m("a", Kind::File, 1, Status::Damaged),
            m(&deep, Kind::File, 1, Status::Lost),
        ];
        let mut t = ArchTree::from_members(&ms);
        assert!(t.nodes.len() <= 66);
        let _ = t.window(0, 100);
        let _ = t.toggle(0);
        let _ = t.chosen(0, &ms);
        let _ = t.folder_text(0);
        assert!(t.set_filter(Filter::Problems));
        assert!(ArchTree::from_members(&[]).is_empty());
    }
}
