// SPDX-License-Identifier: GPL-3.0-or-later
//! The tree flattened into numbered nodes (depth-first, names in byte order) and
//! the data extents to place. Hard links share one data extent.
//!
//! Provenance: original code.

use std::collections::HashMap;

use crate::error::MasterError;
use crate::time::Time;
use crate::tree::{Dir, Meta, Node, Source, SpecialKind, Tree};

/// Deepest nesting accepted.
const MAX_DEPTH: usize = 1000;

#[derive(Debug, Clone)]
pub(crate) enum FKind {
    Dir,
    File { data: Option<usize>, size: u64 },
    Symlink(String),
    Special(SpecialKind),
}

#[derive(Debug, Clone)]
pub(crate) struct FNode {
    pub name: String,
    pub parent: usize,
    pub kind: FKind,
    pub meta: Meta,
    pub children: Vec<usize>,
    pub depth: usize,
    /// Rock Ridge file serial number (shared by hard links).
    pub serial: u32,
    /// Hard links to the same data (1 for most files).
    pub nlink: u32,
    /// Listed in the ISO 9660 / Joliet trees.
    pub iso: bool,
    /// Listed in the UDF tree.
    pub udf: bool,
}

/// One run of file data on the disc.
#[derive(Debug, Clone)]
pub(crate) struct DataItem {
    pub source: Source,
    pub size: u64,
    /// First sector, once placed.
    pub sector: u64,
    /// Referenced by some file system (or a boot entry).
    pub used: bool,
    /// Bytes replaced at an offset (boot information table).
    pub patch: Option<(u64, Vec<u8>)>,
    pub priority: i32,
    /// Path of the first file using it, for messages.
    pub label: String,
}

#[derive(Debug, Clone)]
pub(crate) struct Flat {
    pub nodes: Vec<FNode>,
    pub data: Vec<DataItem>,
}

impl Flat {
    pub fn new(tree: &Tree) -> Result<Flat, MasterError> {
        let mut f = Flat {
            nodes: vec![FNode {
                name: String::new(),
                parent: 0,
                kind: FKind::Dir,
                meta: tree.root.meta.clone(),
                children: Vec::new(),
                depth: 0,
                serial: 1,
                nlink: 1,
                iso: true,
                udf: true,
            }],
            data: Vec::new(),
        };
        let mut links: HashMap<u64, (usize, u32)> = HashMap::new();
        f.add_dir(&tree.root, 0, &mut links)?;
        // Link counts of hard-link groups.
        let mut counts: HashMap<usize, u32> = HashMap::new();
        for n in &f.nodes {
            if let FKind::File { data: Some(d), .. } = n.kind {
                *counts.entry(d).or_default() += 1;
            }
        }
        for n in &mut f.nodes {
            if let FKind::File { data: Some(d), .. } = n.kind {
                n.nlink = counts.get(&d).copied().unwrap_or(1);
            }
        }
        Ok(f)
    }

    fn add_dir(
        &mut self,
        dir: &Dir,
        idx: usize,
        links: &mut HashMap<u64, (usize, u32)>,
    ) -> Result<(), MasterError> {
        let depth = self.nodes[idx].depth + 1;
        if depth > MAX_DEPTH {
            return Err(MasterError::TooLarge(format!(
                "{}: nested more than {MAX_DEPTH} levels deep",
                self.path(idx)
            )));
        }
        for (name, node) in &dir.entries {
            if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']) {
                return Err(MasterError::Invalid(format!(
                    "{}: invalid name '{name}'",
                    self.path(idx)
                )));
            }
            let i = self.nodes.len();
            let serial = u32::try_from(i + 1).unwrap_or(u32::MAX);
            let mut serial_used = serial;
            let kind = match node {
                Node::Dir(_) => FKind::Dir,
                Node::File(f) => {
                    let data = if f.size == 0 {
                        None
                    } else {
                        let existing = f.link.and_then(|l| links.get(&l).copied());
                        match existing {
                            Some((d, s)) => {
                                serial_used = s;
                                Some(d)
                            }
                            None => {
                                let d = self.data.len();
                                self.data.push(DataItem {
                                    source: f.source.clone(),
                                    size: f.size,
                                    sector: 0,
                                    used: false,
                                    patch: None,
                                    priority: f.priority,
                                    label: String::new(),
                                });
                                if let Some(l) = f.link {
                                    links.insert(l, (d, serial));
                                }
                                Some(d)
                            }
                        }
                    };
                    FKind::File { data, size: f.size }
                }
                Node::Symlink(s) => FKind::Symlink(s.target.clone()),
                Node::Special(s) => FKind::Special(s.kind),
            };
            self.nodes.push(FNode {
                name: name.clone(),
                parent: idx,
                kind,
                meta: node.meta().clone(),
                children: Vec::new(),
                depth,
                serial: serial_used,
                nlink: 1,
                iso: true,
                udf: true,
            });
            self.nodes[idx].children.push(i);
            if let FKind::File { data: Some(d), .. } = self.nodes[i].kind {
                if self.data[d].label.is_empty() {
                    self.data[d].label = self.path(i);
                }
            }
            if let Node::Dir(d) = node {
                self.add_dir(d, i, links)?;
            }
        }
        Ok(())
    }

    /// `/`-separated path of node `i`.
    pub fn path(&self, i: usize) -> String {
        let mut parts = Vec::new();
        let mut n = i;
        while n != 0 {
            parts.push(self.nodes[n].name.as_str());
            n = self.nodes[n].parent;
        }
        parts.reverse();
        format!("/{}", parts.join("/"))
    }

    /// The node at a `/`-separated path.
    pub fn find(&self, path: &str) -> Option<usize> {
        let mut n = 0;
        for c in path.split('/').filter(|c| !c.is_empty()) {
            n = *self.nodes[n]
                .children
                .iter()
                .find(|&&k| self.nodes[k].name == c)?;
        }
        Some(n)
    }

    /// Deepest directory level counting the root as level 1.
    pub fn max_dir_level(&self) -> usize {
        self.nodes
            .iter()
            .filter(|n| matches!(n.kind, FKind::Dir))
            .map(|n| n.depth + 1)
            .max()
            .unwrap_or(1)
    }

    /// A data run that belongs to no tree node (external boot image, long UDF
    /// symbolic link).
    pub fn add_data(&mut self, source: Source, size: u64, label: String, priority: i32) -> usize {
        self.data.push(DataItem {
            source,
            size,
            sector: 0,
            used: true,
            patch: None,
            priority,
            label,
        });
        self.data.len() - 1
    }

    /// The node's time.
    pub fn time(&self, i: usize) -> Time {
        self.nodes[i].meta.mtime
    }
}

/// POSIX file type bits of a node (`S_IFDIR` etc.) with its permission bits.
pub(crate) fn posix_mode(n: &FNode) -> u32 {
    let ty = match &n.kind {
        FKind::Dir => 0o040000,
        FKind::File { .. } => 0o100000,
        FKind::Symlink(_) => 0o120000,
        FKind::Special(SpecialKind::Fifo) => 0o010000,
        FKind::Special(SpecialKind::Socket) => 0o140000,
        FKind::Special(SpecialKind::Char { .. }) => 0o020000,
        FKind::Special(SpecialKind::Block { .. }) => 0o060000,
    };
    ty | (n.meta.mode & 0o7777)
}
