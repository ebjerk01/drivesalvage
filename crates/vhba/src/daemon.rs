// SPDX-License-Identifier: GPL-3.0-or-later
//! The user-level virtual drive daemon: several drives and data views in one
//! process, controlled over a Unix socket in `$XDG_RUNTIME_DIR`, with the list
//! kept in `$XDG_STATE_HOME` so the drives come back at the next start (at
//! login, with the systemd user unit).
//!
//! Protocol: one JSON request per line, one JSON response per line, one client
//! at a time. A request is an object with `op` (see [`Request`]); a response is
//! `{"ok": true, "result": ...}` or `{"ok": false, "error": "..."}`. The socket
//! is created mode 0600 inside a 0700 directory; only the owner can connect.
//!
//! Provenance: original code; unix(7) sockets, XDG Base Directory
//! Specification 0.8.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::datamount::{DataSpec, DataView};
use crate::drive::{DriveInfo, DriveState, RunningDrive};
use crate::medium::DriveSpec;
use crate::paths;

/// The most drives one daemon holds (vhba allows 240 targets in all).
pub const MAX_DRIVES: u32 = 32;
/// The most data views.
pub const MAX_VIEWS: u32 = 32;
/// The longest request line accepted.
const MAX_LINE: u64 = 1 << 20;

/// A control request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum Request {
    Ping,
    /// Adds a drive (`drive` picks the number; the lowest free one otherwise).
    Mount {
        spec: DriveSpec,
        #[serde(default)]
        drive: Option<u32>,
    },
    /// Removes a drive, or all with `drive: null`. Refused while a drive's
    /// disc is mounted, unless `force`.
    Unmount {
        #[serde(default)]
        drive: Option<u32>,
        #[serde(default)]
        force: bool,
    },
    List,
    /// Presses the eject button. Refused while the drive's disc is mounted,
    /// unless `force`.
    Eject {
        drive: u32,
        #[serde(default)]
        force: bool,
    },
    /// Closes the tray, or changes the disc to `spec`.
    Load {
        drive: u32,
        #[serde(default)]
        spec: Option<DriveSpec>,
    },
    /// Adds a data view.
    DataAdd {
        spec: DataSpec,
    },
    /// Removes a data view (`id`), or all.
    DataRemove {
        #[serde(default)]
        id: Option<u32>,
    },
    /// Stops the daemon; the drives come back at its next start.
    Shutdown,
}

/// What the daemon keeps across restarts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub drives: BTreeMap<u32, DriveSpec>,
    #[serde(default)]
    pub data: BTreeMap<u32, DataSpec>,
}

impl State {
    /// Reads the state file; a missing file is an empty state, a damaged one
    /// is set aside (renamed `.bad`) and reported.
    pub fn load(path: &Path) -> (State, Option<String>) {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (State::default(), None),
            Err(e) => {
                return (
                    State::default(),
                    Some(format!("cannot read {}: {e}", path.display())),
                )
            }
        };
        match serde_json::from_str(&text) {
            Ok(s) => (s, None),
            Err(e) => {
                let bad = path.with_extension("json.bad");
                let _ = std::fs::rename(path, &bad);
                (
                    State::default(),
                    Some(format!(
                        "{} is damaged ({e}); moved to {}",
                        path.display(),
                        bad.display()
                    )),
                )
            }
        }
    }

    /// Writes the state atomically (temporary file, fsync, rename).
    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        let write = || -> std::io::Result<()> {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(text.as_bytes())?;
            f.write_all(b"\n")?;
            f.sync_all()?;
            std::fs::rename(&tmp, path)
        };
        write().map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("cannot write {}: {e}", path.display())
        })
    }
}

/// A drive the daemon was asked to keep but could not start.
struct Failed {
    spec: DriveSpec,
    error: String,
}

/// The daemon's drives and views.
pub struct Daemon {
    control: PathBuf,
    state_path: PathBuf,
    data_base: PathBuf,
    drives: BTreeMap<u32, RunningDrive>,
    failed: BTreeMap<u32, Failed>,
    views: BTreeMap<u32, DataView>,
    failed_views: BTreeMap<u32, (DataSpec, String)>,
    log: Box<dyn FnMut(&str) + Send>,
}

fn ok(v: Value) -> Value {
    json!({ "ok": true, "result": v })
}

fn err(e: impl std::fmt::Display) -> Value {
    json!({ "ok": false, "error": e.to_string() })
}

impl Daemon {
    pub fn new(
        control: PathBuf,
        state_path: PathBuf,
        data_base: PathBuf,
        log: Box<dyn FnMut(&str) + Send>,
    ) -> Daemon {
        Daemon {
            control,
            state_path,
            data_base,
            drives: BTreeMap::new(),
            failed: BTreeMap::new(),
            views: BTreeMap::new(),
            failed_views: BTreeMap::new(),
            log,
        }
    }

    fn state(&self) -> State {
        State {
            drives: self
                .drives
                .iter()
                .map(|(k, d)| (*k, d.spec.clone()))
                .chain(self.failed.iter().map(|(k, f)| (*k, f.spec.clone())))
                .collect(),
            data: self
                .views
                .iter()
                .map(|(k, v)| (*k, v.spec.clone()))
                .chain(self.failed_views.iter().map(|(k, (s, _))| (*k, s.clone())))
                .collect(),
        }
    }

    fn persist(&mut self) {
        if let Err(e) = self.state().save(&self.state_path) {
            (self.log)(&format!("warning: {e}"));
        }
    }

    /// Starts what the state file lists. Failures are kept (and listed) so a
    /// drive whose image is on a disk not yet mounted comes back next time.
    pub fn restore(&mut self) {
        let (st, warn) = State::load(&self.state_path);
        if let Some(w) = warn {
            (self.log)(&format!("warning: {w}"));
        }
        for (slot, spec) in st.drives {
            match RunningDrive::start(slot, spec.clone(), &self.control) {
                Ok(d) => {
                    (self.log)(&format!(
                        "drive {slot}: {} at {}",
                        spec.image.display(),
                        d.nodes.block.as_deref().unwrap_or(Path::new("?")).display()
                    ));
                    self.drives.insert(slot, d);
                }
                Err(e) => {
                    (self.log)(&format!("drive {slot}: not restored: {e}"));
                    self.failed.insert(slot, Failed { spec, error: e });
                }
            }
        }
        for (id, spec) in st.data {
            match DataView::start(id, spec.clone(), &self.data_base) {
                Ok(v) => {
                    (self.log)(&format!("data view {id}: {}", v.file.display()));
                    self.views.insert(id, v);
                }
                Err(e) => {
                    (self.log)(&format!("data view {id}: not restored: {e}"));
                    self.failed_views.insert(id, (spec, e));
                }
            }
        }
    }

    fn free_slot(&self, want: Option<u32>) -> Result<u32, String> {
        let used = |s: &u32| self.drives.contains_key(s) || self.failed.contains_key(s);
        match want {
            Some(s) if s >= MAX_DRIVES => {
                Err(format!("drive numbers go from 0 to {}", MAX_DRIVES - 1))
            }
            Some(s) if used(&s) => Err(format!(
                "drive {s} is in use; unmount it first or pick another"
            )),
            Some(s) => Ok(s),
            None => (0..MAX_DRIVES)
                .find(|s| !used(s))
                .ok_or_else(|| format!("all {MAX_DRIVES} drives are in use")),
        }
    }

    fn infos(&self) -> Vec<DriveInfo> {
        let mut v: Vec<DriveInfo> = self.drives.values().map(RunningDrive::info).collect();
        v.extend(self.failed.iter().map(|(slot, f)| DriveInfo {
            drive: *slot,
            spec: f.spec.clone(),
            address: None,
            nodes: Default::default(),
            state: DriveState {
                error: Some(f.error.clone()),
                ..DriveState::default()
            },
            stats: None,
        }));
        v.sort_by_key(|d| d.drive);
        v
    }

    fn data_infos(&self) -> Vec<Value> {
        let mut v: Vec<Value> = self
            .views
            .values()
            .map(|d| serde_json::to_value(d.info()).unwrap_or(Value::Null))
            .collect();
        v.extend(
            self.failed_views
                .iter()
                .map(|(id, (s, e))| json!({ "id": id, "spec": s, "error": e })),
        );
        v
    }

    fn remove_drive(&mut self, slot: u32, force: bool) -> Result<Value, String> {
        if self.failed.remove(&slot).is_some() {
            return Ok(json!({ "drive": slot, "removed": true }));
        }
        let d = self
            .drives
            .get(&slot)
            .ok_or_else(|| format!("there is no drive {slot}"))?;
        let m = d.mount_points();
        if !m.is_empty() && !force {
            return Err(format!(
                "drive {slot}'s disc is mounted at {}; unmount it first (or pass --force: \
                 the file system then sees the device vanish)",
                m.iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        let mut d = self.drives.remove(&slot).expect("checked above");
        let info = d.info();
        d.shutdown();
        Ok(
            json!({ "drive": slot, "removed": true, "address": info.address, "block": info.nodes.block }),
        )
    }

    /// Executes one request. Returns the response and whether to stop.
    pub fn handle(&mut self, req: Request) -> (Value, bool) {
        let r = match req {
            Request::Ping => Ok(json!({
                "pid": std::process::id(),
                "drives": self.drives.len(),
                "data_views": self.views.len(),
            })),
            Request::Mount { spec, drive } => (|| {
                let spec = spec.normalised()?;
                let slot = self.free_slot(drive)?;
                let d = RunningDrive::start(slot, spec, &self.control)?;
                let info = d.info();
                (self.log)(&format!(
                    "drive {slot}: mounted {} at {}",
                    info.spec.image.display(),
                    info.nodes
                        .block
                        .as_deref()
                        .unwrap_or(Path::new("?"))
                        .display()
                ));
                self.drives.insert(slot, d);
                self.persist();
                serde_json::to_value(info).map_err(|e| e.to_string())
            })(),
            Request::Unmount { drive, force } => {
                let slots: Vec<u32> = match drive {
                    Some(s) => vec![s],
                    None => self
                        .drives
                        .keys()
                        .chain(self.failed.keys())
                        .copied()
                        .collect(),
                };
                let mut done = Vec::new();
                let mut errors = Vec::new();
                for s in slots {
                    match self.remove_drive(s, force) {
                        Ok(v) => done.push(v),
                        Err(e) => errors.push(e),
                    }
                }
                self.persist();
                if errors.is_empty() {
                    Ok(json!({ "removed": done }))
                } else {
                    Err(errors.join("; "))
                }
            }
            Request::List => Ok(json!({ "drives": self.infos(), "data": self.data_infos() })),
            Request::Eject { drive, force } => match self.drives.get(&drive) {
                Some(d) => {
                    let m = d.mount_points();
                    if !m.is_empty() && !force {
                        Err(format!(
                            "drive {drive}'s disc is mounted at {}; unmount it first (or pass \
                             --force)",
                            m.iter()
                                .map(|p| p.display().to_string())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ))
                    } else {
                        d.eject().map(|m| json!({ "drive": drive, "message": m }))
                    }
                }
                None => Err(format!("there is no running drive {drive}")),
            },
            Request::Load { drive, spec } => match (self.drives.get_mut(&drive), spec) {
                (None, _) => Err(format!("there is no running drive {drive}")),
                (Some(d), None) => d.close().map(|m| json!({ "drive": drive, "message": m })),
                (Some(d), Some(spec)) => match spec.normalised().and_then(|s| d.insert(s)) {
                    Ok(m) => {
                        self.persist();
                        Ok(json!({ "drive": drive, "message": m }))
                    }
                    Err(e) => Err(e),
                },
            },
            Request::DataAdd { spec } => (|| {
                let mut spec = spec;
                spec.source = spec.source.normalised()?;
                let id = (0..MAX_VIEWS)
                    .find(|i| !self.views.contains_key(i) && !self.failed_views.contains_key(i))
                    .ok_or_else(|| format!("all {MAX_VIEWS} data views are in use"))?;
                let v = DataView::start(id, spec, &self.data_base)?;
                let info = v.info();
                (self.log)(&format!("data view {id}: {}", info.file.display()));
                self.views.insert(id, v);
                self.persist();
                serde_json::to_value(info).map_err(|e| e.to_string())
            })(),
            Request::DataRemove { id } => {
                let ids: Vec<u32> = match id {
                    Some(i) => vec![i],
                    None => self
                        .views
                        .keys()
                        .chain(self.failed_views.keys())
                        .copied()
                        .collect(),
                };
                let mut errors = Vec::new();
                let mut removed = Vec::new();
                for i in ids {
                    if self.failed_views.remove(&i).is_some() {
                        removed.push(i);
                    } else if let Some(mut v) = self.views.remove(&i) {
                        match v.stop() {
                            Ok(()) => removed.push(i),
                            Err(e) => errors.push(e),
                        }
                    } else {
                        errors.push(format!("there is no data view {i}"));
                    }
                }
                self.persist();
                if errors.is_empty() {
                    Ok(json!({ "removed": removed }))
                } else {
                    Err(errors.join("; "))
                }
            }
            Request::Shutdown => return (ok(json!({ "stopping": true })), true),
        };
        (r.map_or_else(err, ok), false)
    }

    /// Stops every drive and view (the state file keeps them).
    pub fn stop_all(&mut self) {
        for (_, mut d) in std::mem::take(&mut self.drives) {
            d.shutdown();
        }
        for (_, mut v) in std::mem::take(&mut self.views) {
            let _ = v.stop();
        }
    }

    /// Drives whose bridge stopped on its own become failed entries.
    fn reap(&mut self) {
        let dead: Vec<u32> = self
            .drives
            .iter()
            .filter(|(_, d)| !d.is_running())
            .map(|(k, _)| *k)
            .collect();
        for k in dead {
            if let Some(mut d) = self.drives.remove(&k) {
                let error = d
                    .info()
                    .state
                    .error
                    .unwrap_or_else(|| "the bridge stopped".into());
                (self.log)(&format!("drive {k}: {error}"));
                d.shutdown();
                self.failed.insert(
                    k,
                    Failed {
                        spec: d.spec.clone(),
                        error,
                    },
                );
            }
        }
    }
}

/// Binds the control socket, refusing when another daemon answers on it.
pub fn bind(path: &Path) -> Result<UnixListener, String> {
    if let Some(dir) = path.parent() {
        paths::private_dir(dir)?;
    }
    if UnixStream::connect(path).is_ok() {
        return Err(format!(
            "a vdrive daemon is already running on {}",
            path.display()
        ));
    }
    let _ = std::fs::remove_file(path);
    let l = UnixListener::bind(path).map_err(|e| format!("cannot bind {}: {e}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("cannot restrict {}: {e}", path.display()))?;
    l.set_nonblocking(true).map_err(|e| e.to_string())?;
    Ok(l)
}

fn serve_client(d: &mut Daemon, s: UnixStream) -> bool {
    let _ = s.set_nonblocking(false);
    let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
    let mut line = String::new();
    let read = BufReader::new((&s).take(MAX_LINE)).read_line(&mut line);
    let (resp, stop) = match read {
        Ok(0) => return false,
        Ok(_) => match serde_json::from_str::<Request>(line.trim()) {
            Ok(r) => d.handle(r),
            Err(e) => (err(format!("bad request: {e}")), false),
        },
        Err(e) => (err(format!("cannot read the request: {e}")), false),
    };
    let mut out = serde_json::to_string(&resp).unwrap_or_else(|_| "{\"ok\":false}".into());
    out.push('\n');
    let _ = (&s).write_all(out.as_bytes());
    stop
}

/// Runs the daemon until `stop` is set or a client asks it to shut down.
pub fn run(d: &mut Daemon, listener: &UnixListener, stop: &AtomicBool) {
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((s, _)) => {
                if serve_client(d, s) {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(100));
                d.reap();
            }
            Err(e) => {
                (d.log)(&format!("accept: {e}"));
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    }
    d.stop_all();
}

/// Sends one request to the daemon on `socket` and returns its result.
pub fn call(socket: &Path, req: &Request, timeout: Duration) -> Result<Value, ClientError> {
    let mut s = UnixStream::connect(socket)
        .map_err(|e| ClientError::NotRunning(format!("{}: {e}", socket.display())))?;
    let _ = s.set_read_timeout(Some(timeout));
    let mut line = serde_json::to_string(req).map_err(|e| ClientError::Failed(e.to_string()))?;
    line.push('\n');
    s.write_all(line.as_bytes())
        .map_err(|e| ClientError::Failed(format!("cannot send to the daemon: {e}")))?;
    let mut resp = String::new();
    BufReader::new((&s).take(64 << 20))
        .read_line(&mut resp)
        .map_err(|e| ClientError::Failed(format!("no answer from the daemon: {e}")))?;
    let v: Value = serde_json::from_str(resp.trim())
        .map_err(|e| ClientError::Failed(format!("bad answer from the daemon: {e}")))?;
    if v["ok"] == Value::Bool(true) {
        Ok(v["result"].clone())
    } else {
        Err(ClientError::Failed(
            v["error"]
                .as_str()
                .unwrap_or("the daemon failed")
                .to_string(),
        ))
    }
}

/// Why a call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    /// Nobody listens on the socket.
    NotRunning(String),
    /// The daemon answered with an error, or the exchange failed.
    Failed(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::NotRunning(s) => write!(f, "the vdrive daemon is not running ({s})"),
            ClientError::Failed(s) => f.write_str(s),
        }
    }
}

/// Leaves the starting terminal's session (setsid), so hanging up the
/// terminal does not stop a daemon started from it.
pub fn detach_session() {
    let _ = rustix::process::setsid();
}

/// The daemon with the default paths.
pub fn default_daemon(log: Box<dyn FnMut(&str) + Send>) -> Daemon {
    Daemon::new(
        paths::control(),
        paths::state_file(),
        paths::data_dir(),
        log,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ds-vhba-daemon-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn state_round_trip_and_damage() {
        let d = tmp("state");
        let p = d.join("s.json");
        assert_eq!(State::load(&p), (State::default(), None));
        let mut s = State::default();
        s.drives.insert(2, DriveSpec::new("/a.iso"));
        s.data.insert(
            0,
            DataSpec {
                source: DriveSpec::new("/b.cue"),
                track: Some(2),
                allow_root: false,
            },
        );
        s.save(&p).unwrap();
        assert_eq!(State::load(&p).0, s);
        std::fs::write(&p, "{ not json").unwrap();
        let (s2, w) = State::load(&p);
        assert_eq!(s2, State::default());
        assert!(w.unwrap().contains("damaged"));
        assert!(d.join("s.json.bad").exists());
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn protocol_without_vhba() {
        // A control device that does not exist: mounting fails cleanly, and
        // nothing is kept.
        let d = tmp("proto");
        let iso = d.join("x.iso");
        std::fs::write(&iso, vec![0u8; 8 * 2048]).unwrap();
        let sock = d.join("s.sock");
        let mut dm = Daemon::new(
            d.join("no-vhba"),
            d.join("state.json"),
            d.join("data"),
            Box::new(|_| {}),
        );
        let l = bind(&sock).unwrap();
        assert!(bind(&sock).unwrap_err().contains("already running"));
        let stop = AtomicBool::new(false);
        std::thread::scope(|sc| {
            sc.spawn(|| run(&mut dm, &l, &stop));
            let t = Duration::from_secs(10);
            let pong = call(&sock, &Request::Ping, t).unwrap();
            assert_eq!(pong["drives"], 0);
            let mut spec = DriveSpec::new(&iso);
            spec.vendor = "DSTEST".into();
            let e = call(
                &sock,
                &Request::Mount {
                    spec: spec.clone(),
                    drive: None,
                },
                t,
            )
            .unwrap_err();
            assert!(
                e.to_string().contains("vhba kernel module is not loaded"),
                "{e}"
            );
            spec.media = Some("floppy".into());
            let e = call(&sock, &Request::Mount { spec, drive: None }, t).unwrap_err();
            assert!(e.to_string().contains("--media"), "{e}");
            let e = call(
                &sock,
                &Request::Eject {
                    drive: 4,
                    force: false,
                },
                t,
            )
            .unwrap_err();
            assert!(e.to_string().contains("no running drive 4"), "{e}");
            let list = call(&sock, &Request::List, t).unwrap();
            assert_eq!(list["drives"], json!([]));
            // Garbage gets an error answer, not a dead daemon.
            let mut s = UnixStream::connect(&sock).unwrap();
            s.write_all(b"{\"op\":\"explode\"}\n").unwrap();
            let mut a = String::new();
            BufReader::new(&s).read_line(&mut a).unwrap();
            assert!(a.contains("bad request"), "{a}");
            call(&sock, &Request::Shutdown, t).unwrap();
        });
        assert!(
            !d.join("state.json").exists()
                || State::load(&d.join("state.json")).0.drives.is_empty()
        );
        std::fs::remove_dir_all(d).ok();
    }
}
