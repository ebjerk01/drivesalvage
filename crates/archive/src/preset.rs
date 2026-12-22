// SPDX-License-Identifier: GPL-3.0-or-later
//! Batch presets: named sets of a batch's settings (read passes and options,
//! time budget, duplicates policy, extraction, eject, sound, limits and the
//! copy-protection policy), kept in the library (`LIB/presets.json`) so that
//! a library carries its own profiles.
//!
//! A preset holds only the settings it names; the rest stay at their
//! defaults (or what the command line or the app sets on top). The values are
//! stored as the command line spells them (`auto`, `skip`, `copy`); the batch
//! engine (`drivesalvage archive`) checks them when it applies a preset.
//!
//! Provenance: original code.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::fsutil::{read_json, write_json};
use crate::library::Library;
use crate::Result;

/// Format number of `presets.json`.
pub const PRESETS_FORMAT: u32 = 1;

/// A named set of batch settings. `None` leaves a setting alone.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preset {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Read passes per disc (1 forward + retries).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub passes: Option<u32>,
    /// `optical read` options (`--reverse-retries`, `--retry-budget 8`, ...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_options: Option<Vec<String>>,
    /// Time budget per disc in minutes (0: none).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minutes: Option<f64>,
    /// `auto`, `skip` or `copy`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duplicates: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extract: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eject: Option<bool>,
    /// A sound when a disc is done or a drive needs attention.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sound: Option<bool>,
    /// Stop after this many discs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_discs: Option<u32>,
    /// Stop a drive after this many failed loads or reads in a row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_failures: Option<u32>,
    /// Stop when no new disc arrives for this many seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait_seconds: Option<u64>,
    /// `copy` (copy as is) or `skip` (refuse protected discs).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protection: Option<String>,
}

impl Preset {
    /// `other`'s settings on top of these (the name stays).
    pub fn overlay(&mut self, other: &Preset) {
        macro_rules! take {
            ($($f:ident),*) => {$(if other.$f.is_some() { self.$f = other.$f.clone(); })*};
        }
        take!(
            description,
            passes,
            read_options,
            minutes,
            duplicates,
            extract,
            eject,
            sound,
            max_discs,
            max_failures,
            wait_seconds,
            protection
        );
    }

    /// Whether it sets nothing.
    pub fn is_empty(&self) -> bool {
        let mut p = self.clone();
        p.name.clear();
        p.description = None;
        p == Preset::default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct File {
    format: u32,
    presets: Vec<Preset>,
}

fn path(lib: &Library) -> PathBuf {
    lib.root().join("presets.json")
}

/// Checks a preset name: 1 to 64 characters, no control characters, not
/// only spaces.
pub fn check_name(name: &str) -> Result<()> {
    let n = name.trim();
    if n.is_empty() || n.chars().count() > 64 || n.chars().any(char::is_control) {
        return Err(format!(
            "preset name '{name}': use 1 to 64 characters, no line breaks"
        ));
    }
    Ok(())
}

/// The library's presets, sorted by name.
pub fn list(lib: &Library) -> Result<Vec<Preset>> {
    let p = path(lib);
    if !p.is_file() {
        return Ok(Vec::new());
    }
    let f: File = read_json(&p)?;
    if f.format > PRESETS_FORMAT {
        return Err(format!(
            "{} was made by a newer drivesalvage (format {}); update drivesalvage",
            p.display(),
            f.format
        ));
    }
    let mut v = f.presets;
    v.sort_by_key(|p| p.name.to_lowercase());
    Ok(v)
}

/// The preset with this name (case does not matter).
pub fn get(lib: &Library, name: &str) -> Result<Preset> {
    let all = list(lib)?;
    let names: Vec<String> = all.iter().map(|p| p.name.clone()).collect();
    all.into_iter()
        .find(|p| p.name.eq_ignore_ascii_case(name.trim()))
        .ok_or_else(|| {
            if names.is_empty() {
                format!("no preset '{name}': the library has none yet (`archive preset save`)")
            } else {
                format!("no preset '{name}' (the library has: {})", names.join(", "))
            }
        })
}

fn write(lib: &Library, presets: Vec<Preset>) -> Result<()> {
    write_json(
        &path(lib),
        &File {
            format: PRESETS_FORMAT,
            presets,
        },
    )
}

/// Saves a preset. One with the same name is replaced only with `replace`.
pub fn save(lib: &Library, p: &Preset, replace: bool) -> Result<()> {
    check_name(&p.name)?;
    let mut all = list(lib)?;
    if let Some(i) = all
        .iter()
        .position(|x| x.name.eq_ignore_ascii_case(p.name.trim()))
    {
        if !replace {
            return Err(format!(
                "a preset '{}' exists; pass --force to replace it",
                all[i].name
            ));
        }
        all.remove(i);
    }
    let mut p = p.clone();
    p.name = p.name.trim().to_owned();
    all.push(p);
    write(lib, all)
}

/// Deletes a preset.
pub fn delete(lib: &Library, name: &str) -> Result<Preset> {
    let mut all = list(lib)?;
    let i = all
        .iter()
        .position(|x| x.name.eq_ignore_ascii_case(name.trim()))
        .ok_or_else(|| format!("no preset '{name}'"))?;
    let p = all.remove(i);
    write(lib, all)?;
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_list_get_delete() {
        let d = std::env::temp_dir().join(format!("ds-arch-preset-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let lib = Library::open(&d, true).unwrap();
        assert!(list(&lib).unwrap().is_empty());
        assert!(get(&lib, "x").unwrap_err().contains("has none"));
        let p = Preset {
            name: "Scratched CDs".into(),
            passes: Some(9),
            read_options: Some(vec!["--reverse-retries".into()]),
            protection: Some("skip".into()),
            ..Preset::default()
        };
        save(&lib, &p, false).unwrap();
        assert!(save(&lib, &p, false).unwrap_err().contains("--force"));
        let mut q = p.clone();
        q.passes = Some(5);
        q.name = "scratched cds".into();
        save(&lib, &q, true).unwrap();
        save(
            &lib,
            &Preset {
                name: "Audio".into(),
                ..Preset::default()
            },
            false,
        )
        .unwrap();
        let all = list(&lib).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].name, "Audio");
        assert_eq!(get(&lib, "SCRATCHED CDS").unwrap().passes, Some(5));
        assert!(get(&lib, "nope").unwrap_err().contains("Audio"));
        assert!(check_name("").is_err() && check_name("a\nb").is_err());
        assert!(check_name(&"x".repeat(65)).is_err());
        delete(&lib, "audio").unwrap();
        assert_eq!(list(&lib).unwrap().len(), 1);
        assert!(delete(&lib, "audio").is_err());
        // The file is plain JSON a person can read.
        let text = std::fs::read_to_string(d.join("presets.json")).unwrap();
        assert!(text.contains("\"protection\": \"skip\""), "{text}");
        assert!(
            !text.contains("eject"),
            "unset settings are not written: {text}"
        );
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn overlay_and_empty() {
        let mut a = Preset {
            name: "a".into(),
            passes: Some(3),
            eject: Some(true),
            ..Preset::default()
        };
        assert!(!a.is_empty());
        a.overlay(&Preset {
            name: "b".into(),
            passes: Some(7),
            max_discs: Some(2),
            ..Preset::default()
        });
        assert_eq!(
            (a.name.as_str(), a.passes, a.eject, a.max_discs),
            ("a", Some(7), Some(true), Some(2))
        );
        assert!(Preset {
            name: "x".into(),
            ..Preset::default()
        }
        .is_empty());
    }
}
