// SPDX-License-Identifier: GPL-3.0-or-later
//! The Drives page's state machine, free of any toolkit: every optical
//! drive and disk, the selected one and what was learned about it
//! (identity, capabilities, the drive database match, health and the
//! connection). Reading the details sends only read-only identify and log
//! commands, through the backend.
//!
//! Provenance: original code; the feature set is that of the 1.0.0-rc2
//! desktop app's Drives page.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use drivesalvage_appcore::devices::Hop;
use drivesalvage_appcore::disks::Level;

use crate::backup::Tone;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Kind {
    #[default]
    Optical,
    Disk,
}

/// A device as the list shows it (from sysfs, no device I/O).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Device {
    pub kind: Kind,
    pub node: PathBuf,
    pub vendor: String,
    pub model: String,
    /// "USB", "SATA/SAS", "NVMe" ... (disks).
    pub bus: String,
    pub size: Option<u64>,
    pub rotational: bool,
    pub removable: bool,
    /// The running system lives on it.
    pub system: bool,
}

impl Device {
    pub fn title(&self) -> String {
        let s = format!("{} {}", self.vendor.trim(), self.model.trim());
        let s = s.trim();
        if !s.is_empty() {
            s.to_owned()
        } else if self.kind == Kind::Optical {
            "Optical drive".into()
        } else {
            "Disk".into()
        }
    }

    /// "OPTICAL", "HDD", "SSD", "NVMe".
    pub fn kind_word(&self) -> &'static str {
        match self.kind {
            Kind::Optical => "OPTICAL",
            Kind::Disk if self.bus == "NVMe" => "NVMe",
            Kind::Disk if self.rotational => "HDD",
            Kind::Disk => "SSD",
        }
    }

    pub fn subtitle(&self) -> String {
        let mut p = vec![self.node.display().to_string()];
        match self.kind {
            Kind::Optical => p.push("CD / DVD / Blu-ray".into()),
            Kind::Disk => {
                if !self.bus.is_empty() {
                    p.push(self.bus.clone());
                }
                if self.removable {
                    p.push("removable".into());
                }
            }
        }
        p.join(" · ")
    }
}

/// What the details of one device say.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Details {
    /// (label, value).
    pub identity: Vec<(String, String)>,
    /// (label, value, fine): `false` marks a limitation.
    pub capabilities: Vec<(String, String, bool)>,
    /// Medium profiles the drive lists, and what it writes.
    pub profiles: Vec<String>,
    pub writes: Vec<String>,
    /// The drive database's lines; empty when it has no entry.
    pub db: Vec<(String, String)>,
    /// Why there are no database lines (not listed, not an optical drive).
    pub db_note: String,
    /// Disks: the SMART verdict, its reasons and the raw log text.
    pub health: Option<(Level, String)>,
    pub transport: Vec<Hop>,
    /// Firmware revision and update support, in plain lines.
    pub firmware: String,
    /// Steps of the identify that failed.
    pub errors: Vec<String>,
}

pub fn level_word(l: Level) -> &'static str {
    match l {
        Level::Good => "GOOD",
        Level::Unknown => "UNKNOWN",
        Level::Warning => "WARNING",
        Level::Failing => "FAILING",
    }
}

pub fn level_tone(l: Level) -> Tone {
    match l {
        Level::Good => Tone::Good,
        Level::Unknown => Tone::Unknown,
        Level::Warning => Tone::Warn,
        Level::Failing => Tone::Bad,
    }
}

#[derive(Debug, Clone, Default)]
pub struct Drives {
    pub devices: Vec<Device>,
    pub loaded: bool,
    pub selected: Option<PathBuf>,
    /// The selected device's details, once read (or why not).
    pub details: Option<(PathBuf, Result<Details, String>)>,
    /// Details being read for this device.
    pub reading: Option<PathBuf>,
}

impl Drives {
    /// A new device list. Keeps the selection when the device is still
    /// there, else selects the first one. Returns the device whose details
    /// should be read (a new selection).
    pub fn set_devices(&mut self, list: Vec<Device>) -> Option<Device> {
        self.loaded = true;
        self.devices = list;
        let keep = self
            .selected
            .as_ref()
            .and_then(|s| self.devices.iter().find(|d| &d.node == s))
            .cloned();
        match keep {
            Some(_) => None,
            None => {
                self.details = None;
                self.selected = self.devices.first().map(|d| d.node.clone());
                let d = self.devices.first().cloned()?;
                self.reading = Some(d.node.clone());
                Some(d)
            }
        }
    }

    pub fn current(&self) -> Option<usize> {
        let s = self.selected.as_ref()?;
        self.devices.iter().position(|d| &d.node == s)
    }

    pub fn device(&self) -> Option<&Device> {
        self.devices.get(self.current()?)
    }

    /// Select device `i`; returns it when its details should be read.
    pub fn select(&mut self, i: usize) -> Option<Device> {
        let d = self.devices.get(i)?.clone();
        if self.selected.as_ref() == Some(&d.node) {
            return None;
        }
        self.selected = Some(d.node.clone());
        self.details = None;
        self.reading = Some(d.node.clone());
        Some(d)
    }

    /// Read the selected device again.
    pub fn again(&mut self) -> Option<Device> {
        if self.reading.is_some() {
            return None;
        }
        let d = self.device()?.clone();
        self.reading = Some(d.node.clone());
        Some(d)
    }

    /// Details of `node` arrived; ignored unless it is still selected.
    pub fn set_details(&mut self, node: &Path, r: Result<Details, String>) -> bool {
        if self.reading.as_deref() == Some(node) {
            self.reading = None;
        }
        if self.selected.as_deref() != Some(node) {
            return false;
        }
        self.details = Some((node.to_owned(), r));
        true
    }

    pub fn details(&self) -> Option<&Details> {
        match &self.details {
            Some((n, Ok(d))) if Some(n) == self.selected.as_ref() => Some(d),
            _ => None,
        }
    }

    pub fn error(&self) -> Option<&str> {
        match &self.details {
            Some((n, Err(e))) if Some(n) == self.selected.as_ref() => Some(e),
            _ => None,
        }
    }

    pub fn busy(&self) -> bool {
        self.reading.is_some() && self.reading == self.selected
    }

    /// One list row: title, subtitle, meta, tone, badge, badge tone.
    pub fn row(&self, i: usize) -> Option<(String, String, String, Tone, String, Tone)> {
        let d = self.devices.get(i)?;
        let selected = self.selected.as_ref() == Some(&d.node);
        let health = selected
            .then(|| self.details().and_then(|x| x.health.as_ref()))
            .flatten();
        let (tone, badge, btone) = match (health, d.system) {
            (Some((l, _)), _) => (level_tone(*l), level_word(*l).to_owned(), level_tone(*l)),
            (None, true) => (Tone::Unknown, "SYSTEM".to_owned(), Tone::Accent),
            (None, false) if d.kind == Kind::Optical => {
                (Tone::Good, d.kind_word().to_owned(), Tone::Neutral)
            }
            (None, false) => (Tone::Unknown, d.kind_word().to_owned(), Tone::Neutral),
        };
        Some((
            d.title(),
            d.subtitle(),
            d.size.map(crate::human::bytes).unwrap_or_default(),
            tone,
            badge,
            btone,
        ))
    }

    /// "2 optical drives · 3 disks".
    pub fn counts(&self) -> String {
        let o = self
            .devices
            .iter()
            .filter(|d| d.kind == Kind::Optical)
            .count();
        let d = self.devices.len() - o;
        format!(
            "{o} optical drive{} · {d} disk{}",
            if o == 1 { "" } else { "s" },
            if d == 1 { "" } else { "s" }
        )
    }

    /// The headline under the device's name, with its tone.
    pub fn headline(&self) -> (String, Tone) {
        let Some(d) = self.device() else {
            return (String::new(), Tone::Neutral);
        };
        if self.busy() {
            return (
                match d.kind {
                    Kind::Optical => "Asking the drive who it is (read-only identify)…".into(),
                    Kind::Disk => "Reading identify data and SMART logs (read-only)…".into(),
                },
                Tone::Accent,
            );
        }
        if let Some(e) = self.error() {
            return (e.to_owned(), Tone::Bad);
        }
        let Some(x) = self.details() else {
            return (String::new(), Tone::Neutral);
        };
        match (&x.health, d.kind) {
            (Some((l, t)), _) => (
                format!(
                    "SMART {}: {}",
                    level_word(*l).to_lowercase(),
                    t.lines().next().unwrap_or_default()
                ),
                level_tone(*l),
            ),
            (None, Kind::Optical) => {
                let medium = x
                    .identity
                    .iter()
                    .find(|(l, _)| l == "Medium")
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default();
                if x.errors.is_empty() {
                    (format!("Answers normally · {medium}"), Tone::Good)
                } else {
                    (
                        format!(
                            "{} identify step{} failed · {medium}",
                            x.errors.len(),
                            if x.errors.len() == 1 { "" } else { "s" }
                        ),
                        Tone::Warn,
                    )
                }
            }
            (None, Kind::Disk) => ("Health not known".into(), Tone::Unknown),
        }
    }

    /// What the list says when it is empty.
    pub fn note(&self) -> &'static str {
        if self.loaded {
            "No drives found. Connect a drive and press F5."
        } else {
            "Looking for drives…"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(node: &str, kind: Kind) -> Device {
        Device {
            kind,
            node: node.into(),
            vendor: "DSTEST".into(),
            model: "Virtual".into(),
            bus: if kind == Kind::Disk {
                "USB".into()
            } else {
                String::new()
            },
            size: Some(500_000_000_000),
            rotational: false,
            removable: true,
            system: false,
        }
    }

    #[test]
    fn selection_details_and_late_answers() {
        let mut d = Drives::default();
        assert_eq!(d.note(), "Looking for drives…");
        let first = d.set_devices(vec![
            dev("/dev/sr1", Kind::Optical),
            dev("/dev/sdx", Kind::Disk),
        ]);
        assert_eq!(first.unwrap().node, PathBuf::from("/dev/sr1"));
        assert!(d.busy());
        assert!(d.headline().0.contains("identify"));
        // Another device is picked before the answer: the old answer is dropped.
        assert_eq!(d.select(1).unwrap().node, PathBuf::from("/dev/sdx"));
        assert!(d.select(1).is_none());
        assert!(!d.set_details(Path::new("/dev/sr1"), Ok(Details::default())));
        assert!(d.set_details(
            Path::new("/dev/sdx"),
            Ok(Details {
                health: Some((Level::Failing, "24 pending sectors\nmore".into())),
                ..Details::default()
            })
        ));
        assert_eq!(
            d.headline(),
            ("SMART failing: 24 pending sectors".into(), Tone::Bad)
        );
        assert_eq!(d.row(1).unwrap().4, "FAILING");
        assert_eq!(d.row(0).unwrap().4, "OPTICAL");
        assert_eq!(d.counts(), "1 optical drive · 1 disk");
        // A new list keeps the selection.
        assert!(d
            .set_devices(vec![
                dev("/dev/sr1", Kind::Optical),
                dev("/dev/sdx", Kind::Disk)
            ])
            .is_none());
        assert_eq!(d.current(), Some(1));
        assert!(d.again().is_some());
        assert!(d.again().is_none());
        d.set_details(Path::new("/dev/sdx"), Err("Permission denied".into()));
        assert_eq!(d.headline(), ("Permission denied".into(), Tone::Bad));
        // The device is gone: the first one is selected.
        assert!(d
            .set_devices(vec![dev("/dev/sr1", Kind::Optical)])
            .is_some());
        assert!(d.set_devices(Vec::new()).is_none());
        assert!(d.device().is_none() && d.row(0).is_none());
        assert_eq!(d.headline().0, "");
    }
}
