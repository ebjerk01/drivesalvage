// SPDX-License-Identifier: GPL-3.0-or-later
//! The Settings page's state machine, free of any toolkit. Every setting of
//! appcore's `settings::Settings` (the shared settings file), grouped in
//! four tabs: General (appearance, notifications, language), Jobs (Disc
//! backup, Disk rescue, Audio CD, Disc library and its background
//! service), Alerts (appcore `alerts`) and Opt-in (the grey preservation
//! options, drive state, writing, the drive-state helper): everything there
//! is off by default and marked so.
//!
//! Changes are applied by key ([`set_flag`], [`set_number`], [`set_text`],
//! [`set_choice`], [`set_folder`]) and saved at once by the glue. Alert
//! fields are kept as typed until "Save alerts" sends them to appcore,
//! which refuses values that do not check out.
//!
//! Provenance: original code; the groups and texts are those of the
//! 1.0.0-rc2 desktop app's Settings page (its crates/ui/src/pages/settings.rs,
//! settings_alerts.rs).
#![forbid(unsafe_code)]

use std::path::PathBuf;

use drivesalvage_appcore::alerts::{Form, SECURITY};
use drivesalvage_appcore::ecc::REDUNDANCY;
use drivesalvage_appcore::settings::Scheme;

use crate::backup::Tone;
use crate::settings::Settings;

/// The colour schemes, in chooser order.
pub const SCHEMES: [(&str, Scheme); 3] = [
    ("Follow the system", Scheme::System),
    ("Light", Scheme::Light),
    ("Dark", Scheme::Dark),
];

/// Switch a setting by key. Returns false for an unknown key.
pub fn set_flag(s: &mut Settings, key: &str, v: bool) -> bool {
    match key {
        "reduced_motion" => s.reduced_motion = v,
        "notify" => s.notify = v,
        "extract" => s.extract = v,
        "auto_eject" => s.auto_eject = v,
        "ecc_after_backup" => s.ecc_after_backup = v,
        "audio_flac" => s.audio_flac = v,
        "archive_sound" => s.archive_sound = v,
        "archive_names" => s.archive_names = v,
        "preserve_subchannel" => s.preserve_subchannel = v,
        "preserve_timing" => s.preserve_timing = v,
        "allow_drive_state" => s.allow_drive_state = v,
        "set_drive_retries" => {
            s.drive_retries = if v {
                Some(s.drive_retries.unwrap_or(3))
            } else {
                None
            }
        }
        "allow_writing" => s.allow_writing = v,
        _ => return false,
    }
    true
}

/// A number by key, clamped to its range. Returns false for an unknown key.
pub fn set_number(s: &mut Settings, key: &str, v: i32) -> bool {
    let v = v.max(0);
    match key {
        "passes" => s.passes = v.clamp(1, 99) as u32,
        "wait_reconnect" => s.wait_reconnect = v.min(24 * 3600) as u64,
        "read_timeout" => s.read_timeout = v.min(3600) as u32,
        "archive_minutes" => s.archive_minutes = v.min(24 * 60) as u32,
        "drive_retries" => {
            if s.drive_retries.is_some() {
                s.drive_retries = Some(v.min(255) as u8)
            }
        }
        _ => return false,
    }
    true
}

/// A text by key. Returns false for an unknown key.
pub fn set_text(s: &mut Settings, key: &str, v: &str) -> bool {
    match key {
        "read_speed" => s.read_speed = v.trim().to_owned(),
        "retry_speed" => s.retry_speed = v.trim().to_owned(),
        _ => return false,
    }
    true
}

/// A chooser by key (`scheme`, `ecc_redundancy`). Returns false for an
/// unknown key or index.
pub fn set_choice(s: &mut Settings, key: &str, i: usize) -> bool {
    match key {
        "scheme" => match SCHEMES.get(i) {
            Some((_, v)) => s.scheme = *v,
            None => return false,
        },
        "ecc_redundancy" => match REDUNDANCY.get(i) {
            Some((v, _, _)) => s.ecc_redundancy = (*v).to_owned(),
            None => return false,
        },
        _ => return false,
    }
    true
}

/// A folder by key (`None`: the default). Returns false for an unknown key.
pub fn set_folder(s: &mut Settings, key: &str, p: Option<PathBuf>) -> bool {
    match key {
        "backup_folder" => s.backup_folder = p,
        "rescue_folder" => s.rescue_folder = p,
        "audio_folder" => s.audio_folder = p,
        "archive_library" => s.archive_library = p,
        _ => return false,
    }
    true
}

/// The chooser index of the colour scheme.
pub fn scheme_index(s: &Settings) -> usize {
    SCHEMES
        .iter()
        .position(|(_, v)| *v == s.scheme)
        .unwrap_or(0)
}

/// The chooser index of the ECC redundancy (normal when unknown).
pub fn redundancy_index(s: &Settings) -> usize {
    REDUNDANCY
        .iter()
        .position(|(v, _, _)| *v == s.ecc_redundancy)
        .unwrap_or(1)
}

/// How many opt-in options are on (for the tab's count).
pub fn opt_ins_on(s: &Settings) -> usize {
    [
        s.preserve_subchannel,
        s.preserve_timing,
        s.allow_drive_state,
        s.allow_writing,
    ]
    .iter()
    .filter(|b| **b)
    .count()
}

/// The background service as the page saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Service {
    pub running: bool,
    pub on: bool,
}

/// Key/value pairs (alert settings or secrets).
pub type Pairs = Vec<(String, String)>;

#[derive(Debug, Clone, Default)]
pub struct Prefs {
    pub loaded: bool,
    /// The alert settings as read (an error: the file is damaged; saving is
    /// refused until it is fixed).
    pub alerts: Option<Result<Form, String>>,
    /// Alert keys changed on the page and not saved yet, in order.
    pub pending: Vec<(String, String)>,
    /// Secrets typed and not saved yet: (name, value).
    pub secrets: Vec<(String, String)>,
    pub saving_alerts: bool,
    /// The last alert save or test: ok and the text.
    pub alert_result: Option<(bool, String)>,
    pub testing: bool,
    pub service: Option<Service>,
    pub service_busy: bool,
    pub service_error: Option<String>,
    /// Saving the settings file failed.
    pub save_error: Option<String>,
}

impl Prefs {
    pub fn set_alerts(&mut self, r: Result<Form, String>) {
        self.alerts = Some(r);
        self.loaded = true;
    }

    /// The alert form as the page shows it: as read, with the pending
    /// changes applied.
    pub fn form(&self) -> Form {
        let mut f = match &self.alerts {
            Some(Ok(f)) => f.clone(),
            _ => Form::default(),
        };
        for (k, v) in &self.pending {
            apply_alert(&mut f, k, v);
        }
        f
    }

    /// An alert field changed (key as `alert config set` names it).
    pub fn alert_edit(&mut self, key: &str, value: &str) {
        self.pending.retain(|(k, _)| k != key);
        self.pending.push((key.to_owned(), value.to_owned()));
        self.alert_result = None;
    }

    /// A password or token typed (empty: clear it when saved).
    pub fn secret_edit(&mut self, name: &str, value: &str) {
        self.secrets.retain(|(k, _)| k != name);
        self.secrets.push((name.to_owned(), value.to_owned()));
        self.alert_result = None;
    }

    pub fn alerts_dirty(&self) -> bool {
        !self.pending.is_empty() || !self.secrets.is_empty()
    }

    /// Why the alerts cannot be saved now.
    pub fn alerts_blocker(&self) -> Option<String> {
        match &self.alerts {
            None => Some("Reading the alert settings…".into()),
            Some(Err(e)) => Some(format!(
                "The alert settings cannot be read, so they are not saved: {e}"
            )),
            Some(Ok(_)) if self.saving_alerts || self.testing => Some("Working…".into()),
            Some(Ok(_)) if !self.alerts_dirty() => Some("Nothing changed".into()),
            Some(Ok(_)) => None,
        }
    }

    /// Start saving: the changes to send (fields first: a channel is
    /// switched on only after its fields are in), the secrets.
    pub fn save_alerts(&mut self) -> Option<(Pairs, Pairs)> {
        if self.alerts_blocker().is_some() {
            return None;
        }
        self.saving_alerts = true;
        let mut keys = self.pending.clone();
        keys.sort_by_key(|(k, _)| k.ends_with(".enabled") || k == "desktop");
        Some((keys, self.secrets.clone()))
    }

    /// The save ended: the keys that failed stay pending, with the first
    /// error. `form` is the alert settings read again.
    pub fn alerts_saved(
        &mut self,
        failed: Vec<(String, String, String)>,
        form: Result<Form, String>,
    ) {
        self.saving_alerts = false;
        self.alert_result = Some(match failed.first() {
            None => (true, "Alert settings saved".into()),
            Some((k, _, e)) => (false, format!("{k}: {e}")),
        });
        self.pending = failed
            .iter()
            .filter(|(k, _, _)| !is_secret(k))
            .map(|(k, v, _)| (k.clone(), v.clone()))
            .collect();
        self.secrets = failed
            .iter()
            .filter(|(k, _, _)| is_secret(k))
            .map(|(k, v, _)| (k.clone(), v.clone()))
            .collect();
        self.alerts = Some(form);
    }

    pub fn start_test(&mut self) -> bool {
        if self.testing || self.saving_alerts || !matches!(self.alerts, Some(Ok(_))) {
            return false;
        }
        self.testing = true;
        self.alert_result = None;
        true
    }

    pub fn tested(&mut self, r: Result<(bool, String), String>) {
        self.testing = false;
        self.alert_result = Some(r.unwrap_or_else(|e| (false, e)));
    }

    /// The alert line under the buttons.
    pub fn alert_text(&self) -> (String, Tone) {
        if self.saving_alerts {
            return ("Saving…".into(), Tone::Accent);
        }
        if self.testing {
            return (
                "Sending a test alert through every channel that is on…".into(),
                Tone::Accent,
            );
        }
        match (&self.alert_result, &self.alerts) {
            (_, Some(Err(e))) => (format!("The alert settings cannot be read: {e}"), Tone::Bad),
            (Some((true, t)), _) => (t.clone(), Tone::Good),
            (Some((false, t)), _) => (t.clone(), Tone::Bad),
            (None, _) if self.alerts_dirty() => ("Changes not saved yet".into(), Tone::Warn),
            (None, _) => (
                "Alerts tell you when a job ends or a scheduled backup needs attention.".into(),
                Tone::Neutral,
            ),
        }
    }

    pub fn set_service(&mut self, s: Service) {
        self.service = Some(s);
        self.service_busy = false;
    }

    /// The background service's line.
    pub fn service_text(&self, library: bool) -> (String, Tone) {
        if self.service_busy {
            return ("Asking the service…".into(), Tone::Accent);
        }
        if let Some(e) = &self.service_error {
            return (e.clone(), Tone::Bad);
        }
        match self.service {
            None => ("Checking…".into(), Tone::Unknown),
            Some(Service {
                on: true,
                running: true,
            }) => (
                "On: the service archives discs into the library while the app is closed".into(),
                Tone::Good,
            ),
            Some(Service {
                on: true,
                running: false,
            }) => (
                "Switched on, but not running now (it starts at the next login)".into(),
                Tone::Warn,
            ),
            Some(Service { on: false, .. }) if !library => (
                "Off. Choose the library folder first: the service archives into it".into(),
                Tone::Neutral,
            ),
            Some(Service { on: false, .. }) => ("Off".into(), Tone::Neutral),
        }
    }
}

fn is_secret(k: &str) -> bool {
    matches!(k, "smtp-password" | "ntfy-token" | "webhook-token")
}

fn on(v: &str) -> bool {
    v == "true" || v == "on"
}

/// A pending change on the form (as the page shows it before saving).
fn apply_alert(f: &mut Form, k: &str, v: &str) {
    match k {
        "desktop" => f.desktop = on(v),
        "ntfy.enabled" => f.ntfy = on(v),
        "ntfy.server" => f.ntfy_server = v.into(),
        "ntfy.topic" => f.ntfy_topic = v.into(),
        "webhook.enabled" => f.webhook = on(v),
        "webhook.url" => f.webhook_url = v.into(),
        "email.enabled" => f.email = on(v),
        "email.server" => f.email_server = v.into(),
        "email.port" => f.email_port = v.parse().unwrap_or(f.email_port),
        "email.security" => {
            if let Some(i) = SECURITY.iter().position(|(_, s)| *s == v) {
                f.email_security = i as u32;
            }
        }
        "email.username" => f.email_username = v.into(),
        "email.from" => f.email_from = v.into(),
        "email.to" => f.email_to = v.into(),
        _ => {}
    }
}

/// The drive-state helper as installed on this system (docs/HELPER.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperState {
    /// The helper and pkexec are both there.
    Ready,
    /// The helper is there, pkexec is not.
    NoPkexec,
    /// The helper is not installed (a build run from source).
    Missing,
}

/// Looks for the helper at `helper` and pkexec at `pkexec`.
pub fn helper_state(helper: &std::path::Path, pkexec: &std::path::Path) -> HelperState {
    if !helper.is_file() {
        HelperState::Missing
    } else if !pkexec.is_file() {
        HelperState::NoPkexec
    } else {
        HelperState::Ready
    }
}

/// The helper on this system, at the paths the transport starts it from.
pub fn installed_helper() -> HelperState {
    use drivesalvage_transport::helper::{HELPER_PATH, PKEXEC};
    helper_state(
        std::path::Path::new(HELPER_PATH),
        std::path::Path::new(PKEXEC),
    )
}

/// The Settings slot for the helper: badge, its tone and the text.
pub fn helper_slot(s: HelperState) -> (&'static str, Tone, &'static str) {
    match s {
        HelperState::Ready => (
            "INSTALLED",
            Tone::Good,
            "With drive speed and retry settings on (Opt-in), a read started by this app (not as root) uses the drive-state helper, a small separate program started through polkit: the desktop asks for an administrator password once, and only the speed and retry commands go through the helper. It puts the drive's settings back when the read ends, even if the app crashes. Nothing to switch on here.",
        ),
        HelperState::NoPkexec => (
            "NEEDS PKEXEC",
            Tone::Warn,
            "The drive-state helper is installed, but pkexec (polkit) is not, so drive speed and retry settings cannot be changed without root. Install pkexec (Debian/Ubuntu: the pkexec package). Reads work either way.",
        ),
        HelperState::Missing => (
            "NOT INSTALLED",
            Tone::Unknown,
            "The drive-state helper comes with the drivesalvage package (/usr/libexec/drivesalvage/drivesalvage-helper). Without it, drive speed and retry settings work only when the app runs as root. Reads work either way.",
        ),
    }
}

/// The language slot.
pub const LANGUAGE_SLOT: &str =
    "English. More languages can be added here later; the app follows no system language yet.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_helper_slot_follows_what_is_installed() {
        let dir = std::env::temp_dir().join(format!("ds-helper-slot-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let helper = dir.join("drivesalvage-helper");
        let pkexec = dir.join("pkexec");
        assert_eq!(helper_state(&helper, &pkexec), HelperState::Missing);
        std::fs::write(&helper, b"").unwrap();
        assert_eq!(helper_state(&helper, &pkexec), HelperState::NoPkexec);
        std::fs::write(&pkexec, b"").unwrap();
        assert_eq!(helper_state(&helper, &pkexec), HelperState::Ready);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(helper_slot(HelperState::Ready).0, "INSTALLED");
        for s in [
            HelperState::Ready,
            HelperState::NoPkexec,
            HelperState::Missing,
        ] {
            assert!(!helper_slot(s).2.contains("not part of this version"));
        }
    }

    #[test]
    fn every_key_applies_and_the_opt_ins_are_off_by_default() {
        let mut s = Settings::default();
        assert_eq!(opt_ins_on(&s), 0);
        assert!(s.drive_retries.is_none());
        for k in [
            "reduced_motion",
            "notify",
            "extract",
            "auto_eject",
            "ecc_after_backup",
            "audio_flac",
            "archive_sound",
            "archive_names",
            "preserve_subchannel",
            "preserve_timing",
            "allow_drive_state",
            "set_drive_retries",
            "allow_writing",
        ] {
            assert!(set_flag(&mut s, k, true), "{k}");
        }
        assert!(!set_flag(&mut s, "nope", true));
        assert_eq!(opt_ins_on(&s), 4);
        assert_eq!(s.drive_retries, Some(3));
        assert!(set_number(&mut s, "drive_retries", 900));
        assert_eq!(s.drive_retries, Some(255));
        assert!(set_number(&mut s, "passes", 0));
        assert_eq!(s.passes, 1);
        assert!(set_number(&mut s, "archive_minutes", 99_999));
        assert_eq!(s.archive_minutes, 24 * 60);
        assert!(set_text(&mut s, "read_speed", " 8x "));
        assert_eq!(s.read_speed, "8x");
        assert!(
            s.drive_state_errors().is_empty(),
            "{:?}",
            s.drive_state_errors()
        );
        assert!(set_text(&mut s, "read_speed", "fast"));
        assert!(!s.drive_state_errors().is_empty());
        assert!(set_choice(&mut s, "scheme", 2));
        assert_eq!(scheme_index(&s), 2);
        assert!(set_choice(&mut s, "ecc_redundancy", 2));
        assert_eq!(s.ecc_redundancy, "high");
        assert!(!set_choice(&mut s, "ecc_redundancy", 9));
        assert!(set_folder(&mut s, "archive_library", Some("/lib".into())));
        assert!(set_flag(&mut s, "set_drive_retries", false));
        assert!(s.drive_retries.is_none());
    }

    #[test]
    fn alerts_are_saved_together_and_failures_stay() {
        let mut p = Prefs::default();
        assert!(p.save_alerts().is_none());
        p.set_alerts(Ok(Form::default()));
        assert_eq!(p.alerts_blocker().unwrap(), "Nothing changed");
        p.alert_edit("ntfy.enabled", "true");
        p.alert_edit("ntfy.topic", "x");
        p.alert_edit("ntfy.topic", "my-topic");
        p.secret_edit("ntfy-token", "tk");
        assert!(p.form().ntfy);
        assert_eq!(p.form().ntfy_topic, "my-topic");
        assert_eq!(p.alert_text().1, Tone::Warn);
        let (keys, secrets) = p.save_alerts().unwrap();
        // Fields first, the switch last.
        assert_eq!(keys.last().unwrap().0, "ntfy.enabled");
        assert_eq!(keys.len(), 2);
        assert_eq!(secrets.len(), 1);
        assert!(p.save_alerts().is_none());
        p.alerts_saved(
            vec![(
                "ntfy.enabled".into(),
                "true".into(),
                "needs a server".into(),
            )],
            Ok(Form::default()),
        );
        assert_eq!(p.pending.len(), 1);
        assert!(p.secrets.is_empty());
        assert_eq!(p.alert_text().1, Tone::Bad);
        p.set_alerts(Err("bad json".into()));
        assert!(p.alerts_blocker().unwrap().contains("bad json"));
        assert!(!p.start_test());
    }

    #[test]
    fn service_lines() {
        let mut p = Prefs::default();
        assert_eq!(p.service_text(false).1, Tone::Unknown);
        p.set_service(Service::default());
        assert!(p.service_text(false).0.contains("library folder"));
        p.set_service(Service {
            on: true,
            running: true,
        });
        assert_eq!(p.service_text(true).1, Tone::Good);
    }
}
