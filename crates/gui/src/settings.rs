// SPDX-License-Identifier: GPL-3.0-or-later
//! The settings the app uses, kept in the shared settings file
//! (`$XDG_CONFIG_HOME/drivesalvage/settings.json`, appcore's
//! `settings::Settings`, which the command line reads too). Keys this app
//! does not know are kept as they are when it saves.
//!
//! Provenance: original code; key names are those of the 1.0.0-rc2 desktop
//! app's settings file (docs/GUI.md, History).
#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};

use drivesalvage_appcore::settings::Settings as CoreSettings;
use serde_json::{json, Map, Value};

/// The shared settings (every key of appcore's [`CoreSettings`], so the
/// Settings page can show and change each of them) and this app's own.
/// Fields of the shared settings are reached through `Deref`
/// (`settings.backup_folder`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Settings {
    pub core: CoreSettings,
    /// This app only: no spinner, pulse or animated map.
    pub reduced_motion: bool,
}

impl std::ops::Deref for Settings {
    type Target = CoreSettings;
    fn deref(&self) -> &CoreSettings {
        &self.core
    }
}

impl std::ops::DerefMut for Settings {
    fn deref_mut(&mut self) -> &mut CoreSettings {
        &mut self.core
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
    /// From `path`; a missing or broken file gives the defaults, and a
    /// value of the wrong kind gives that key's default (the others are
    /// kept).
    pub fn load(path: &Path) -> Settings {
        let m = read(path);
        let d = CoreSettings::default();
        let Ok(Value::Object(mut merged)) = serde_json::to_value(&d) else {
            return Settings::default();
        };
        for (k, v) in &m {
            let Some(old) = merged.get(k).cloned() else {
                continue;
            };
            merged.insert(k.clone(), v.clone());
            if serde_json::from_value::<CoreSettings>(Value::Object(merged.clone())).is_err() {
                merged.insert(k.clone(), old);
            }
        }
        let mut core: CoreSettings =
            serde_json::from_value(Value::Object(merged)).unwrap_or_default();
        core.passes = core.passes.clamp(1, 99);
        core.archive_minutes = core.archive_minutes.min(24 * 60);
        for f in [
            &mut core.backup_folder,
            &mut core.rescue_folder,
            &mut core.audio_folder,
            &mut core.archive_library,
        ] {
            if f.as_ref().is_some_and(|p| p.as_os_str().is_empty()) {
                *f = None;
            }
        }
        Settings {
            core,
            reduced_motion: m
                .get("gui_reduced_motion")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }
    }

    /// Save atomically, keeping the keys this app does not know.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let mut m = read(path);
        let mut core = self.core.clone();
        core.passes = core.passes.clamp(1, 99);
        if let Ok(Value::Object(c)) = serde_json::to_value(&core) {
            m.extend(c);
        }
        m.insert("gui_reduced_motion".into(), json!(self.reduced_motion));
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
