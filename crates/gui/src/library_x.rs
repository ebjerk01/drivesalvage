// SPDX-License-Identifier: GPL-3.0-or-later
//! The Disc library's catalogue extras, free of any toolkit: a disc's
//! audio tracks and files (the GTK app's disc details), the duplicates of
//! the library (`drivesalvage_archive::search::duplicates`, the GTK app's
//! Duplicates… dialog) and a disc's thumbnails.
//!
//! Provenance: original code; the content and wording follow the GTK app's
//! Disc library page (`crates/ui/src/pages/library.rs`).
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use drivesalvage_archive::search;
use drivesalvage_archive::Entry;

use crate::backup::Tone;
use crate::human;

/// The most files listed for one disc (as the GTK app).
pub const MAX_FILES: usize = 300;
/// The most duplicate files listed.
pub const MAX_DUP_FILES: usize = 300;

/// One row of a disc's contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentRow {
    pub title: String,
    pub subtitle: String,
    pub meta: String,
    pub tone: Tone,
    pub badge: String,
    /// The extracted copy, relative to the disc's folder (files only).
    pub copy: Option<String>,
}

fn status_tone(s: &str) -> Tone {
    match s {
        "intact" => Tone::Good,
        "damaged" => Tone::Warn,
        _ => Tone::Unknown,
    }
}

/// A disc's audio tracks, then its files (the first [`MAX_FILES`]).
pub fn contents(e: &Entry) -> Vec<ContentRow> {
    let mut v = Vec::new();
    if e.record.content == "audio" {
        for t in e.audio_tracks.iter().take(99) {
            v.push(ContentRow {
                title: format!("Track {}", t.number),
                subtitle: drivesalvage_appcore::human::duration(t.sectors as f64 / 75.0),
                meta: String::new(),
                tone: Tone::Neutral,
                badge: String::new(),
                copy: None,
            });
        }
    }
    for f in e.files.iter().take(MAX_FILES) {
        let mut sub = format!("{} · {}", human::bytes(f.size), f.status);
        if let Some(m) = f.mtime.as_deref().filter(|m| !m.is_empty()) {
            sub.push_str(&format!(" · {m}"));
        }
        v.push(ContentRow {
            title: f.path.chars().take(400).collect(),
            subtitle: sub,
            meta: f.kind.name().into(),
            tone: status_tone(&f.status),
            badge: if f.copy.is_some() {
                String::new()
            } else {
                "NOT COPIED".into()
            },
            copy: f.copy.clone(),
        });
    }
    v
}

/// What the contents list shows, in a few words.
pub fn contents_note(e: &Entry) -> String {
    let tracks = if e.record.content == "audio" {
        e.audio_tracks.len()
    } else {
        0
    };
    let mut parts = Vec::new();
    if tracks > 0 {
        parts.push(human::plural(tracks as u64, "audio track", "audio tracks"));
    }
    match e.files.len() {
        0 => {}
        n if n > MAX_FILES => parts.push(format!("The first {MAX_FILES} of {n} files")),
        n => parts.push(human::plural(n as u64, "file", "files")),
    }
    if parts.is_empty() {
        "No file list was kept for this disc".into()
    } else {
        parts.join(" · ")
    }
}

/// The file to open for content row `i` of `e` (its extracted copy), inside
/// the disc's folder `disc_dir`; `None` for a track or a file without copy.
pub fn content_file(e: &Entry, disc_dir: &Path, i: usize) -> Option<PathBuf> {
    let rows = contents(e);
    let copy = rows.get(i)?.copy.as_deref()?;
    // Names come from the disc and the catalogue: never outside the folder.
    let rel = Path::new(copy);
    if rel.is_absolute()
        || rel
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return None;
    }
    Some(disc_dir.join(rel))
}

/// A disc's thumbnails: (the photo's path on the disc, the PNG relative to
/// the library's catalogue folder).
pub fn thumbs(e: &Entry) -> Vec<(String, String)> {
    e.thumbnails
        .iter()
        .take(6)
        .map(|t| (t.file.clone(), t.image.clone()))
        .collect()
}

/// A thumbnail's PNG in the library at `root`; `None` for a name that
/// would leave the catalogue folder.
pub fn thumb_path(root: &Path, image: &str) -> Option<PathBuf> {
    let rel = Path::new(image);
    if rel.is_absolute()
        || rel
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return None;
    }
    Some(root.join("catalogue").join(rel))
}

/// The library's duplicates: a summary line and the rows (title,
/// subtitle, badge) of discs archived more than once, then of files on
/// several discs.
pub fn duplicates(entries: &[Entry]) -> (String, Vec<(String, String, String)>) {
    let d = search::duplicates(entries);
    let mut rows = Vec::new();
    for g in &d.discs {
        rows.push((g.name.to_owned(), g.discs.join(", "), "DISC".to_owned()));
    }
    for g in d.files.iter().take(MAX_DUP_FILES) {
        let name = g
            .places
            .first()
            .map(|p| p.path.rsplit('/').next().unwrap_or(p.path))
            .unwrap_or("");
        let places: Vec<String> = g
            .places
            .iter()
            .map(|p| format!("{}: {}", p.disc_name, p.path))
            .collect();
        rows.push((
            name.to_owned(),
            format!("{} · {}", human::bytes(g.size), places.join("; ")),
            "FILE".to_owned(),
        ));
    }
    let discs = match d.discs.len() {
        0 => "No disc is archived twice".to_owned(),
        n => format!(
            "{} archived more than once",
            human::plural(n as u64, "disc", "discs")
        ),
    };
    let files = format!(
        "{} on more than one disc ({} copies) · {} could be saved",
        human::plural(d.files.len() as u64, "file", "files"),
        d.files_on_several_discs,
        human::bytes(d.redundant_bytes)
    );
    (format!("{discs} · {files}"), rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::demo_library::demo_library;

    #[test]
    fn contents_of_the_demo_discs() {
        let lib = demo_library();
        let wedding = &lib.entries[0];
        let rows = contents(wedding);
        assert!(!rows.is_empty());
        assert!(rows.iter().any(|r| r.copy.is_some()));
        assert!(contents_note(wedding).contains("files"));
        let i = rows.iter().position(|r| r.copy.is_some()).unwrap();
        let f = content_file(wedding, Path::new("/lib/discs/x"), i).unwrap();
        assert!(f.starts_with("/lib/discs/x"));
        let audio = lib
            .entries
            .iter()
            .find(|e| e.record.content == "audio")
            .unwrap();
        let rows = contents(audio);
        assert!(rows[0].title.starts_with("Track 1"));
        assert!(content_file(audio, Path::new("/x"), 0).is_none());
        assert!(contents_note(audio).contains("audio track"));
        assert!(!thumbs(wedding).is_empty());
    }

    #[test]
    fn hostile_names_stay_inside() {
        let mut e = demo_library().entries[0].clone();
        e.files.truncate(1);
        e.files[0].copy = Some("../../etc/passwd".into());
        assert!(content_file(&e, Path::new("/lib/d"), 0).is_none());
        e.files[0].copy = Some("/etc/passwd".into());
        assert!(content_file(&e, Path::new("/lib/d"), 0).is_none());
        assert!(thumb_path(Path::new("/lib"), "../x.png").is_none());
        assert!(thumb_path(Path::new("/lib"), "/x.png").is_none());
        assert_eq!(
            thumb_path(Path::new("/lib"), "thumbs/d1/a.png").unwrap(),
            PathBuf::from("/lib/catalogue/thumbs/d1/a.png")
        );
        // Many files: only the first MAX_FILES are listed.
        let mut e = demo_library().entries[0].clone();
        let f = e.files[0].clone();
        e.files = vec![f; MAX_FILES + 50];
        assert_eq!(contents(&e).len(), MAX_FILES);
        assert!(contents_note(&e).starts_with("The first 300 of 350"));
    }

    #[test]
    fn duplicates_of_the_demo_library() {
        let lib = demo_library();
        let (summary, rows) = duplicates(&lib.entries);
        assert!(summary.contains("on more than one disc"), "{summary}");
        assert!(rows.iter().any(|r| r.2 == "FILE"), "{rows:?}");
        let (none, rows) = duplicates(&[]);
        assert!(rows.is_empty());
        assert!(none.starts_with("No disc"));
    }
}
