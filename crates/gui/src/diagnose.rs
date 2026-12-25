// SPDX-License-Identifier: GPL-3.0-or-later
//! The Diagnose page's state machine, free of any toolkit: pick a drive or
//! disk (or saved identify / log / smartctl reports), ask it about itself
//! with read-only commands, and show the diagnosis: its state, findings,
//! what can be recovered, the next safe steps, what not to do, firmware,
//! and the page to continue on.
//!
//! Provenance: original code over appcore's `diagnose`; the feature set
//! is that of the 1.0.0-rc2 desktop app's Diagnose page.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use drivesalvage_appcore::diagnose::View;
use drivesalvage_diag::db::Severity;
use drivesalvage_diag::engine::State;

use crate::backup::Tone;
use crate::drives::{Device, Kind};

/// One finding row: title, detail, tone, word.
pub type Finding = (String, String, Tone, &'static str);

pub fn state_tone(s: State) -> Tone {
    match s {
        State::NoProblemFound => Tone::Good,
        State::Degraded | State::NoMedium => Tone::Warn,
        State::Failing | State::FirmwareFailure => Tone::Bad,
    }
}

pub fn state_word(s: State) -> &'static str {
    match s {
        State::NoProblemFound => "HEALTHY",
        State::Degraded => "DEGRADED",
        State::Failing => "FAILING",
        State::FirmwareFailure => "FIRMWARE",
        State::NoMedium => "NO MEDIUM",
    }
}

#[derive(Debug, Clone, Default)]
pub struct Diagnose {
    pub devices: Vec<Device>,
    pub loaded: bool,
    pub selected: Option<PathBuf>,
    /// What is being asked, while it runs.
    pub asking: Option<String>,
    pub view: Option<View>,
    pub error: Option<String>,
    /// A diagnosis to run once the list has this device.
    pub pending: Option<PathBuf>,
}

impl Diagnose {
    pub fn busy(&self) -> bool {
        self.asking.is_some()
    }

    /// A new device list (selection kept by path). Returns a device to
    /// diagnose now (one asked for before the list had it).
    pub fn set_devices(&mut self, list: Vec<Device>) -> Option<PathBuf> {
        self.loaded = true;
        self.devices = list;
        if let Some(p) = self.pending.take() {
            if self.devices.iter().any(|d| d.node == p) {
                self.selected = Some(p.clone());
                return self.run();
            }
        }
        if !self
            .selected
            .as_ref()
            .is_some_and(|s| self.devices.iter().any(|d| &d.node == s))
        {
            self.selected = self.devices.first().map(|d| d.node.clone());
        }
        None
    }

    pub fn current(&self) -> Option<usize> {
        let s = self.selected.as_ref()?;
        self.devices.iter().position(|d| &d.node == s)
    }

    pub fn select(&mut self, i: usize) {
        if self.busy() {
            return;
        }
        if let Some(d) = self.devices.get(i) {
            self.selected = Some(d.node.clone());
        }
    }

    /// Diagnose `p` (from another page): now when listed, else after the
    /// next list. Returns the device to diagnose now.
    pub fn ask_for(&mut self, p: PathBuf) -> Option<PathBuf> {
        if self.devices.iter().any(|d| d.node == p) {
            self.selected = Some(p);
            self.run()
        } else {
            self.pending = Some(p);
            None
        }
    }

    /// Start a diagnosis of the selected device.
    pub fn run(&mut self) -> Option<PathBuf> {
        if self.busy() {
            return None;
        }
        let p = self.selected.clone()?;
        self.asking = Some(format!("Asking {} about itself (read-only)…", p.display()));
        self.error = None;
        Some(p)
    }

    /// Start a diagnosis from saved reports.
    pub fn from_files(&mut self, paths: Vec<PathBuf>) -> Option<Vec<PathBuf>> {
        if self.busy() || paths.is_empty() {
            return None;
        }
        self.asking = Some("Reading the saved reports…".into());
        self.error = None;
        Some(paths)
    }

    pub fn set_view(&mut self, r: Result<View, String>) {
        self.asking = None;
        match r {
            Ok(v) => {
                self.view = Some(v);
                self.error = None;
            }
            Err(e) => {
                self.view = None;
                self.error = Some(e);
            }
        }
    }

    pub fn headline(&self) -> (String, Tone) {
        if let Some(a) = &self.asking {
            return (a.clone(), Tone::Accent);
        }
        if let Some(e) = &self.error {
            return (e.clone(), Tone::Bad);
        }
        match &self.view {
            Some(v) => (v.headline.clone(), state_tone(v.state)),
            None if self.devices.is_empty() && self.loaded => (
                "No drives or disks found. Connect one and press F5, or read saved reports.".into(),
                Tone::Neutral,
            ),
            None => (
                "Choose a drive or disk and press Diagnose: only read-only identify and log commands are sent.".into(),
                Tone::Neutral,
            ),
        }
    }

    /// The badge: while asking and before a diagnosis the page's state;
    /// after one, the device's state (its verdict, in its tone).
    pub fn word(&self) -> (&'static str, Tone) {
        use crate::status::Status;
        if self.busy() {
            return Status::Working.pair();
        }
        if self.error.is_some() {
            return Status::Failed.pair();
        }
        match &self.view {
            Some(v) => (state_word(v.state), state_tone(v.state)),
            None if self.devices.is_empty() && self.loaded => Status::Blocked.pair(),
            None => Status::idle(false, !self.busy() && self.selected.is_some()).pair(),
        }
    }

    /// "Optical drive · /dev/sr1".
    pub fn source(&self) -> String {
        match &self.view {
            Some(v) => format!(
                "{} · {}",
                if v.optical { "Optical drive" } else { "Disk" },
                v.source
            ),
            None => String::new(),
        }
    }

    pub fn findings(&self) -> Vec<Finding> {
        let Some(v) = &self.view else {
            return Vec::new();
        };
        v.findings
            .iter()
            .map(|(s, t, d)| {
                let (tone, w) = match s {
                    Severity::Critical => (Tone::Bad, "CRITICAL"),
                    Severity::Warning => (Tone::Warn, "WARNING"),
                    Severity::Info => (Tone::Neutral, "INFO"),
                };
                (t.clone(), d.clone(), tone, w)
            })
            .collect()
    }

    /// The next safe steps: (what, command).
    pub fn steps(&self) -> Vec<(String, String)> {
        let Some(v) = &self.view else {
            return Vec::new();
        };
        v.steps
            .iter()
            .map(|s| match s.split_once("\n    ") {
                Some((a, b)) => (a.to_owned(), b.trim().to_owned()),
                None => (s.clone(), String::new()),
            })
            .collect()
    }

    /// The button to continue on another page: (label, page, device).
    pub fn next(&self) -> Option<(String, &'static str, Option<PathBuf>)> {
        let n = self.view.as_ref()?.next.as_ref()?;
        Some((
            n.label.trim_end_matches('…').to_owned(),
            n.page,
            n.device.clone(),
        ))
    }

    /// One device's line for the chooser.
    pub fn device_line(d: &Device) -> String {
        match d.kind {
            Kind::Optical => format!("{} · {}", d.title(), d.node.display()),
            Kind::Disk => format!(
                "{} · {}{}",
                d.title(),
                d.node.display(),
                d.size
                    .map(|s| format!(" · {}", crate::human::bytes(s)))
                    .unwrap_or_default()
            ),
        }
    }

    pub fn device(&self) -> Option<&Device> {
        self.devices.get(self.current()?)
    }

    pub fn is_selected(&self, p: &Path) -> bool {
        self.selected.as_deref() == Some(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivesalvage_appcore::diagnose::Next;

    fn dev(n: &str) -> Device {
        Device {
            kind: Kind::Disk,
            node: n.into(),
            vendor: "DSTEST".into(),
            model: "Disk".into(),
            ..Device::default()
        }
    }

    pub fn view() -> View {
        View {
            source: "/dev/sdx".into(),
            optical: false,
            state: State::Failing,
            headline: "Failing: copy what you can now".into(),
            summary: "24 pending sectors".into(),
            findings: vec![
                (Severity::Info, "Hours".into(), "21,000".into()),
                (Severity::Critical, "Pending".into(), "24 sectors".into()),
            ],
            recoverable: vec!["Most of the data".into()],
            steps: vec!["Image it\n    drivesalvage image /dev/sdx out.img out.map".into()],
            do_not: vec!["Run fsck".into()],
            firmware: vec!["Revision 1.0".into()],
            next: Some(Next {
                page: "rescue",
                device: Some("/dev/sdx".into()),
                label: "Rescue This Disk…".into(),
            }),
            seed_data: true,
        }
    }

    #[test]
    fn select_run_view_and_ask_from_another_page() {
        let mut d = Diagnose::default();
        assert!(d.run().is_none());
        assert!(d.ask_for("/dev/sdy".into()).is_none());
        assert_eq!(
            d.set_devices(vec![dev("/dev/sdx"), dev("/dev/sdy")]),
            Some("/dev/sdy".into())
        );
        assert!(d.busy());
        assert!(d.run().is_none());
        d.set_view(Ok(view()));
        assert_eq!(d.word(), ("FAILING", Tone::Bad));
        assert_eq!(
            d.steps()[0].1,
            "drivesalvage image /dev/sdx out.img out.map"
        );
        assert_eq!(d.findings()[1].3, "CRITICAL");
        assert_eq!(d.next().unwrap().0, "Rescue This Disk");
        d.select(0);
        assert_eq!(d.current(), Some(0));
        d.run();
        d.set_view(Err("Permission denied".into()));
        assert_eq!(d.headline(), ("Permission denied".into(), Tone::Bad));
        assert!(d.view.is_none());
        assert!(d.from_files(vec!["/r/identify.json".into()]).is_some());
    }
}
