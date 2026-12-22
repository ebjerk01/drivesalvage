// SPDX-License-Identifier: GPL-3.0-or-later
//! The app's settings, kept as JSON under `XDG_CONFIG_HOME/drivesalvage`.
//!
//! Provenance: original code. Every option that changes what is sent to a
//! drive or kept from a disc is off by default (docs/SAFETY.md).

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::Result;

/// Colour scheme of the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Scheme {
    #[default]
    System,
    Light,
    Dark,
}

/// Everything the user can set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Where disc backups go (one folder per job).
    pub backup_folder: Option<PathBuf>,
    /// Where disk rescues go (one folder per job).
    pub rescue_folder: Option<PathBuf>,
    /// Read passes of a disc backup (1 forward + retries).
    pub passes: u32,
    /// Extract intact files after a backup.
    pub extract: bool,
    /// Eject the disc after a backup without damage.
    pub auto_eject: bool,
    /// Desktop notification when a job ends.
    pub notify: bool,
    pub scheme: Scheme,
    /// Grey option: keep the subchannel data of every CD sector read.
    pub preserve_subchannel: bool,
    /// Grey option: keep per-read timing.
    pub preserve_timing: bool,
    /// Opt-in drive state (SAFETY.md, "Drive state"): set the read speed and
    /// the drive's own retry count for a read, restored at its end.
    pub allow_drive_state: bool,
    /// `--read-speed` (max, min, N kB/s or Nx), when drive state is allowed.
    pub read_speed: String,
    /// `--retry-speed`, when drive state is allowed.
    pub retry_speed: String,
    /// `--drive-retries` (0-255), when drive state is allowed.
    pub drive_retries: Option<u8>,
    /// Disk rescue: seconds to wait for a USB disk that went away (0: off).
    pub wait_reconnect: u64,
    /// Disk rescue: SCSI command timeout in seconds for the run (0: off).
    pub read_timeout: u32,
    /// Disc backup: also write error-correction data (`IMAGE.ecc`) for the
    /// image of a backup without unreadable sectors.
    pub ecc_after_backup: bool,
    /// ECC redundancy: low, normal or high (see `ecc::REDUNDANCY`).
    pub ecc_redundancy: String,
    /// Where audio CD rips go (one folder per disc).
    pub audio_folder: Option<PathBuf>,
    /// Rip as FLAC (else WAV).
    pub audio_flac: bool,
    /// Burn policy: let the Burn page write discs and USB sticks (each
    /// write still needs its dry run and the typed identity). Off.
    pub allow_writing: bool,
    /// Disc library: the library folder (docs/ARCHIVE.md).
    pub archive_library: Option<PathBuf>,
    /// Disc library: time budget per disc in minutes (0: none).
    pub archive_minutes: u32,
    /// Disc library: a sound when a disc is done and the tray opens.
    pub archive_sound: bool,
    /// Disc library: name audio CDs from MusicBrainz after archiving them
    /// (online; off).
    pub archive_names: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            backup_folder: None,
            rescue_folder: None,
            passes: 3,
            extract: true,
            auto_eject: true,
            notify: true,
            scheme: Scheme::System,
            preserve_subchannel: false,
            preserve_timing: false,
            allow_drive_state: false,
            read_speed: String::new(),
            retry_speed: String::new(),
            drive_retries: None,
            wait_reconnect: 0,
            read_timeout: 0,
            ecc_after_backup: false,
            ecc_redundancy: "normal".into(),
            audio_folder: None,
            audio_flac: true,
            allow_writing: false,
            archive_library: None,
            archive_minutes: 20,
            archive_sound: true,
            archive_names: false,
        }
    }
}

/// The settings file.
pub fn path() -> PathBuf {
    crate::xdg("XDG_CONFIG_HOME", ".config").join("settings.json")
}

impl Settings {
    /// Load from `path`; a missing or unreadable file gives the defaults. The
    /// backup folder of the first app version (`backup-folder.json` next to
    /// it) is taken over.
    pub fn load(path: &Path) -> Settings {
        let mut s: Settings = fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        if s.backup_folder.is_none() {
            if let Some(dir) = path.parent() {
                s.backup_folder = crate::load_folder(&dir.join("backup-folder.json"));
            }
        }
        s.passes = s.passes.clamp(1, 99);
        s
    }

    /// Save atomically.
    pub fn save(&self, path: &Path) -> Result<()> {
        let dir = path.parent().ok_or("Invalid settings path")?;
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let tmp = path.with_extension("tmp");
        let text = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        fs::write(&tmp, text).map_err(|e| e.to_string())?;
        fs::rename(&tmp, path).map_err(|e| e.to_string())?;
        // Keep the first version's file in step for older builds.
        if let Some(f) = &self.backup_folder {
            let _ = crate::save_folder(&dir.join("backup-folder.json"), f);
        }
        Ok(())
    }

    /// Problems with the drive-state options, for the settings page. Empty
    /// when they are off or valid.
    pub fn drive_state_errors(&self) -> Vec<String> {
        use drivesalvage::optical::SpeedArg;
        let mut out = Vec::new();
        if !self.allow_drive_state {
            return out;
        }
        for (flag, v) in [
            ("Read speed", &self.read_speed),
            ("Retry speed", &self.retry_speed),
        ] {
            if !v.trim().is_empty() {
                if let Err(e) = SpeedArg::parse(flag, v) {
                    out.push(e);
                }
            }
        }
        out
    }

    /// The `optical read` options these settings add (passes, drive state).
    pub fn read_args(&self) -> Vec<String> {
        let mut a = vec!["--passes".to_owned(), self.passes.clamp(1, 99).to_string()];
        if self.allow_drive_state {
            let mut extra = Vec::new();
            for (flag, v) in [
                ("--read-speed", &self.read_speed),
                ("--retry-speed", &self.retry_speed),
            ] {
                if !v.trim().is_empty() {
                    extra.push(flag.to_owned());
                    extra.push(v.trim().to_owned());
                }
            }
            if let Some(n) = self.drive_retries {
                extra.push("--drive-retries".to_owned());
                extra.push(n.to_string());
            }
            if !extra.is_empty() {
                a.push("--allow-drive-state".to_owned());
                a.extend(extra);
            }
        }
        a
    }

    /// The `dsr init` options these settings add (grey options).
    pub fn init_args(&self) -> Vec<String> {
        let mut a = Vec::new();
        if self.preserve_subchannel {
            a.push("--preserve-subchannel".to_owned());
        }
        if self.preserve_timing {
            a.push("--preserve-timing".to_owned());
        }
        a
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_safe() {
        let s = Settings::default();
        assert!(!s.preserve_subchannel && !s.preserve_timing && !s.allow_drive_state);
        assert!(!s.ecc_after_backup);
        assert_eq!(s.ecc_redundancy, "normal");
        assert!(s.audio_flac && s.audio_folder.is_none());
        assert!(!s.allow_writing);
        assert_eq!(s.read_args(), ["--passes", "3"]);
        assert!(s.init_args().is_empty());
    }

    #[test]
    fn drive_state_only_when_allowed() {
        let mut s = Settings {
            read_speed: "4x".into(),
            drive_retries: Some(5),
            ..Settings::default()
        };
        assert_eq!(s.read_args(), ["--passes", "3"]);
        s.allow_drive_state = true;
        assert_eq!(
            s.read_args(),
            [
                "--passes",
                "3",
                "--allow-drive-state",
                "--read-speed",
                "4x",
                "--drive-retries",
                "5"
            ]
        );
        assert!(s.drive_state_errors().is_empty());
        s.retry_speed = "fast".into();
        assert_eq!(s.drive_state_errors().len(), 1);
        // Allowed, but nothing to change: no gate flag at all.
        let empty = Settings {
            allow_drive_state: true,
            ..Settings::default()
        };
        assert_eq!(empty.read_args(), ["--passes", "3"]);
    }

    #[test]
    fn save_load_and_migrate() {
        let dir = std::env::temp_dir().join(format!("ds-ui-settings-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("settings.json");
        // Old file only.
        crate::save_folder(&dir.join("backup-folder.json"), Path::new("/backups")).unwrap();
        assert_eq!(
            Settings::load(&p).backup_folder.as_deref(),
            Some(Path::new("/backups"))
        );
        let s = Settings {
            backup_folder: Some("/elsewhere".into()),
            passes: 5,
            preserve_timing: true,
            scheme: Scheme::Dark,
            ..Settings::default()
        };
        s.save(&p).unwrap();
        assert_eq!(Settings::load(&p), s);
        // Unknown and missing fields are fine; nonsense gives the defaults.
        fs::write(&p, r#"{"passes": 0, "future": 1}"#).unwrap();
        assert_eq!(Settings::load(&p).passes, 1);
        fs::write(&p, "not json").unwrap();
        assert_eq!(Settings::load(&p).passes, 3);
        fs::remove_dir_all(dir).unwrap();
    }
}
