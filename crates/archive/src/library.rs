// SPDX-License-Identifier: GPL-3.0-or-later
//! A library folder: its marker file, disc folders and records.
//!
//! Provenance: original code. Disc folder names follow the desktop app's
//! backup job folders (`<label>-<YYYYMMDD-HHMMSS>`, the label reduced to
//! letters, digits, `-` and `_`).

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::fingerprint::Fingerprint;
use crate::fsutil::{read_json, write_json, Lock};
use crate::model::{DiscRecord, RECORD_FILE};
use crate::{clock, Result};

/// The marker file of a library.
pub const MARKER: &str = "library.json";
/// The marker's `kind`.
pub const KIND: &str = "drivesalvage-archive-library";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Marker {
    kind: String,
    format: u32,
    created: String,
}

/// A library folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Library {
    root: PathBuf,
}

/// The folder-name form of a label, as the app's backup jobs name them.
pub fn safe_label(label: &str) -> String {
    let s: String = label
        .chars()
        .take(100)
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() {
        "disc".into()
    } else {
        s
    }
}

impl Library {
    /// Opens a library, creating it (and the folder) when `create` is set and
    /// the folder is not one yet. A folder that exists, is not empty and is not
    /// a library is refused, so discs are not mixed into unrelated files.
    pub fn open(root: &Path, create: bool) -> Result<Library> {
        let marker = root.join(MARKER);
        if marker.is_file() {
            let m: Marker = read_json(&marker)?;
            if m.kind != KIND {
                return Err(format!(
                    "{} is not a drivesalvage library",
                    marker.display()
                ));
            }
            if m.format > crate::model::FORMAT {
                return Err(format!(
                    "{} was made by a newer drivesalvage (format {}); update drivesalvage",
                    root.display(),
                    m.format
                ));
            }
            return Ok(Library {
                root: root.to_owned(),
            });
        }
        if !create {
            return Err(format!(
                "{} is not a disc library (no {MARKER}); `archive run` creates one",
                root.display()
            ));
        }
        if root.exists() {
            let busy = fs::read_dir(root)
                .map_err(|e| format!("{}: {e}", root.display()))?
                .flatten()
                .any(|e| !e.file_name().to_string_lossy().starts_with('.'));
            if busy {
                return Err(format!(
                    "{} is not empty and not a disc library; choose an empty or new folder",
                    root.display()
                ));
            }
        }
        fs::create_dir_all(root).map_err(|e| format!("{}: {e}", root.display()))?;
        write_json(
            &marker,
            &Marker {
                kind: KIND.into(),
                format: crate::model::FORMAT,
                created: clock::now_rfc3339(),
            },
        )?;
        Ok(Library {
            root: root.to_owned(),
        })
    }

    /// Whether `root` holds a library.
    pub fn is_library(root: &Path) -> bool {
        root.join(MARKER).is_file()
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn catalogue_dir(&self) -> PathBuf {
        self.root.join("catalogue")
    }

    pub fn entry_path(&self, id: &str) -> PathBuf {
        self.catalogue_dir()
            .join("discs")
            .join(format!("{id}.json"))
    }

    pub fn index_path(&self) -> PathBuf {
        self.catalogue_dir().join("index.json")
    }

    pub fn thumbs_dir(&self, id: &str) -> PathBuf {
        self.catalogue_dir().join("thumbs").join(id)
    }

    pub fn batch_log(&self) -> PathBuf {
        self.catalogue_dir().join("batch.jsonl")
    }

    /// Takes the library's lock for a run that changes it.
    pub fn lock(&self, what: &str) -> Result<Lock> {
        Lock::acquire(&self.catalogue_dir().join("lock"), what)
    }

    /// Every disc folder (holding a record), sorted by name.
    pub fn disc_folders(&self) -> Result<Vec<PathBuf>> {
        let mut v: Vec<PathBuf> = fs::read_dir(&self.root)
            .map_err(|e| format!("{}: {e}", self.root.display()))?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.join(RECORD_FILE).is_file())
            .collect();
        v.sort();
        Ok(v)
    }

    /// Every record with its folder.
    pub fn records(&self) -> Result<Vec<(PathBuf, DiscRecord)>> {
        let mut out = Vec::new();
        for f in self.disc_folders()? {
            let r: DiscRecord = read_json(&f.join(RECORD_FILE))?;
            out.push((f, r));
        }
        Ok(out)
    }

    /// The folder of the disc with this id.
    pub fn find(&self, id: &str) -> Result<(PathBuf, DiscRecord)> {
        let all = self.records()?;
        if let Some(r) = all.iter().find(|(_, r)| r.id == id) {
            return Ok(r.clone());
        }
        // A unique prefix is enough.
        let hits: Vec<_> = all
            .into_iter()
            .filter(|(_, r)| r.id.starts_with(id))
            .collect();
        match hits.len() {
            1 => Ok(hits.into_iter().next().unwrap_or_else(|| unreachable!())),
            0 => Err(format!("no disc {id} in {}", self.root.display())),
            _ => Err(format!("{id} matches several discs; give more of the id")),
        }
    }

    /// The archived discs this fingerprint matches (the same disc), oldest
    /// first.
    pub fn matches(&self, fp: &Fingerprint) -> Result<Vec<(PathBuf, DiscRecord)>> {
        let mut v: Vec<_> = self
            .records()?
            .into_iter()
            .filter(|(_, r)| r.fingerprint.same_disc(fp))
            .collect();
        v.sort_by(|a, b| a.1.archived.cmp(&b.1.archived).then(a.1.id.cmp(&b.1.id)));
        Ok(v)
    }

    /// A free id for a new disc with this fingerprint: its stem, else
    /// `stem-2`, `stem-3`, ...
    pub fn new_id(&self, fp: &Fingerprint) -> Result<String> {
        let taken: Vec<String> = self.records()?.into_iter().map(|(_, r)| r.id).collect();
        let stem = fp.stem().to_owned();
        if !taken.contains(&stem) {
            return Ok(stem);
        }
        (2..)
            .map(|n| format!("{stem}-{n}"))
            .find(|c| !taken.contains(c))
            .ok_or_else(|| "no free id".into())
    }

    /// Creates a new disc folder `<label>-<stamp>` (with `-2`... if taken).
    pub fn new_disc_folder(&self, label: &str) -> Result<PathBuf> {
        let base = format!("{}-{}", safe_label(label), clock::stamp(&clock::now()));
        for n in 1..1000 {
            let name = if n == 1 {
                base.clone()
            } else {
                format!("{base}-{n}")
            };
            let p = self.root.join(name);
            match fs::create_dir(&p) {
                Ok(()) => return Ok(p),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("{}: {e}", p.display())),
            }
        }
        Err(format!("cannot create a folder for {label}"))
    }

    /// Writes a disc's record into its folder.
    pub fn save_record(&self, folder: &Path, r: &DiscRecord) -> Result<()> {
        write_json(&folder.join(RECORD_FILE), r)
    }

    /// The folder relative to the library (for the catalogue).
    pub fn relative(&self, folder: &Path) -> String {
        folder
            .strip_prefix(&self.root)
            .unwrap_or(folder)
            .to_string_lossy()
            .into_owned()
    }

    /// Appends one event to the batch history.
    pub fn log_batch(&self, event: &serde_json::Value) -> Result<()> {
        use std::io::Write;
        let p = self.batch_log();
        if let Some(d) = p.parent() {
            fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
        }
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&p)
            .map_err(|e| format!("{}: {e}", p.display()))?;
        writeln!(f, "{event}").map_err(|e| format!("{}: {e}", p.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_open_and_refuse() {
        let d = std::env::temp_dir().join(format!("ds-arch-lib-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        assert!(Library::open(&d, false).is_err());
        let l = Library::open(&d, true).unwrap();
        assert!(Library::is_library(&d));
        assert_eq!(Library::open(&d, false).unwrap(), l);
        let a = l.new_disc_folder("My Photos 2004!").unwrap();
        let b = l.new_disc_folder("My Photos 2004!").unwrap();
        assert_ne!(a, b);
        assert!(a
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("My_Photos_2004_-"));
        let other = d.join("x");
        fs::create_dir(&other).unwrap();
        fs::write(other.join("f"), "").unwrap();
        assert!(Library::open(&other, true).is_err(), "non-empty folder");
        assert_eq!(safe_label(""), "disc");
        fs::remove_dir_all(d).unwrap();
    }
}
