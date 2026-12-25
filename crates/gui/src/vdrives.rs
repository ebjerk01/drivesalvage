// SPDX-License-Identifier: GPL-3.0-or-later
//! The Virtual drives page's state machine, free of any toolkit: the vdrive
//! service's drives and data views, putting an image or a recovery project
//! into a new virtual drive, changing its disc, the tray, removing it, a
//! data track's files without a drive (data mount), the service itself and
//! whether it starts at login.
//!
//! Provenance: original code over appcore's `vdrives`; the feature set
//! is that of the 1.0.0-rc2 desktop app's Virtual drives page.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use drivesalvage_appcore::vdrives::{Drive, Source, Status, Unit, View};

use crate::backup::Tone;

/// One thing the page asks the service to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VdAction {
    Mount(Source),
    DataMount(Source),
    /// Change the disc (`None`: close the tray with the same disc).
    Load(u32, Option<Source>),
    Eject(u32),
    Unmount(u32),
    DataUnmount(u32),
    DaemonStart,
    DaemonStop,
    /// Start at login (the systemd user unit).
    SetUnit(bool),
}

impl VdAction {
    pub fn title(&self) -> String {
        match self {
            VdAction::Mount(_) => "Adding a virtual drive".into(),
            VdAction::DataMount(_) => "Opening the data track's files".into(),
            VdAction::Load(n, Some(_)) => format!("Changing the disc of drive {n}"),
            VdAction::Load(n, None) => format!("Closing the tray of drive {n}"),
            VdAction::Eject(n) => format!("Ejecting drive {n}"),
            VdAction::Unmount(n) => format!("Removing drive {n}"),
            VdAction::DataUnmount(n) => format!("Removing data view {n}"),
            VdAction::DaemonStart => "Starting the service".into(),
            VdAction::DaemonStop => "Stopping the service".into(),
            VdAction::SetUnit(true) => "Starting virtual drives at login".into(),
            VdAction::SetUnit(false) => "No longer starting virtual drives at login".into(),
        }
    }
}

/// One list row: title, subtitle, meta, tone and badge.
pub type Row = (String, String, String, Tone, String);

#[derive(Debug, Clone, Default)]
pub struct Vdrives {
    pub loaded: bool,
    pub loading: bool,
    pub status: Status,
    pub unit: Unit,
    /// Why the service could not be asked.
    pub status_error: Option<String>,
    /// Selected drive and data view (indexes).
    pub drive: usize,
    pub view: usize,
    /// What to add.
    pub image: Option<PathBuf>,
    pub replay_damage: bool,
    pub replay: Option<PathBuf>,
    /// The action running now.
    pub busy: Option<VdAction>,
    /// The last action's answer.
    pub message: Option<(String, Tone)>,
}

impl Vdrives {
    /// A new answer of the service.
    pub fn set_status(&mut self, s: Result<Status, String>, unit: Unit) {
        self.loaded = true;
        self.loading = false;
        self.unit = unit;
        match s {
            Ok(s) => {
                self.status = s;
                self.status_error = None;
            }
            Err(e) => {
                self.status = Status::default();
                self.status_error = Some(e);
            }
        }
        self.drive = self.drive.min(self.status.drives.len().saturating_sub(1));
        self.view = self.view.min(self.status.views.len().saturating_sub(1));
    }

    pub fn set_image(&mut self, p: PathBuf) {
        self.image = Some(p);
    }

    pub fn is_project(&self) -> bool {
        self.image
            .as_ref()
            .is_some_and(|p| p.extension().is_some_and(|e| e == "dsr"))
    }

    pub fn set_replay_damage(&mut self, v: bool) {
        self.replay_damage = v;
    }

    pub fn set_replay(&mut self, p: Option<PathBuf>) {
        self.replay = p;
        if self.replay.is_some() {
            self.replay_damage = true;
        }
    }

    /// The source to add (replay is off unless switched on).
    pub fn source(&self) -> Option<Source> {
        Some(Source::for_app(
            self.image.clone()?,
            self.replay_damage,
            self.replay.clone(),
        ))
    }

    pub fn add_blocker(&self) -> Option<&'static str> {
        if self.busy.is_some() {
            Some("Wait for the service to answer")
        } else if self.image.is_none() {
            Some("Choose an image or a backup's disc.dsr project")
        } else if self.replay_damage && self.replay.is_none() && !self.is_project() {
            Some("Choose the map or sample store whose damage the drive replays")
        } else {
            None
        }
    }

    pub fn selected_drive(&self) -> Option<&Drive> {
        self.status.drives.get(self.drive)
    }

    pub fn selected_view(&self) -> Option<&View> {
        self.status.views.get(self.view)
    }

    /// Start `a` unless something runs; returns it to run.
    pub fn begin(&mut self, a: VdAction) -> Option<VdAction> {
        if self.busy.is_some() {
            return None;
        }
        self.busy = Some(a.clone());
        self.message = None;
        Some(a)
    }

    /// Mount the chosen image into a new drive (or Open files: `data`).
    pub fn add(&mut self, data: bool) -> Option<VdAction> {
        if self.add_blocker().is_some() {
            return None;
        }
        let s = self.source()?;
        self.begin(if data {
            VdAction::DataMount(s)
        } else {
            VdAction::Mount(s)
        })
    }

    /// The selected drive's tray: eject, or close it when open.
    pub fn tray(&mut self) -> Option<VdAction> {
        let d = self.selected_drive()?;
        if d.error.is_some() {
            return None;
        }
        let a = if d.tray_open {
            VdAction::Load(d.number, None)
        } else {
            VdAction::Eject(d.number)
        };
        self.begin(a)
    }

    /// Put `image` into the selected drive.
    pub fn change(&mut self, image: PathBuf) -> Option<VdAction> {
        let d = self.selected_drive()?;
        if d.error.is_some() {
            return None;
        }
        let n = d.number;
        self.begin(VdAction::Load(n, Some(Source::for_app(image, false, None))))
    }

    pub fn remove_drive(&mut self) -> Option<VdAction> {
        let n = self.selected_drive()?.number;
        self.begin(VdAction::Unmount(n))
    }

    pub fn remove_view(&mut self) -> Option<VdAction> {
        let id = self.selected_view()?.id;
        self.begin(VdAction::DataUnmount(id))
    }

    /// Start or stop the service.
    pub fn daemon(&mut self) -> Option<VdAction> {
        self.begin(if self.status.daemon {
            VdAction::DaemonStop
        } else {
            VdAction::DaemonStart
        })
    }

    pub fn set_login(&mut self, on: bool) -> Option<VdAction> {
        if !self.unit.installed || self.unit.enabled == on {
            return None;
        }
        self.begin(VdAction::SetUnit(on))
    }

    /// The service answered.
    pub fn done(&mut self, r: Result<String, String>) {
        self.busy = None;
        self.message = Some(match r {
            Ok(m) => (m, Tone::Good),
            Err(e) => (e, Tone::Bad),
        });
    }

    pub fn headline(&self) -> (String, Tone) {
        if let Some(a) = &self.busy {
            return (format!("{}…", a.title()), Tone::Accent);
        }
        if let Some((m, t)) = &self.message {
            return (m.clone(), *t);
        }
        if let Some(e) = &self.status_error {
            return (e.clone(), Tone::Bad);
        }
        if !self.loaded {
            return ("Asking the vdrive service…".into(), Tone::Neutral);
        }
        let n = self.status.drives.len();
        let v = self.status.views.len();
        let broken = self
            .status
            .drives
            .iter()
            .filter(|d| d.error.is_some())
            .count();
        if broken > 0 {
            return (
                format!(
                    "{broken} of {n} virtual drive{} not running: its image could not be opened",
                    if n == 1 { " is" } else { "s are" }
                ),
                Tone::Warn,
            );
        }
        (
            match (n, v) {
                (0, 0) => "No virtual drives. Choose an image or a backup below and add a drive: every program then sees it as a real optical drive.".into(),
                _ => format!(
                    "{n} virtual drive{}, {v} data view{}",
                    if n == 1 { "" } else { "s" },
                    if v == 1 { "" } else { "s" }
                ),
            },
            Tone::Neutral,
        )
    }

    /// The page's state: the service's status that cannot be read (the
    /// module or the access missing) or a drive with an error is Blocked;
    /// a failed action is Failed; the service running is Ready (drives can
    /// be added); stopped, it needs starting.
    pub fn status(&self) -> crate::status::Status {
        use crate::status::Status;
        if self.busy.is_some() {
            Status::Working
        } else if self.status_error.is_some() {
            Status::Blocked
        } else if self.message.as_ref().is_some_and(|m| m.1 == Tone::Bad) {
            Status::Failed
        } else if self.status.drives.iter().any(|d| d.error.is_some()) {
            Status::Blocked
        } else {
            Status::idle(false, self.status.daemon)
        }
    }

    pub fn word(&self) -> (&'static str, Tone) {
        self.status().pair()
    }

    /// One drive's row: title, subtitle, meta, tone, badge.
    pub fn drive_row(&self, i: usize) -> Option<Row> {
        let d = self.status.drives.get(i)?;
        let title = match &d.block {
            Some(b) => format!("Drive {} · {b}", d.number),
            None => format!("Drive {}", d.number),
        };
        // The meta column stays empty: long text there squeezes the title
        // in a narrow window; the sub line shortens itself.
        let mut sub = vec![file_name(&d.image)];
        if let Some(r) = &d.replay {
            sub.push(format!("replaying {}", file_name(r)));
        }
        match &d.error {
            Some(e) => sub.push(e.clone()),
            None if !d.state.is_empty() => sub.push(d.state.clone()),
            None => {}
        }
        let (tone, badge) = if d.error.is_some() {
            (Tone::Bad, "ERROR")
        } else if d.tray_open {
            (Tone::Unknown, "OPEN")
        } else if d.ready && d.locked {
            (Tone::Accent, "IN USE")
        } else if d.ready {
            (Tone::Good, "READY")
        } else {
            (Tone::Unknown, "EMPTY")
        };
        Some((title, sub.join(" · "), String::new(), tone, badge.into()))
    }

    /// One data view's row.
    pub fn view_row(&self, i: usize) -> Option<Row> {
        let v = self.status.views.get(i)?;
        let mut title = vec![file_name(&v.image)];
        if !v.track.is_empty() {
            title.push(v.track.clone());
        }
        let mut meta = Vec::new();
        for (dev, at) in &v.attached {
            meta.push(if at.is_empty() {
                format!("{dev} (not mounted)")
            } else {
                format!("mounted at {}", at.join(", "))
            });
        }
        if v.attached.is_empty() {
            meta.push("file only (not attached)".into());
        }
        if let Some(e) = &v.error {
            meta.push(e.clone());
        }
        let (tone, badge) = match (&v.error, v.attached.iter().any(|a| !a.1.is_empty())) {
            (Some(_), _) => (Tone::Bad, "ERROR"),
            (None, true) => (Tone::Good, "MOUNTED"),
            (None, false) => (Tone::Unknown, "FILE"),
        };
        Some((
            title.join(" · "),
            meta.join(" · "),
            String::new(),
            tone,
            badge.into(),
        ))
    }

    /// Where the selected view's files are mounted, if anywhere.
    pub fn view_folder(&self) -> Option<PathBuf> {
        self.selected_view()?
            .attached
            .iter()
            .flat_map(|a| a.1.first())
            .next()
            .map(PathBuf::from)
    }

    pub fn daemon_text(&self) -> &'static str {
        if self.status.daemon {
            "Running: it keeps your drives and brings them back at its next start"
        } else {
            "Not running: it starts by itself when you add a drive"
        }
    }

    pub fn login_text(&self) -> &'static str {
        if self.unit.installed {
            "Brings back your virtual drives when you log in (the systemd user service drivesalvage-vdrive.service)"
        } else {
            "Not available: the service file is not installed (packages put drivesalvage-vdrive.service in /usr/lib/systemd/user/)"
        }
    }

    pub fn replay_text(&self) -> String {
        match (&self.replay, self.is_project()) {
            (Some(p), _) => p.display().to_string(),
            (None, true) => "The project's own map (its unreadable sectors)".into(),
            (None, false) => "Choose a map or sample store".into(),
        }
    }
}

fn file_name(p: &str) -> String {
    Path::new(p)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| p.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drive(n: u32, ready: bool, error: Option<&str>) -> Drive {
        Drive {
            number: n,
            block: Some(format!("/dev/sr{n}")),
            image: "/img/a.iso".into(),
            state: "DVD-ROM ready, 1065 sectors".into(),
            ready,
            error: error.map(str::to_owned),
            ..Drive::default()
        }
    }

    #[test]
    fn add_with_replay_off_by_default() {
        let mut v = Vdrives::default();
        assert!(v.add(false).is_none());
        v.set_image("/b/job/disc.dsr".into());
        let a = v.add(false).unwrap();
        match a {
            VdAction::Mount(s) => assert!(s.no_replay, "a project replays only when asked"),
            a => panic!("{a:?}"),
        }
        // One action at a time.
        assert!(v.add(true).is_none());
        v.done(Ok("Drive 1 is /dev/sr4".into()));
        assert_eq!(v.headline(), ("Drive 1 is /dev/sr4".into(), Tone::Good));
        v.set_image("/img/a.iso".into());
        v.set_replay_damage(true);
        assert!(v.add_blocker().unwrap().contains("map"));
        v.set_replay(Some("/img/a.map".into()));
        match v.add(true).unwrap() {
            VdAction::DataMount(s) => assert_eq!(s.replay, Some("/img/a.map".into())),
            a => panic!("{a:?}"),
        }
    }

    #[test]
    fn drive_actions_and_rows() {
        let mut v = Vdrives::default();
        v.set_status(
            Ok(Status {
                daemon: true,
                drives: vec![drive(0, true, None), drive(1, false, Some("gone"))],
                views: Vec::new(),
            }),
            Unit {
                installed: true,
                enabled: false,
                active: false,
            },
        );
        assert_eq!(v.word().0, "BLOCKED");
        assert!(v.headline().0.contains("1 of 2"));
        assert_eq!(v.drive_row(0).unwrap().4, "READY");
        assert_eq!(v.drive_row(1).unwrap().4, "ERROR");
        assert_eq!(v.tray(), Some(VdAction::Eject(0)));
        v.done(Err("no permission".into()));
        assert_eq!(v.word().0, "FAILED");
        v.drive = 1;
        assert!(v.tray().is_none(), "a drive that is not running");
        assert_eq!(v.remove_drive(), Some(VdAction::Unmount(1)));
        v.done(Ok("Drive 1 removed".into()));
        assert!(v.set_login(false).is_none());
        assert_eq!(v.set_login(true), Some(VdAction::SetUnit(true)));
        v.done(Ok(String::new()));
        assert_eq!(v.daemon(), Some(VdAction::DaemonStop));
        v.done(Ok(String::new()));
        v.set_status(Err("vhba is missing".into()), Unit::default());
        assert!(v.status.drives.is_empty());
        assert!(v.selected_drive().is_none());
        assert!(v.remove_drive().is_none());
        assert!(v.login_text().starts_with("Not available"));
    }
}
