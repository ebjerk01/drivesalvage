// SPDX-License-Identifier: GPL-3.0-or-later
//! What an alert is about, and where alerts can go.
//!
//! Provenance: original code. The event list follows the drivesalvage
//! archiving plan (docs/ALERTS.md).

use serde::{Deserialize, Serialize};

/// Something that can raise an alert.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Event {
    /// A disc is failing or changed since it was archived: replace it or
    /// look at it.
    DiscAttention,
    /// A disc was archived with every sector read.
    DiscArchived,
    /// A disc was archived, but parts could not be read.
    DiscArchivedWithErrors,
    /// A copy-protected disc was set aside instead of archived.
    ProtectedRefused,
    /// Every drive is waiting for a disc.
    DrivesIdle,
    /// A batch ended.
    BatchCompleted,
    /// The library's disk is nearly full.
    StorageLow,
    /// A disc loader is jammed, or its input is empty.
    LoaderProblem,
    /// A test from the settings or `alert test`.
    Test,
    /// A file backup job failed or could not read every file
    /// (`backup job run --alert`).
    BackupFailed,
    /// A scheduled file backup job has not succeeded for too long.
    BackupMissed,
}

impl Event {
    pub const ALL: [Event; 11] = [
        Event::DiscAttention,
        Event::DiscArchived,
        Event::DiscArchivedWithErrors,
        Event::ProtectedRefused,
        Event::DrivesIdle,
        Event::BatchCompleted,
        Event::StorageLow,
        Event::LoaderProblem,
        Event::Test,
        Event::BackupFailed,
        Event::BackupMissed,
    ];

    /// The kebab-case name used in settings, JSON and on the command line.
    pub fn name(self) -> &'static str {
        match self {
            Event::DiscAttention => "disc-attention",
            Event::DiscArchived => "disc-archived",
            Event::DiscArchivedWithErrors => "disc-archived-with-errors",
            Event::ProtectedRefused => "protected-refused",
            Event::DrivesIdle => "drives-idle",
            Event::BatchCompleted => "batch-completed",
            Event::StorageLow => "storage-low",
            Event::LoaderProblem => "loader-problem",
            Event::Test => "test",
            Event::BackupFailed => "backup-failed",
            Event::BackupMissed => "backup-missed",
        }
    }

    pub fn parse(s: &str) -> Option<Event> {
        Event::ALL.into_iter().find(|e| e.name() == s)
    }

    /// In plain words, for the settings.
    pub fn describe(self) -> &'static str {
        match self {
            Event::DiscAttention => "A disc needs replacing or attention",
            Event::DiscArchived => "A disc was archived",
            Event::DiscArchivedWithErrors => "A disc was archived with unreadable parts",
            Event::ProtectedRefused => "A copy-protected disc was set aside",
            Event::DrivesIdle => "All drives are waiting for a disc",
            Event::BatchCompleted => "A batch is finished",
            Event::StorageLow => "The library's disk is nearly full",
            Event::LoaderProblem => "The disc loader is jammed or empty",
            Event::Test => "Test alert",
            Event::BackupFailed => "A file backup failed or is incomplete",
            Event::BackupMissed => "A scheduled file backup is overdue",
        }
    }

    /// Whether it is on when the settings do not say (every event but the
    /// routine "disc archived", which a big batch would repeat hundreds of
    /// times).
    pub fn default_on(self) -> bool {
        self != Event::DiscArchived
    }

    /// Freedesktop urgency: 0 low, 1 normal, 2 critical.
    pub fn urgency(self) -> u8 {
        match self {
            Event::DiscArchived | Event::Test => 0,
            Event::DiscAttention
            | Event::StorageLow
            | Event::LoaderProblem
            | Event::BackupFailed => 2,
            _ => 1,
        }
    }

    /// ntfy priority 1-5.
    pub fn ntfy_priority(self) -> u8 {
        match self.urgency() {
            0 => 2,
            1 => 3,
            _ => 4,
        }
    }
}

/// Where an alert can go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Sink {
    Desktop,
    Ntfy,
    Webhook,
    Email,
}

impl Sink {
    pub const ALL: [Sink; 4] = [Sink::Desktop, Sink::Ntfy, Sink::Webhook, Sink::Email];

    pub fn name(self) -> &'static str {
        match self {
            Sink::Desktop => "desktop",
            Sink::Ntfy => "ntfy",
            Sink::Webhook => "webhook",
            Sink::Email => "email",
        }
    }

    pub fn parse(s: &str) -> Option<Sink> {
        match s {
            "e-mail" | "mail" | "smtp" => Some(Sink::Email),
            _ => Sink::ALL.into_iter().find(|k| k.name() == s),
        }
    }
}

/// One alert.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alert {
    pub event: Event,
    /// One line.
    pub title: String,
    /// A few lines in plain words.
    pub message: String,
    /// The disc's catalogue id, when it is about one disc.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc: Option<String>,
    /// The library folder, when it is about a library.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library: Option<String>,
    /// The drive, when it is about one drive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive: Option<String>,
    /// When (RFC 3339, UTC).
    pub time: String,
}

impl Alert {
    pub fn new(event: Event, title: impl Into<String>, message: impl Into<String>) -> Alert {
        Alert {
            event,
            title: title.into(),
            message: message.into(),
            disc: None,
            library: None,
            drive: None,
            time: crate::clock::rfc3339(crate::clock::now_secs()),
        }
    }

    pub fn disc(mut self, id: impl Into<String>) -> Alert {
        self.disc = Some(id.into());
        self
    }

    pub fn library(mut self, path: impl Into<String>) -> Alert {
        self.library = Some(path.into());
        self
    }

    pub fn drive(mut self, path: impl Into<String>) -> Alert {
        self.drive = Some(path.into());
        self
    }

    /// The test alert.
    pub fn test() -> Alert {
        Alert::new(
            Event::Test,
            "drivesalvage test alert",
            "Alerts work. You will get a message like this when a disc needs you.",
        )
    }

    /// The JSON document a webhook receives.
    pub fn to_json(&self) -> serde_json::Value {
        let mut v = serde_json::to_value(self).unwrap_or_default();
        v["tool"] = "drivesalvage".into();
        v["version"] = env!("CARGO_PKG_VERSION").into();
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        for e in Event::ALL {
            assert_eq!(Event::parse(e.name()), Some(e));
            assert_eq!(serde_json::to_value(e).unwrap(), e.name());
        }
        for s in Sink::ALL {
            assert_eq!(Sink::parse(s.name()), Some(s));
        }
        assert_eq!(Sink::parse("e-mail"), Some(Sink::Email));
        let a = Alert::test().disc("abc");
        let v = a.to_json();
        assert_eq!(v["event"], "test");
        assert_eq!(v["tool"], "drivesalvage");
        assert_eq!(v["disc"], "abc");
        assert!(v.get("library").is_none());
    }
}
