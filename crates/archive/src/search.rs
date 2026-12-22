// SPDX-License-Identifier: GPL-3.0-or-later
//! Searching the catalogue and finding duplicates.
//!
//! A search is a list of words, matched case-insensitively as substrings.
//! Every word must match: either the disc (label, title, notes, volume
//! identifiers and dates, archive date, id) or a file (its path and date).
//! Words the disc matches select all its files; the other words select files.
//! `--type` keeps only files of one kind. Dates match as text, so `2004` finds
//! files from 2004 and `2004-07` files from July 2004.
//!
//! Provenance: original code.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::model::{Entry, FileRow, Kind};

/// A disc that matched and its matching files.
#[derive(Debug, Clone, Serialize)]
pub struct Hit<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub folder: &'a str,
    /// The disc itself matched every word (all its files match).
    pub whole_disc: bool,
    /// Matching files (all files of the kind when the disc matched).
    pub files: Vec<&'a FileRow>,
}

fn disc_text(e: &Entry) -> String {
    let r = &e.record;
    let mut t = vec![
        r.id.clone(),
        r.label.clone(),
        r.title.clone().unwrap_or_default(),
        r.notes.clone().unwrap_or_default(),
        r.archived.clone(),
        r.medium.clone(),
        r.content.clone(),
        r.profile.clone().unwrap_or_default(),
    ];
    if let Some(v) = &r.volume {
        t.extend([
            v.id.clone(),
            v.set.clone(),
            v.publisher.clone(),
            v.preparer.clone(),
            v.application.clone(),
            v.created.clone().unwrap_or_default(),
        ]);
    }
    t.join("\n").to_lowercase()
}

fn file_text(f: &FileRow) -> String {
    format!("{}\n{}", f.path, f.mtime.as_deref().unwrap_or("")).to_lowercase()
}

/// Searches the entries.
pub fn search<'a>(entries: &'a [Entry], words: &[String], kind: Option<Kind>) -> Vec<Hit<'a>> {
    let words: Vec<String> = words
        .iter()
        .flat_map(|w| w.split_whitespace())
        .map(str::to_lowercase)
        .collect();
    let mut hits = Vec::new();
    for e in entries {
        let dt = disc_text(e);
        let rest: Vec<&String> = words.iter().filter(|w| !dt.contains(w.as_str())).collect();
        let of_kind = |f: &&FileRow| kind.is_none_or(|k| f.kind == k);
        let files: Vec<&FileRow> = e
            .files
            .iter()
            .filter(of_kind)
            .filter(|f| {
                let ft = file_text(f);
                rest.iter().all(|w| ft.contains(w.as_str()))
            })
            .collect();
        let whole = rest.is_empty();
        // With a kind, a disc needs a file of that kind.
        if files.is_empty() && (!whole || kind.is_some()) {
            continue;
        }
        hits.push(Hit {
            id: &e.record.id,
            name: e.name(),
            folder: &e.folder,
            whole_disc: whole,
            files,
        });
    }
    hits
}

/// Where a file occurs.
#[derive(Debug, Clone, Serialize)]
pub struct Place<'a> {
    pub disc: &'a str,
    pub disc_name: &'a str,
    pub path: &'a str,
}

/// Files with the same content.
#[derive(Debug, Clone, Serialize)]
pub struct FileGroup<'a> {
    pub sha256: &'a str,
    pub size: u64,
    pub places: Vec<Place<'a>>,
    /// Bytes stored more than once.
    pub redundant_bytes: u64,
}

/// Discs archived more than once (the same disc).
#[derive(Debug, Clone, Serialize)]
pub struct DiscGroup<'a> {
    pub discs: Vec<&'a str>,
    pub name: &'a str,
}

/// The duplicates view.
#[derive(Debug, Clone, Serialize)]
pub struct Duplicates<'a> {
    pub discs: Vec<DiscGroup<'a>>,
    pub files: Vec<FileGroup<'a>>,
    /// Files whose content is also on another disc.
    pub files_on_several_discs: u64,
    pub redundant_bytes: u64,
}

/// Identical file content (SHA-256) on two or more discs, and discs archived
/// more than once. Empty files are left out.
pub fn duplicates(entries: &[Entry]) -> Duplicates<'_> {
    let mut by_hash: BTreeMap<&str, Vec<(&Entry, &FileRow)>> = BTreeMap::new();
    for e in entries {
        for f in &e.files {
            if let Some(h) = f.sha256.as_deref().filter(|_| f.size > 0) {
                by_hash.entry(h).or_default().push((e, f));
            }
        }
    }
    let mut files: Vec<FileGroup> = by_hash
        .into_iter()
        .filter(|(_, v)| {
            let first = v[0].0.record.id.as_str();
            v.iter().any(|(e, _)| e.record.id != first)
        })
        .map(|(h, v)| {
            let size = v[0].1.size;
            FileGroup {
                sha256: h,
                size,
                redundant_bytes: size * (v.len() as u64 - 1),
                places: v
                    .iter()
                    .map(|(e, f)| Place {
                        disc: &e.record.id,
                        disc_name: e.name(),
                        path: &f.path,
                    })
                    .collect(),
            }
        })
        .collect();
    files.sort_by(|a, b| {
        b.redundant_bytes
            .cmp(&a.redundant_bytes)
            .then(a.sha256.cmp(b.sha256))
    });
    let mut discs: Vec<DiscGroup> = Vec::new();
    let mut seen = vec![false; entries.len()];
    for (i, e) in entries.iter().enumerate() {
        if seen[i] {
            continue;
        }
        let mut g = vec![e.record.id.as_str()];
        for (j, o) in entries.iter().enumerate().skip(i + 1) {
            if !seen[j] && o.record.fingerprint.same_disc(&e.record.fingerprint) {
                seen[j] = true;
                g.push(&o.record.id);
            }
        }
        if g.len() > 1 {
            discs.push(DiscGroup {
                discs: g,
                name: e.name(),
            });
        }
    }
    Duplicates {
        files_on_several_discs: files.iter().map(|g| g.places.len() as u64).sum(),
        redundant_bytes: files.iter().map(|g| g.redundant_bytes).sum(),
        discs,
        files,
    }
}
