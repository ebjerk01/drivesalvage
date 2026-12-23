// SPDX-License-Identifier: GPL-3.0-or-later
//! The settings the new app uses, kept in the same file as the GTK app's
//! (`$XDG_CONFIG_HOME/drivesalvage/settings.json`), so both share the backup
//! folder and the backup options. Keys this app does not know are kept as
//! they are when it saves.
//!
//! Provenance: original code; key names are those of the GTK app's settings
//! file (docs/UI.md, Settings).
#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub backup_folder: Option<PathBuf>,
    pub passes: u32,
    pub extract: bool,
    pub auto_eject: bool,
    /// This app only: no spinner, pulse or animated map.
    pub reduced_motion: bool,
    /// Audio CD: where rips go, and FLAC (else WAV).
    pub audio_folder: Option<PathBuf>,
    pub audio_flac: bool,
    /// Disc library: the library folder, the time budget per disc in
    /// minutes (0: none) and MusicBrainz names after archiving (online).
    pub archive_library: Option<PathBuf>,
    pub archive_minutes: u32,
    pub archive_names: bool,
    /// Disk rescue: where rescue job folders go (the GTK app's key).
    pub rescue_folder: Option<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            backup_folder: None,
            passes: 3,
            extract: true,
            auto_eject: true,
            reduced_motion: false,
            audio_folder: None,
            audio_flac: true,
            archive_library: None,
            archive_minutes: 20,
            archive_names: false,
            rescue_folder: None,
        }
    }
}

/// The settings file.
pub fn path() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config")
        })
        .join("drivesalvage")
        .join("settings.json")
}

fn read(path: &Path) -> Map<String, Value> {
    fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .unwrap_or_default()
}

impl Settings {
    /// From `path`; a missing or broken file gives the defaults.
    pub fn load(path: &Path) -> Settings {
        let m = read(path);
        let d = Settings::default();
        let flag = |k: &str, def: bool| m.get(k).and_then(Value::as_bool).unwrap_or(def);
        let folder = |k: &str| {
            m.get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        };
        Settings {
            backup_folder: folder("backup_folder"),
            audio_folder: folder("audio_folder"),
            audio_flac: flag("audio_flac", d.audio_flac),
            archive_library: folder("archive_library"),
            archive_minutes: m
                .get("archive_minutes")
                .and_then(Value::as_u64)
                .map_or(d.archive_minutes, |v| v.min(24 * 60) as u32),
            archive_names: flag("archive_names", d.archive_names),
            passes: m
                .get("passes")
                .and_then(Value::as_u64)
                .map_or(d.passes, |p| p.clamp(1, 99) as u32),
            extract: flag("extract", d.extract),
            auto_eject: flag("auto_eject", d.auto_eject),
            reduced_motion: flag("gui_reduced_motion", d.reduced_motion),
            rescue_folder: folder("rescue_folder"),
        }
    }

    /// Save atomically, keeping the keys of the GTK app.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let mut m = read(path);
        m.insert("backup_folder".into(), json!(self.backup_folder));
        m.insert("passes".into(), json!(self.passes.clamp(1, 99)));
        m.insert("extract".into(), json!(self.extract));
        m.insert("auto_eject".into(), json!(self.auto_eject));
        m.insert("gui_reduced_motion".into(), json!(self.reduced_motion));
        m.insert("audio_folder".into(), json!(self.audio_folder));
        m.insert("audio_flac".into(), json!(self.audio_flac));
        m.insert("archive_library".into(), json!(self.archive_library));
        m.insert("archive_minutes".into(), json!(self.archive_minutes));
        m.insert("archive_names".into(), json!(self.archive_names));
        m.insert("rescue_folder".into(), json!(self.rescue_folder));
        let dir = path.parent().ok_or("Invalid settings path")?;
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let tmp = path.with_extension("tmp");
        let text = serde_json::to_vec_pretty(&Value::Object(m)).map_err(|e| e.to_string())?;
        fs::write(&tmp, text).map_err(|e| e.to_string())?;
        fs::rename(&tmp, path).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_file_keeps_other_keys() {
        let dir = std::env::temp_dir().join(format!("ds-gui-settings-{}", std::process::id()));
        let p = dir.join("settings.json");
        assert_eq!(Settings::load(&p), Settings::default());
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            &p,
            r#"{"passes": 500, "scheme": "dark", "extract": false, "notify": true}"#,
        )
        .unwrap();
        let mut s = Settings::load(&p);
        assert_eq!(s.passes, 99);
        assert!(!s.extract);
        s.backup_folder = Some("/backups".into());
        s.reduced_motion = true;
        s.audio_folder = Some("/rips".into());
        s.audio_flac = false;
        s.save(&p).unwrap();
        let v: Value = serde_json::from_slice(&fs::read(&p).unwrap()).unwrap();
        assert_eq!(v["scheme"], "dark");
        assert_eq!(v["notify"], true);
        assert_eq!(v["backup_folder"], "/backups");
        assert_eq!(Settings::load(&p), s);
        fs::write(&p, "not json").unwrap();
        assert_eq!(Settings::load(&p), Settings::default());
        fs::remove_dir_all(dir).unwrap();
    }
}
