// SPDX-License-Identifier: GPL-3.0-or-later
//! Catalogue entries derived from disc folders, the index, and rebuilding
//! both from the folders alone.
//!
//! An entry is built from the disc's record (`archive-disc.json`), the file
//! report of its current export (`file-report.json`, written by `disc files
//! --json`), the extraction report (`extract-report.json`, `disc extract
//! --json`) and the extracted files themselves (SHA-256 of each copy).
//!
//! Provenance: original code. Extracted file names follow
//! `drivesalvage_discfs::extract` (each path component sanitised).

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::fsutil::{read_json, sha256, sha256_file, write_atomic, write_json};
use crate::library::Library;
use crate::model::{AudioTrack, DiscRecord, Entry, FileRow, Index, IndexRow, Kind, Thumb, FORMAT};
use crate::{thumbs, Result};

/// Most thumbnails per disc.
pub const THUMBS_PER_DISC: usize = 6;

/// The export folder of a disc (its current export).
pub fn export_dir(folder: &Path, r: &DiscRecord) -> PathBuf {
    match r.export.as_deref() {
        None | Some(".") | Some("") => folder.to_owned(),
        Some(e) => folder.join(e),
    }
}

fn file_entries(report: &Value) -> Vec<&Value> {
    report["report"]["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["kind"] == "file")
        .collect()
}

/// Where `disc extract` put each disc path.
fn extracted(export: &Path) -> HashMap<String, PathBuf> {
    let mut m = HashMap::new();
    if let Ok(v) = read_json::<Value>(&export.join("extract-report.json")) {
        let written = v["extract"]["written"]
            .as_array()
            .or_else(|| v["result"]["written"].as_array())
            .or_else(|| v["written"].as_array());
        for w in written.into_iter().flatten() {
            if let (Some(p), Some(o)) = (w["path"].as_str(), w["output"].as_str()) {
                if w["damaged"].as_bool() != Some(true) {
                    m.insert(p.to_owned(), PathBuf::from(o));
                }
            }
        }
    }
    m
}

/// The extracted copy of a file entry, if there is one.
fn copy_of(export: &Path, written: &HashMap<String, PathBuf>, e: &Value) -> Option<PathBuf> {
    let path = e["path"].as_str()?;
    if let Some(o) = written.get(path) {
        let o = if o.is_absolute() {
            o.clone()
        } else {
            export.join(o)
        };
        if o.is_file() {
            return Some(o);
        }
    }
    let p = files_path(export, e);
    p.is_file().then_some(p)
}

/// Where `disc extract -o EXPORT/files` puts a file report entry: each path
/// component sanitised.
pub fn files_path(export: &Path, e: &Value) -> PathBuf {
    let mut p = export.join("files");
    match e["components"].as_array() {
        Some(c) => {
            for c in c {
                p.push(drivesalvage_discfs::extract::sanitize(
                    c.as_str().unwrap_or(""),
                ));
            }
        }
        None => {
            for c in e["path"]
                .as_str()
                .unwrap_or("")
                .split('/')
                .filter(|c| !c.is_empty())
            {
                p.push(drivesalvage_discfs::extract::sanitize(c));
            }
        }
    }
    p
}

fn audio_tracks(r: &DiscRecord) -> Vec<AudioTrack> {
    let mut out = Vec::new();
    for (i, t) in r.tracks.iter().enumerate() {
        if t.data {
            continue;
        }
        let end = r
            .tracks
            .get(i + 1)
            .filter(|n| n.session == t.session)
            .map(|n| n.start)
            .or_else(|| {
                r.sessions
                    .iter()
                    .find(|s| s.number == t.session)
                    .map(|s| s.end)
            })
            .unwrap_or(r.sectors as i64);
        out.push(AudioTrack {
            number: t.number,
            start: t.start,
            sectors: (end - t.start).max(0) as u64,
        });
    }
    out
}

/// Builds the catalogue entry of the disc in `folder`. Hashes of files whose
/// size matches `previous` are reused unless `rehash`. Thumbnails missing
/// from the catalogue are made. `stop` is polled while hashing.
pub fn build_entry(
    lib: &Library,
    folder: &Path,
    r: &DiscRecord,
    previous: Option<&Entry>,
    rehash: bool,
    stop: &dyn Fn() -> bool,
) -> Result<Entry> {
    let export = export_dir(folder, r);
    let report: Option<Value> = read_json(&export.join("file-report.json")).ok();
    let written = extracted(&export);
    let old: HashMap<&str, &FileRow> = previous
        .filter(|_| !rehash)
        .map(|p| p.files.iter().map(|f| (f.path.as_str(), f)).collect())
        .unwrap_or_default();
    let mut files = Vec::new();
    for e in report.as_ref().map(file_entries).unwrap_or_default() {
        let Some(path) = e["path"].as_str() else {
            continue;
        };
        let size = e["size"].as_u64().unwrap_or(0);
        let status = e["status"].as_str().unwrap_or("unknown").to_owned();
        let copy = copy_of(&export, &written, e);
        let sha = match &copy {
            Some(c) if status == "intact" => {
                let len = fs::metadata(c).map(|m| m.len()).unwrap_or(u64::MAX);
                match old.get(path) {
                    Some(o) if o.size == len && o.sha256.is_some() => o.sha256.clone(),
                    _ => Some(sha256_file(c, stop)?),
                }
            }
            _ => None,
        };
        files.push(FileRow {
            path: path.to_owned(),
            size,
            mtime: e["mtime"].as_str().map(str::to_owned),
            sha256: sha,
            status,
            kind: Kind::of(path),
            copy: copy.map(|c| {
                c.strip_prefix(folder)
                    .unwrap_or(&c)
                    .to_string_lossy()
                    .into_owned()
            }),
        });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let mut kinds: BTreeMap<Kind, u64> = BTreeMap::new();
    for f in &files {
        *kinds.entry(f.kind).or_default() += 1;
    }
    let dates: Vec<&str> = files
        .iter()
        .filter_map(|f| f.mtime.as_deref())
        .filter(|m| m.len() >= 10)
        .map(|m| &m[..10])
        .collect();
    // Thumbnails: photos spread over the disc, made once.
    let photos: Vec<&FileRow> = files
        .iter()
        .filter(|f| f.kind == Kind::Photo && f.copy.is_some() && f.status == "intact")
        .collect();
    let step = photos.len().div_ceil(THUMBS_PER_DISC).max(1);
    let mut thumbnails = Vec::new();
    for f in photos.iter().step_by(step).take(THUMBS_PER_DISC) {
        let name = format!("{}.png", &sha256(f.path.as_bytes())[..16]);
        let out = lib.thumbs_dir(&r.id).join(&name);
        let ok = out.is_file()
            || match f.copy.as_ref().and_then(|c| thumbs::make(&folder.join(c))) {
                Some(png) => write_atomic(&out, &png).is_ok(),
                None => false,
            };
        if ok {
            thumbnails.push(Thumb {
                file: f.path.clone(),
                image: format!("thumbs/{}/{name}", r.id),
            });
        }
    }
    Ok(Entry {
        record: r.clone(),
        folder: lib.relative(folder),
        file_count: files.len() as u64,
        total_bytes: files.iter().map(|f| f.size).sum(),
        kinds,
        first_date: dates.iter().min().map(|s| s.to_string()),
        last_date: dates.iter().max().map(|s| s.to_string()),
        audio_tracks: audio_tracks(r),
        files,
        thumbnails,
    })
}

/// The catalogue as stored.
#[derive(Debug, Clone, Default)]
pub struct Catalogue {
    pub entries: Vec<Entry>,
}

impl Catalogue {
    /// Loads every entry (`catalogue/discs/*.json`), sorted by archive date.
    pub fn load(lib: &Library) -> Result<Catalogue> {
        let dir = lib.catalogue_dir().join("discs");
        let mut entries = Vec::new();
        if dir.is_dir() {
            for e in fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))? {
                let p = e.map_err(|e| e.to_string())?.path();
                if p.extension().is_some_and(|x| x == "json") {
                    entries.push(read_json::<Entry>(&p)?);
                }
            }
        }
        sort(&mut entries);
        Ok(Catalogue { entries })
    }

    pub fn get(&self, id: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.record.id == id).or_else(|| {
            let mut it = self.entries.iter().filter(|e| e.record.id.starts_with(id));
            match (it.next(), it.next()) {
                (Some(e), None) => Some(e),
                _ => None,
            }
        })
    }

    /// The discs on the "needs another pass" list.
    pub fn retry_list(&self) -> Vec<&Entry> {
        self.entries
            .iter()
            .filter(|e| e.record.state.needs_pass())
            .collect()
    }
}

fn sort(entries: &mut [Entry]) {
    entries.sort_by(|a, b| {
        a.record
            .archived
            .cmp(&b.record.archived)
            .then(a.record.id.cmp(&b.record.id))
    });
}

/// Writes `index.json` from the entries.
pub fn write_index(lib: &Library, entries: &[Entry]) -> Result<()> {
    let mut rows: Vec<&Entry> = entries.iter().collect();
    rows.sort_by(|a, b| {
        a.record
            .archived
            .cmp(&b.record.archived)
            .then(a.record.id.cmp(&b.record.id))
    });
    write_json(
        &lib.index_path(),
        &Index {
            format: FORMAT,
            discs: rows.into_iter().map(IndexRow::from).collect(),
        },
    )
}

/// Re-derives one disc's entry from its folder and rewrites the index.
pub fn update(lib: &Library, folder: &Path, stop: &dyn Fn() -> bool) -> Result<Entry> {
    update_guarded(lib, folder, stop, &std::sync::Mutex::new(()))
}

/// [`update`] for several writers in one process (a batch with several
/// drives): the entry is built (files hashed, thumbnails made) without the
/// guard; writing it and the index happens while holding `guard`, so the
/// writers never lose each other's index rows.
pub fn update_guarded(
    lib: &Library,
    folder: &Path,
    stop: &dyn Fn() -> bool,
    guard: &std::sync::Mutex<()>,
) -> Result<Entry> {
    let r: DiscRecord = read_json(&folder.join(crate::model::RECORD_FILE))?;
    let previous: Option<Entry> = read_json(&lib.entry_path(&r.id)).ok();
    let e = build_entry(lib, folder, &r, previous.as_ref(), false, stop)?;
    let _held = guard.lock().unwrap_or_else(|p| p.into_inner());
    write_json(&lib.entry_path(&r.id), &e)?;
    let mut cat = Catalogue::load(lib)?;
    cat.entries.retain(|x| x.record.id != e.record.id);
    cat.entries.push(e.clone());
    write_index(lib, &cat.entries)?;
    Ok(e)
}

/// What [`rebuild`] did.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Rebuilt {
    pub discs: usize,
    pub files: u64,
    pub removed_entries: Vec<String>,
}

/// Rebuilds every entry and the index from the disc folders. Entries of discs
/// whose folder is gone are removed, with their thumbnails.
pub fn rebuild(lib: &Library, rehash: bool, stop: &dyn Fn() -> bool) -> Result<Rebuilt> {
    let old = Catalogue::load(lib).unwrap_or_default();
    let mut entries = Vec::new();
    for (folder, r) in lib.records()? {
        let prev = old.entries.iter().find(|e| e.record.id == r.id);
        let e = build_entry(lib, &folder, &r, prev, rehash, stop)?;
        write_json(&lib.entry_path(&r.id), &e)?;
        entries.push(e);
    }
    let mut out = Rebuilt {
        discs: entries.len(),
        files: entries.iter().map(|e| e.file_count).sum(),
        removed_entries: Vec::new(),
    };
    for e in &old.entries {
        if !entries.iter().any(|n| n.record.id == e.record.id) {
            let _ = fs::remove_file(lib.entry_path(&e.record.id));
            let _ = fs::remove_dir_all(lib.thumbs_dir(&e.record.id));
            out.removed_entries.push(e.record.id.clone());
        }
    }
    write_index(lib, &entries)?;
    Ok(out)
}
