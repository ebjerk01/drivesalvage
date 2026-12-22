// SPDX-License-Identifier: GPL-3.0-or-later
//! The background service's settings (`service.json` next to the alert
//! settings) and where it keeps its socket and state.
//!
//! Provenance: original code; XDG Base Directory Specification 0.8 for the
//! locations (through `drivesalvage_vhba::paths`).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use drivesalvage_vhba::paths;

/// Overrides the control socket path (tests).
pub const ENV_SOCKET: &str = "DRIVESALVAGE_SERVICE_SOCKET";
/// Overrides the state file path (tests).
pub const ENV_STATE: &str = "DRIVESALVAGE_SERVICE_STATE";
/// The settings file's name in the configuration folder.
pub const CONFIG_FILE: &str = "service.json";
/// The systemd user unit.
pub const UNIT: &str = "drivesalvage-service.service";

fn var(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// The control socket: `$XDG_RUNTIME_DIR/drivesalvage/service.sock`.
pub fn socket() -> PathBuf {
    var(ENV_SOCKET).unwrap_or_else(|| paths::daemon_dir().join("service.sock"))
}

/// The job queue and state: `$XDG_STATE_HOME/drivesalvage/service-state.json`.
pub fn state_file() -> PathBuf {
    var(ENV_STATE).unwrap_or_else(|| {
        paths::state_home()
            .join("drivesalvage")
            .join("service-state.json")
    })
}

/// The settings file: `~/.config/drivesalvage/service.json`.
pub fn config_file() -> PathBuf {
    drivesalvage_notify::config::dir().join(CONFIG_FILE)
}

/// What the service does when it runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServiceConfig {
    /// The disc library batches archive into.
    pub library: Option<PathBuf>,
    /// The drives it watches; empty: every optical drive (with
    /// `drive_vendor`, those of that vendor).
    pub drives: Vec<PathBuf>,
    pub drive_vendor: Option<String>,
    /// A preset of the library for its batches.
    pub preset: Option<String>,
    /// An inserted disc starts a batch that ends when no new disc arrives
    /// for this many minutes.
    pub idle_minutes: f64,
    /// Seconds between checks for a new disc while no batch runs.
    pub poll_seconds: u64,
    /// Send alerts (the alert settings decide which and where).
    pub alerts: bool,
    /// Name audio CDs from MusicBrainz (online, off by default).
    pub names: bool,
    /// A robot loader feeds the drives (`sim`, `program:PATH`).
    pub loader: Option<String>,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        ServiceConfig {
            library: None,
            drives: Vec::new(),
            drive_vendor: None,
            preset: None,
            idle_minutes: 10.0,
            poll_seconds: 3,
            alerts: true,
            names: false,
            loader: None,
        }
    }
}

fn switch(v: &str) -> Result<bool, String> {
    match v {
        "on" | "true" | "yes" | "1" => Ok(true),
        "off" | "false" | "no" | "0" => Ok(false),
        o => Err(format!("'{o}': expected on or off")),
    }
}

fn opt(v: &str) -> Option<String> {
    let v = v.trim();
    (!v.is_empty() && v != "none").then(|| v.to_owned())
}

/// The keys of `service config set`.
pub const KEYS: &[&str] = &[
    "library",
    "drives",
    "drive-vendor",
    "preset",
    "idle-minutes",
    "poll-seconds",
    "alerts",
    "names",
    "loader",
];

impl ServiceConfig {
    /// Reads the settings; a missing file gives the defaults.
    pub fn load(path: &Path) -> Result<ServiceConfig, String> {
        match std::fs::read(path) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ServiceConfig::default()),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    /// Saves atomically.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        drivesalvage_archive::fsutil::write_json(path, self)
    }

    /// Changes one setting (`KEYS`); an empty value or `none` clears an
    /// optional one.
    pub fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
        match key.replace('_', "-").as_str() {
            "library" => {
                self.library = opt(value).map(PathBuf::from);
                if let Some(l) = &self.library {
                    if !l.is_absolute() {
                        return Err("library: give an absolute path".into());
                    }
                }
            }
            "drives" => {
                self.drives = match value.trim() {
                    "" | "all" => Vec::new(),
                    v => v
                        .split(',')
                        .map(|d| PathBuf::from(d.trim()))
                        .filter(|d| !d.as_os_str().is_empty())
                        .collect(),
                };
                if self.drives.iter().any(|d| !d.is_absolute()) {
                    return Err("drives: give device paths (/dev/sr1,/dev/sr2) or all".into());
                }
            }
            "drive-vendor" => self.drive_vendor = opt(value),
            "preset" => self.preset = opt(value),
            "idle-minutes" => {
                let m: f64 = value
                    .parse()
                    .map_err(|_| format!("idle-minutes: '{value}' is not a number"))?;
                if !(0.1..=10_000.0).contains(&m) {
                    return Err("idle-minutes must be 0.1 to 10000".into());
                }
                self.idle_minutes = m;
            }
            "poll-seconds" => {
                let s: u64 = value
                    .parse()
                    .map_err(|_| format!("poll-seconds: '{value}' is not a number"))?;
                if !(1..=3600).contains(&s) {
                    return Err("poll-seconds must be 1 to 3600".into());
                }
                self.poll_seconds = s;
            }
            "alerts" => self.alerts = switch(value)?,
            "names" => self.names = switch(value)?,
            "loader" => self.loader = opt(value),
            o => {
                return Err(format!(
                    "unknown setting '{o}' (settings: {})",
                    KEYS.join(", ")
                ))
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_and_checks() {
        let mut c = ServiceConfig::default();
        c.set("library", "/home/u/DiscLibrary").unwrap();
        c.set("drives", "/dev/sr1, /dev/sr2").unwrap();
        c.set("idle_minutes", "2.5").unwrap();
        c.set("names", "on").unwrap();
        assert_eq!(c.drives.len(), 2);
        assert!(c.set("library", "relative").is_err());
        assert!(c.set("drives", "sr1").is_err());
        assert!(c.set("idle-minutes", "0").is_err());
        assert!(c.set("poll-seconds", "x").is_err());
        assert!(c.set("nope", "1").is_err());
        c.set("drives", "all").unwrap();
        assert!(c.drives.is_empty());
        let dir = std::env::temp_dir().join(format!("ds-svc-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(CONFIG_FILE);
        assert_eq!(ServiceConfig::load(&p).unwrap(), ServiceConfig::default());
        c.save(&p).unwrap();
        assert_eq!(ServiceConfig::load(&p).unwrap(), c);
        std::fs::write(&p, b"{not json").unwrap();
        assert!(ServiceConfig::load(&p).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
