// SPDX-License-Identifier: GPL-3.0-or-later
//! A running system virtual drive: a thread that owns the `vdrive` engine (a
//! read-only drive holding an image, or a writable recorder holding a blank
//! disc) and one vhba target, and serves the kernel's commands until stopped. The
//! operator's eject button, tray and disc changes reach the engine between
//! commands, so the kernel learns of them the way it does on a real drive
//! (unit attention, media events).
//!
//! Provenance: original code.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use drivesalvage_vdrive::recorder::{save, Disc};
use drivesalvage_vdrive::{BlankMedia, RecorderConfig, VirtualDrive, VirtualRecorder};

use crate::bridge::{Bridge, ScsiTarget, Stats, StatsSnapshot};
use crate::medium::{self, DriveSpec};
use crate::proto::{Data, Outcome};
use crate::sys::{Control, ScsiAddress};
use crate::sysfs::{self, Nodes};

/// How long [`RunningDrive::start`] waits for the kernel to make the nodes.
pub const NODE_TIMEOUT: Duration = Duration::from_secs(15);
/// How long [`RunningDrive::eject`] keeps pressing the button while the host
/// prevents removal.
pub const EJECT_WAIT: Duration = Duration::from_secs(5);

type Reply = Sender<Result<String, String>>;

enum Command {
    Eject(Reply),
    Close(Reply),
    Insert(Box<DriveSpec>, Reply),
}

/// What the drive looks like now.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveState {
    pub tray_open: bool,
    /// The host prevents medium removal (PREVENT ALLOW MEDIUM REMOVAL).
    pub locked: bool,
    /// A medium is loaded and the tray closed.
    pub ready: bool,
    /// The medium's image, if one is in the drive (loaded or on the open tray).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub medium: Option<String>,
    /// `cd-rom`, `dvd-rom`, ...
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capacity: Option<i64>,
    /// Replay summary; absent when replay is off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replay: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Why the bridge stopped on its own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A drive as `vdrive list` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveInfo {
    /// The daemon's drive number (`--drive N`).
    pub drive: u32,
    pub spec: DriveSpec,
    /// SCSI address `H:C:I:L`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    #[serde(flatten)]
    pub nodes: Nodes,
    #[serde(flatten)]
    pub state: DriveState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stats: Option<StatsSnapshot>,
}

/// A drive whose bridge thread is running.
pub struct RunningDrive {
    pub slot: u32,
    pub spec: DriveSpec,
    pub address: ScsiAddress,
    pub nodes: Nodes,
    tx: Sender<Command>,
    state: Arc<Mutex<DriveState>>,
    stats: Arc<Stats>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for RunningDrive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RunningDrive({} at {})", self.slot, self.address)
    }
}

fn ask(tx: &Sender<Command>, make: impl FnOnce(Reply) -> Command) -> Result<String, String> {
    let (rtx, rrx) = mpsc::channel();
    tx.send(make(rtx))
        .map_err(|_| "the drive has stopped".to_string())?;
    rrx.recv_timeout(Duration::from_secs(600))
        .map_err(|_| "the drive did not answer".to_string())?
}

impl RunningDrive {
    /// Opens the medium, creates the vhba target and waits for its nodes.
    /// The medium is opened first, so a bad image creates no device.
    pub fn start(slot: u32, spec: DriveSpec, control: &Path) -> Result<RunningDrive, String> {
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(ScsiAddress, Arc<Stats>), String>>();
        let (tx, rx) = mpsc::channel::<Command>();
        let state = Arc::new(Mutex::new(DriveState::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let spec = spec.clone();
            let control = control.to_path_buf();
            let state = state.clone();
            let stop = stop.clone();
            std::thread::Builder::new()
                .name(format!("vdrive-{slot}"))
                .spawn(move || serve(slot, spec, &control, ready_tx, rx, state, &stop))
                .map_err(|e| format!("cannot start a thread: {e}"))?
        };
        let (address, stats) = match ready_rx.recv() {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                let _ = thread.join();
                return Err(e);
            }
            Err(_) => {
                let _ = thread.join();
                return Err("the drive thread ended before it was ready".into());
            }
        };
        let nodes = sysfs::wait_nodes(&address.to_string(), NODE_TIMEOUT);
        let mut d = RunningDrive {
            slot,
            spec,
            address,
            nodes,
            tx,
            state,
            stats,
            stop,
            thread: Some(thread),
        };
        if d.nodes.block.is_none() {
            let err = format!(
                "the kernel made no block device for {} within {} s (is the sr_mod module \
                 available?)",
                d.address,
                NODE_TIMEOUT.as_secs()
            );
            d.shutdown();
            return Err(err);
        }
        Ok(d)
    }

    /// Presses the eject button. While the host prevents removal (a program
    /// has the device open, e.g. udev probing it or a mount), the drive sends
    /// it an eject request, as a real drive does; the button is pressed again
    /// for up to `EJECT_WAIT` until the host lets go or opens the tray itself.
    pub fn eject(&self) -> Result<String, String> {
        let end = std::time::Instant::now() + EJECT_WAIT;
        loop {
            match ask(&self.tx, Command::Eject) {
                Ok(m) => return Ok(m),
                Err(e) => {
                    std::thread::sleep(Duration::from_millis(500));
                    if self.state.lock().is_ok_and(|s| s.tray_open) {
                        return Ok("tray opened by the host after the eject request".into());
                    }
                    if std::time::Instant::now() >= end || !self.is_running() {
                        return Err(e);
                    }
                }
            }
        }
    }

    /// Pushes the tray in.
    pub fn close(&self) -> Result<String, String> {
        ask(&self.tx, Command::Close)
    }

    /// Changes the disc: the new medium goes in and the tray closes.
    pub fn insert(&mut self, spec: DriveSpec) -> Result<String, String> {
        medium::prepare(&spec)?;
        let r = ask(&self.tx, |r| Command::Insert(Box::new(spec.clone()), r))?;
        self.spec = spec;
        Ok(r)
    }

    pub fn info(&self) -> DriveInfo {
        let mut nodes = sysfs::nodes(&self.address.to_string());
        if nodes.block.is_none() {
            nodes = self.nodes.clone();
        }
        DriveInfo {
            drive: self.slot,
            spec: self.spec.clone(),
            address: Some(self.address.to_string()),
            nodes,
            state: self.state.lock().map(|s| s.clone()).unwrap_or_default(),
            stats: Some(self.stats.snapshot()),
        }
    }

    /// Where the drive's block node is mounted.
    pub fn mount_points(&self) -> Vec<PathBuf> {
        self.nodes
            .block
            .as_deref()
            .map(sysfs::mount_points)
            .unwrap_or_default()
    }

    /// Whether the bridge thread is still serving.
    pub fn is_running(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// Stops the bridge and removes the device; waits until the kernel has
    /// removed it (at most 10 s).
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        sysfs::wait_gone(&self.address.to_string(), Duration::from_secs(10));
    }
}

impl Drop for RunningDrive {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.shutdown();
        }
    }
}

/// What a drive serves: an image (read-only) or a writable recorder.
enum Target {
    Image {
        drive: Box<VirtualDrive>,
        replay: Option<String>,
        notes: Vec<String>,
    },
    Recorder(Box<Recorder>),
}

/// A recorder and where its disc is saved.
struct Recorder {
    rec: VirtualRecorder,
    save: Option<PathBuf>,
    /// `Stats::changes` at the last save (or at insertion).
    saved_at: u64,
    notes: Vec<String>,
    /// The last save's outcome.
    saved: Option<String>,
}

impl Recorder {
    fn new(spec: &DriveSpec, slot: u32, media: BlankMedia) -> Recorder {
        let cfg = RecorderConfig {
            serial: spec.config(slot).serial,
            ..RecorderConfig::default()
        };
        let mut r = Recorder {
            rec: VirtualRecorder::new(cfg, Some(Disc::blank(media, None))),
            save: None,
            saved_at: 0,
            notes: Vec::new(),
            saved: None,
        };
        r.set_save(spec.save.clone(), media);
        r
    }

    fn set_save(&mut self, save: Option<PathBuf>, media: BlankMedia) {
        self.notes = vec![format!(
            "writable recorder ({} VIRTUAL RECORDER) with a blank {}",
            String::from_utf8_lossy(drivesalvage_vdrive::recorder::VENDOR).trim_end(),
            media.name()
        )];
        self.notes.push(match &save {
            Some(b) => format!(
                "the disc is saved to {}.json/.iso/.cue/.bin when the tray opens, the disc is \
                 changed or the drive stops",
                b.display()
            ),
            None => "no --save: the burned disc is lost when the drive stops".into(),
        });
        self.save = save;
    }

    /// Saves the disc if it changed since the last save.
    fn save_if_changed(&mut self) {
        let changes = self.rec.stats().changes;
        if changes == self.saved_at {
            return;
        }
        let (Some(base), Some(disc)) = (&self.save, self.rec.disc()) else {
            return;
        };
        self.saved = Some(match save::save(disc, base) {
            Ok(s) => {
                let mut m = format!(
                    "saved: {}",
                    s.files
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                for n in s.notes {
                    m.push_str(&format!(" (note: {n})"));
                }
                m
            }
            Err(e) => format!("saving the disc failed: {e}"),
        });
        if let Some(m) = &self.saved {
            eprintln!("vdrive: {m}");
        }
        self.saved_at = changes;
    }
}

impl ScsiTarget for Target {
    fn execute(&mut self, lun: u32, cdb: &[u8], data: &Data, data_in: &mut [u8]) -> Outcome {
        match self {
            Target::Image { drive, .. } => drive.execute(lun, cdb, data, data_in),
            Target::Recorder(r) => r.rec.execute(lun, cdb, data, data_in),
        }
    }
}

impl Target {
    fn open(slot: u32, spec: &DriveSpec) -> Result<Target, String> {
        if let Some(media) = spec.recorder_media()? {
            return Ok(Target::Recorder(Box::new(Recorder::new(spec, slot, media))));
        }
        let l = medium::open(spec)?;
        Ok(Target::Image {
            drive: Box::new(VirtualDrive::with_medium(spec.config(slot), l.medium)),
            replay: l.replay,
            notes: l.notes,
        })
    }

    fn snapshot(&self) -> DriveState {
        match self {
            Target::Image {
                drive: d,
                replay,
                notes,
            } => {
                let m = d.medium();
                DriveState {
                    tray_open: d.is_tray_open(),
                    locked: d.is_locked(),
                    ready: d.is_ready(),
                    medium: m.map(|m| m.label().to_string()),
                    media: m.map(|m| m.kind().name().to_string()),
                    capacity: m.map(|m| m.capacity()),
                    replay: replay.clone(),
                    notes: notes.clone(),
                    error: None,
                }
            }
            Target::Recorder(r) => {
                let disc = r.rec.disc();
                let mut notes = r.notes.clone();
                notes.extend(r.saved.clone());
                DriveState {
                    tray_open: r.rec.is_tray_open(),
                    locked: r.rec.is_locked(),
                    ready: !r.rec.is_tray_open() && disc.is_some(),
                    medium: disc.map(|d| {
                        let tracks = d.tracks.iter().filter(|t| t.end() > t.start).count();
                        format!(
                            "{} ({}{} track{}, {} blocks written)",
                            d.media.name(),
                            if d.finalized {
                                "finalized, "
                            } else if d.is_blank() {
                                "blank, "
                            } else {
                                ""
                            },
                            tracks,
                            if tracks == 1 { "" } else { "s" },
                            d.sectors.len()
                        )
                    }),
                    media: disc.map(|d| d.media.name().to_string()),
                    capacity: disc.map(|d| d.capacity as i64),
                    replay: None,
                    notes,
                    error: None,
                }
            }
        }
    }

    /// The eject button.
    fn eject(&mut self) -> bool {
        match self {
            Target::Image { drive, .. } => drive.request_eject(),
            Target::Recorder(r) => {
                let opened = r.rec.request_eject();
                if opened {
                    r.save_if_changed();
                }
                opened
            }
        }
    }

    fn is_tray_open(&self) -> bool {
        match self {
            Target::Image { drive, .. } => drive.is_tray_open(),
            Target::Recorder(r) => r.rec.is_tray_open(),
        }
    }

    fn close_tray(&mut self) {
        match self {
            Target::Image { drive, .. } => drive.close_tray(),
            Target::Recorder(r) => r.rec.close_tray(),
        }
    }

    fn is_locked(&self) -> bool {
        match self {
            Target::Image { drive, .. } => drive.is_locked(),
            Target::Recorder(r) => r.rec.is_locked(),
        }
    }

    /// Changes the disc to `new`'s.
    fn insert(&mut self, new: &DriveSpec) -> Result<String, String> {
        if self.is_locked() {
            return Err(
                "the host prevents medium removal (a program holds the disc); unmount it first"
                    .into(),
            );
        }
        match self {
            Target::Image {
                drive,
                replay,
                notes,
            } => {
                if new.recorder.is_some() {
                    return Err(
                        "this drive serves images; a recorder needs its own `vdrive \
                                mount --recorder MEDIA`"
                            .into(),
                    );
                }
                let l = medium::open(new)?;
                drive.take_medium();
                drive.insert(l.medium);
                *replay = l.replay;
                *notes = l.notes;
                Ok("disc changed".into())
            }
            Target::Recorder(r) => {
                let Some(media) = new.recorder_media()? else {
                    return Err(
                        "this drive is a recorder; it takes blank discs (`vdrive load N \
                                --recorder MEDIA [--save BASE]`)"
                            .into(),
                    );
                };
                r.save_if_changed();
                r.rec.take();
                r.rec.insert(Disc::blank(media, None));
                r.saved_at = r.rec.stats().changes;
                r.saved = None;
                r.set_save(new.save.clone(), media);
                Ok(format!("a blank {} is in the drive", media.name()))
            }
        }
    }

    /// Saves a recorder's disc after the host opened the tray, or at the end.
    fn save_due(&mut self, stopping: bool) {
        if let Target::Recorder(r) = self {
            if stopping || r.rec.is_tray_open() {
                r.save_if_changed();
            }
        }
    }
}

fn serve(
    slot: u32,
    spec: DriveSpec,
    control: &Path,
    ready: Sender<Result<(ScsiAddress, Arc<Stats>), String>>,
    rx: Receiver<Command>,
    state: Arc<Mutex<DriveState>>,
    stop: &AtomicBool,
) {
    let mut target = match Target::open(slot, &spec) {
        Ok(t) => t,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let ctl = match Control::open(control) {
        Ok(c) => c,
        Err(e) => {
            let _ = ready.send(Err(control_error(control, &e)));
            return;
        }
    };
    let mut bridge = Bridge::new(ctl);
    if let Ok(mut s) = state.lock() {
        *s = target.snapshot();
    }
    if ready.send(Ok((bridge.address(), bridge.stats()))).is_err() {
        return;
    }
    let r = bridge.run(&mut target, stop, Duration::from_millis(100), |d| {
        loop {
            match rx.try_recv() {
                Ok(Command::Eject(r)) => {
                    let _ = r.send(if d.eject() {
                        Ok("tray opened".into())
                    } else {
                        Err(
                            "the host prevents medium removal (a program holds the disc, for \
                             example a mount); an eject request was sent to it"
                                .into(),
                        )
                    });
                }
                Ok(Command::Close(r)) => {
                    let was_open = d.is_tray_open();
                    d.close_tray();
                    let _ = r.send(Ok(if was_open {
                        "tray closed".into()
                    } else {
                        "the tray was already closed".into()
                    }));
                }
                Ok(Command::Insert(new, r)) => {
                    let _ = r.send(d.insert(&new));
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return false,
            }
        }
        d.save_due(false);
        if let Ok(mut s) = state.lock() {
            let err = s.error.take();
            *s = d.snapshot();
            s.error = err;
        }
        true
    });
    target.save_due(true);
    if let Ok(mut s) = state.lock() {
        let err = s.error.take();
        *s = target.snapshot();
        s.error = err;
    }
    if let Err(e) = r {
        if let Ok(mut s) = state.lock() {
            s.error = Some(format!("vhba bridge stopped: {e}"));
        }
    }
}

/// An actionable message for a failed open of the control device.
pub fn control_error(path: &Path, e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::NotFound => format!(
            "{} does not exist: the vhba kernel module is not loaded (install vhba-dkms, then \
             `sudo modprobe vhba`)",
            path.display()
        ),
        std::io::ErrorKind::PermissionDenied => format!(
            "no permission to open {}: add yourself to the group that owns it (often `cdrom`; \
             some distributions use a udev ACL), or ask your administrator",
            path.display()
        ),
        _ => format!("cannot open {}: {e}", path.display()),
    }
}
