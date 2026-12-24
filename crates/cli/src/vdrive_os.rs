// SPDX-License-Identifier: GPL-3.0-or-later
//! `drivesalvage vdrive mount|unmount|list|eject|load|daemon|data-mount|
//! data-unmount`: system virtual drives (`drivesalvage-vhba`).
//!
//! `mount` makes an image a real `/dev/srN` through the vhba kernel module,
//! held by the user's vdrive daemon (started on demand; `--foreground` serves
//! the drive from this process instead, for scripts and tests). `data-mount`
//! exposes a data track's user data as a file (FUSE) and attaches it read-only
//! through udisks2. Every function here is a library call the desktop app can use.
//!
//! Provenance: original code over `drivesalvage-vhba`.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Value};

use drivesalvage_vhba::daemon::{self, ClientError, Request};
use drivesalvage_vhba::datamount::{self, DataSpec, DataView};
use drivesalvage_vhba::drive::RunningDrive;
use drivesalvage_vhba::{paths, DriveSpec};

use crate::render::line;
use crate::{to_json, Done, TOOL, VERSION};

/// How long a request may take (a raw `.dsr` project is exported on mount).
const CALL_TIMEOUT: Duration = Duration::from_secs(1800);

/// The image options shared by `mount`, `load` and `data-mount`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceArgs {
    pub image: PathBuf,
    pub replay: Option<PathBuf>,
    pub sample: Option<String>,
    pub media: Option<String>,
    pub no_replay: bool,
    /// `--recorder MEDIA`: a writable recorder with a blank disc (no image).
    pub recorder: Option<String>,
    /// `--save BASE`: where the recorder keeps the burned disc.
    pub save: Option<PathBuf>,
    /// `--dvd-copyright css|cprm|none|0xNN`: what the DVD's copyright
    /// information reports (detection tests; nothing is scrambled).
    pub dvd_copyright: Option<String>,
}

/// `vdrive mount`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountArgs {
    pub source: SourceArgs,
    pub drive: Option<u32>,
    pub vendor: Option<String>,
    pub serial: Option<String>,
    /// Serve the drive from this process until interrupted.
    pub foreground: bool,
    /// Let a recorder replace existing `--save` files.
    pub force: bool,
    pub json: bool,
}

/// `vdrive data-mount`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataMountArgs {
    pub source: SourceArgs,
    pub track: Option<u8>,
    /// Do not set up a loop device (only the FUSE file).
    pub no_attach: bool,
    pub allow_root: bool,
    pub foreground: bool,
    pub json: bool,
}

/// A parsed `vdrive` subcommand (other than `probe`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    Mount(MountArgs),
    Unmount {
        drive: Option<u32>,
        force: bool,
        json: bool,
    },
    List {
        json: bool,
    },
    Eject {
        drive: u32,
        force: bool,
        json: bool,
    },
    Load {
        drive: u32,
        source: Option<SourceArgs>,
        json: bool,
    },
    Daemon {
        detached: bool,
        stop: bool,
    },
    DataMount(DataMountArgs),
    DataUnmount {
        id: Option<u32>,
        force: bool,
        json: bool,
    },
}

fn num<T: std::str::FromStr>(flag: &str, v: &str) -> Result<T, String> {
    v.parse()
        .map_err(|_| format!("vdrive: {flag} '{v}' is not a valid number"))
}

/// Parses the arguments after `vdrive` (the subcommand first).
pub fn parse(args: &[String]) -> Result<Cmd, String> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let mut it = args.iter().skip(1).map(String::as_str);
    let mut positional: Vec<String> = Vec::new();
    let mut replay = None;
    let mut sample = None;
    let mut media = None;
    let mut no_replay = false;
    let mut recorder = None;
    let mut save = None;
    let mut dvd_copyright = None;
    let mut drive = None;
    let mut vendor = None;
    let mut serial = None;
    let mut foreground = false;
    let mut json = false;
    let mut force = false;
    let mut all = false;
    let mut detached = false;
    let mut stop = false;
    let mut track = None;
    let mut no_attach = false;
    let mut allow_root = false;
    while let Some(w) = it.next() {
        let mut value = |flag: &str| {
            it.next()
                .map(str::to_string)
                .ok_or_else(|| format!("vdrive {sub}: {flag} needs a value"))
        };
        match w {
            "--json" => json = true,
            "--replay" => replay = Some(PathBuf::from(value(w)?)),
            "--sample" => sample = Some(value(w)?),
            "--media" => media = Some(value(w)?),
            "--no-replay" => no_replay = true,
            "--recorder" => recorder = Some(value(w)?),
            "--save" => save = Some(PathBuf::from(value(w)?)),
            "--dvd-copyright" => dvd_copyright = Some(value(w)?),
            "--drive" => drive = Some(num::<u32>(w, &value(w)?)?),
            "--vendor" => vendor = Some(value(w)?),
            "--serial" => serial = Some(value(w)?),
            "--foreground" => foreground = true,
            "--force" => force = true,
            "--all" => all = true,
            "--detached" => detached = true,
            "--stop" => stop = true,
            "--track" => track = Some(num::<u8>(w, &value(w)?)?),
            "--no-attach" => no_attach = true,
            "--allow-root" => allow_root = true,
            f if f.starts_with('-') && f != "-" => {
                return Err(format!("vdrive {sub}: unknown option '{f}'"))
            }
            p => positional.push(p.to_string()),
        }
    }
    let source = |positional: &[String]| -> Result<SourceArgs, String> {
        let image = match (positional.first(), &recorder) {
            (Some(_), Some(_)) => {
                return Err(format!(
                    "vdrive {sub}: a recorder holds a blank disc; give --recorder MEDIA or an \
                     image, not both"
                ))
            }
            (None, Some(_)) => PathBuf::new(),
            (Some(i), None) => PathBuf::from(i),
            (None, None) => return Err(format!("vdrive {sub}: missing <IMAGE>")),
        };
        if save.is_some() && recorder.is_none() {
            return Err(format!("vdrive {sub}: --save needs --recorder MEDIA"));
        }
        Ok(SourceArgs {
            image,
            replay: replay.clone(),
            sample: sample.clone(),
            media: media.clone(),
            no_replay,
            recorder: recorder.clone(),
            save: save.clone(),
            dvd_copyright: dvd_copyright.clone(),
        })
    };
    let at_most = |n: usize| -> Result<(), String> {
        if positional.len() > n {
            Err(format!(
                "vdrive {sub}: unexpected argument '{}'",
                positional[n]
            ))
        } else {
            Ok(())
        }
    };
    let slot = |what: &str| -> Result<Option<u32>, String> {
        match (positional.first(), drive) {
            (Some(p), None) => num::<u32>(what, p).map(Some),
            (None, d) => Ok(d),
            (Some(_), Some(_)) => Err(format!("vdrive {sub}: give the {what} once")),
        }
    };
    Ok(match sub {
        "mount" => {
            at_most(1)?;
            Cmd::Mount(MountArgs {
                source: source(&positional)?,
                drive,
                vendor,
                serial,
                foreground,
                force,
                json,
            })
        }
        "unmount" => {
            at_most(1)?;
            let d = slot("drive")?;
            if d.is_none() && !all {
                return Err("vdrive unmount: give a drive number or --all".into());
            }
            Cmd::Unmount {
                drive: d,
                force,
                json,
            }
        }
        "list" => {
            at_most(0)?;
            Cmd::List { json }
        }
        "eject" => {
            at_most(1)?;
            Cmd::Eject {
                drive: slot("drive")?.unwrap_or(0),
                force,
                json,
            }
        }
        "load" => {
            at_most(2)?;
            // `load N [IMAGE]` or `load --drive N [IMAGE]`.
            let (d, rest) = match (drive, positional.first()) {
                (Some(d), _) => (d, &positional[..]),
                (None, Some(p)) if p.parse::<u32>().is_ok() && !Path::new(p).exists() => {
                    (num::<u32>("drive", p)?, &positional[1..])
                }
                (None, _) => (0, &positional[..]),
            };
            Cmd::Load {
                drive: d,
                source: if rest.is_empty() && recorder.is_none() {
                    None
                } else {
                    Some(source(rest)?)
                },
                json,
            }
        }
        "daemon" => {
            at_most(0)?;
            Cmd::Daemon { detached, stop }
        }
        "data-mount" => {
            at_most(1)?;
            if recorder.is_some() {
                return Err("vdrive data-mount: --recorder needs a drive (`vdrive mount`)".into());
            }
            Cmd::DataMount(DataMountArgs {
                source: source(&positional)?,
                track,
                no_attach,
                allow_root,
                foreground,
                json,
            })
        }
        "data-unmount" => {
            at_most(1)?;
            let id = slot("data view")?;
            if id.is_none() && !all {
                return Err("vdrive data-unmount: give a data view number or --all".into());
            }
            Cmd::DataUnmount { id, force, json }
        }
        s => return Err(format!("vdrive: unknown subcommand '{s}'")),
    })
}

fn drive_spec(s: &SourceArgs, vendor: Option<&str>, serial: Option<&str>) -> DriveSpec {
    let mut d = DriveSpec::new(&s.image);
    d.replay = s.replay.clone();
    d.sample = s.sample.clone();
    d.media = s.media.clone();
    d.no_replay = s.no_replay;
    d.recorder = s.recorder.clone();
    d.save = s.save.clone();
    d.dvd_copyright = s.dvd_copyright.clone();
    if let Some(v) = vendor {
        d.vendor = v.to_string();
    }
    d.serial = serial.map(str::to_string);
    d
}

#[derive(Serialize)]
struct Envelope<'a> {
    tool: &'static str,
    version: &'static str,
    command: &'a str,
    result: &'a Value,
}

fn envelope(command: &str, result: &Value) -> String {
    to_json(&Envelope {
        tool: TOOL,
        version: VERSION,
        command,
        result,
    })
}

fn s(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "-".into(),
        v => v.to_string(),
    }
}

/// One drive, for humans.
fn render_drive(o: &mut String, d: &Value) {
    let block = s(&d["block"]);
    let mut head = format!("Drive {}", s(&d["drive"]));
    if d["error"].is_string() && d["address"].is_null() {
        line(o, &head, format!("NOT RUNNING: {}", s(&d["error"])));
        line(o, "  Image", s(&d["spec"]["image"]));
        return;
    }
    head.push_str(&format!(" ({})", s(&d["address"])));
    line(o, &head, format!("{block} and {}", s(&d["generic"])));
    line(o, "  Image", s(&d["spec"]["image"]));
    let state = if d["tray_open"] == true {
        "tray open".to_string()
    } else if d["ready"] == true {
        format!(
            "{} ready, {} blocks{}",
            s(&d["media"]),
            s(&d["capacity"]),
            if d["locked"] == true {
                ", locked by the host"
            } else {
                ""
            }
        )
    } else {
        "no medium".into()
    };
    line(o, "  State", state);
    line(o, "  Vendor", s(&d["spec"]["vendor"]));
    line(o, "  Replay", d["replay"].as_str().unwrap_or("off"));
    if let Some(n) = d["notes"].as_array() {
        for n in n {
            line(o, "  Note", s(n));
        }
    }
    if d["error"].is_string() {
        line(o, "  Error", s(&d["error"]));
    }
}

fn render_view(o: &mut String, v: &Value) {
    let head = format!("Data view {}", s(&v["id"]));
    if v["error"].is_string() {
        line(o, &head, format!("NOT RUNNING: {}", s(&v["error"])));
        line(o, "  Image", s(&v["spec"]["source"]["image"]));
        return;
    }
    line(o, &head, s(&v["file"]));
    line(o, "  Image", s(&v["spec"]["source"]["image"]));
    line(
        o,
        "  Track",
        format!(
            "{} (LBA {}, {} sectors, {} bytes)",
            s(&v["track"]["track"]),
            s(&v["track"]["first_lba"]),
            s(&v["track"]["sectors"]),
            s(&v["bytes"])
        ),
    );
    line(o, "  Replay", v["replay"].as_str().unwrap_or("off"));
    for a in v["attached"].as_array().into_iter().flatten() {
        let at: Vec<String> = a["mounted_at"]
            .as_array()
            .into_iter()
            .flatten()
            .map(s)
            .collect();
        line(
            o,
            "  Loop device",
            if at.is_empty() {
                format!("{} (not mounted)", s(&a["device"]))
            } else {
                format!("{} mounted at {}", s(&a["device"]), at.join(", "))
            },
        );
    }
}

/// Starts the daemon if nobody answers on the socket. Returns a note when it
/// was started.
pub fn ensure_daemon() -> Result<Option<String>, String> {
    let sock = paths::socket();
    // The daemon answers one client at a time; a mount in progress can take a
    // while.
    match daemon::call(&sock, &Request::Ping, Duration::from_secs(120)) {
        Ok(_) => return Ok(None),
        Err(ClientError::Failed(e)) => {
            return Err(format!(
                "the vdrive daemon on {} is not answering: {e}",
                sock.display()
            ))
        }
        Err(ClientError::NotRunning(_)) => {}
    }
    let exe = std::env::current_exe().map_err(|e| format!("cannot find this program: {e}"))?;
    let log = paths::log_file();
    if let Some(d) = log.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
    }
    let out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .map_err(|e| format!("cannot open {}: {e}", log.display()))?;
    let err = out.try_clone().map_err(|e| e.to_string())?;
    let child = std::process::Command::new(exe)
        .args(["vdrive", "daemon", "--detached"])
        .stdin(std::process::Stdio::null())
        .stdout(out)
        .stderr(err)
        .spawn()
        .map_err(|e| format!("cannot start the vdrive daemon: {e}"))?;
    for _ in 0..100 {
        std::thread::sleep(Duration::from_millis(100));
        if daemon::call(&sock, &Request::Ping, Duration::from_secs(5)).is_ok() {
            return Ok(Some(format!(
                "started the vdrive daemon (pid {}; log {})",
                child.id(),
                log.display()
            )));
        }
    }
    Err(format!(
        "the vdrive daemon did not come up within 10 s; see {}",
        log.display()
    ))
}

fn call(req: &Request) -> Result<Value, String> {
    daemon::call(&paths::socket(), req, CALL_TIMEOUT).map_err(|e| e.to_string())
}

fn finish(
    command: &str,
    json: bool,
    note: Option<String>,
    r: Result<Value, String>,
    human: impl FnOnce(&Value) -> String,
) -> Done {
    let err = note.map(|n| format!("note: {n}")).unwrap_or_default();
    match r {
        Ok(v) => Done {
            out: if json {
                envelope(command, &v)
            } else {
                human(&v)
            },
            err,
            code: 0,
        },
        Err(e) => Done {
            out: String::new(),
            err: if err.is_empty() {
                e
            } else {
                format!("{err}\n{e}")
            },
            code: 1,
        },
    }
}

/// `vdrive mount`.
pub fn mount(a: &MountArgs) -> Done {
    let spec = drive_spec(&a.source, a.vendor.as_deref(), a.serial.as_deref());
    if let Err(e) = check_save(&spec, a.force) {
        return Done::fail(e);
    }
    if a.foreground {
        return mount_foreground(a, spec);
    }
    let note = match ensure_daemon() {
        Ok(n) => n,
        Err(e) => return Done::fail(e),
    };
    let r = call(&Request::Mount {
        spec,
        drive: a.drive,
    });
    finish("vdrive mount", a.json, note, r, |v| {
        let mut o = String::new();
        render_drive(&mut o, v);
        o
    })
}

/// Refuses a recorder whose `--save` files exist, unless `force`.
fn check_save(spec: &DriveSpec, force: bool) -> Result<(), String> {
    let Some(base) = &spec.save else {
        return Ok(());
    };
    if force {
        return Ok(());
    }
    let exists: Vec<String> = drivesalvage_vdrive::recorder::save::outputs(base)
        .iter()
        .filter(|p| p.exists())
        .map(|p| p.display().to_string())
        .collect();
    if exists.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "vdrive mount: --save would replace {} (a disc saved earlier); give another \
             --save or --force",
            exists.join(", ")
        ))
    }
}

/// `vdrive mount --foreground`: the drive lives in this process. Prints the
/// drive (one JSON line with `--json`) as soon as its nodes exist, then serves
/// until SIGINT, SIGTERM or SIGHUP.
pub fn mount_foreground(a: &MountArgs, spec: DriveSpec) -> Done {
    let stop = match drivesalvage_image::signal::install() {
        Ok(s) => s,
        Err(e) => return Done::fail(format!("cannot install the signal handlers: {e}")),
    };
    let spec = match spec.normalised() {
        Ok(s) => s,
        Err(e) => return Done::fail(e),
    };
    let mut d = match RunningDrive::start(a.drive.unwrap_or(0), spec, &paths::control()) {
        Ok(d) => d,
        Err(e) => return Done::fail(e),
    };
    let info = serde_json::to_value(d.info()).unwrap_or(Value::Null);
    let text = if a.json {
        let mut t = serde_json::to_string(&json!({
            "tool": TOOL, "version": VERSION, "command": "vdrive mount", "event": "ready", "result": info
        }))
        .unwrap_or_default();
        t.push('\n');
        t
    } else {
        let mut o = String::new();
        render_drive(&mut o, &info);
        o.push_str("Serving in the foreground; Ctrl-C removes the drive.\n");
        o
    };
    let mut so = std::io::stdout();
    let _ = so.write_all(text.as_bytes());
    let _ = so.flush();
    while !stop.load(Ordering::SeqCst) && d.is_running() {
        std::thread::sleep(Duration::from_millis(100));
    }
    let err = d.info().state.error;
    d.shutdown();
    // A recorder saves its disc while it stops.
    let saved: Vec<String> = d
        .info()
        .state
        .notes
        .into_iter()
        .filter(|n| n.starts_with("saved") || n.starts_with("saving"))
        .collect();
    match err {
        Some(e) => Done::fail(e),
        None => Done {
            out: if a.json {
                let mut t = serde_json::to_string(&json!({
                    "tool": TOOL, "version": VERSION, "command": "vdrive mount",
                    "event": "removed", "result": {"saved": saved}
                }))
                .unwrap_or_default();
                t.push('\n');
                t
            } else {
                let mut o = String::from("Drive removed.");
                for s in &saved {
                    o.push_str(&format!("\n{s}"));
                }
                o
            },
            err: String::new(),
            code: 0,
        },
    }
}

/// `vdrive unmount`.
pub fn unmount(drive: Option<u32>, force: bool, json: bool) -> Done {
    // The daemon owns the list kept across logins: start it to change it.
    let note = match ensure_daemon() {
        Ok(n) => n,
        Err(e) => return Done::fail(e),
    };
    let r = call(&Request::Unmount { drive, force });
    finish("vdrive unmount", json, note, r, |v| {
        let mut o = String::new();
        let removed = v["removed"].as_array().cloned().unwrap_or_default();
        if removed.is_empty() {
            o.push_str("No drives.");
        }
        for d in removed {
            let _ = writeln!(o, "Drive {} removed ({})", s(&d["drive"]), s(&d["block"]));
        }
        o
    })
}

/// The daemon's drives and views, with each view's udisks loop devices.
pub fn list_value() -> Result<Value, String> {
    let mut v = match daemon::call(&paths::socket(), &Request::List, CALL_TIMEOUT) {
        Ok(v) => v,
        Err(ClientError::NotRunning(_)) => {
            return Ok(json!({ "daemon": false, "drives": [], "data": [] }))
        }
        Err(e) => return Err(e.to_string()),
    };
    v["daemon"] = Value::Bool(true);
    if let Some(views) = v["data"].as_array_mut() {
        for view in views {
            if let Some(f) = view["file"].as_str() {
                if let Ok(a) = datamount::udisks::attached(Path::new(f)) {
                    view["attached"] = serde_json::to_value(a).unwrap_or(Value::Null);
                }
            }
        }
    }
    Ok(v)
}

/// `vdrive list`.
pub fn list(json: bool) -> Done {
    finish("vdrive list", json, None, list_value(), |v| {
        let mut o = String::new();
        if v["daemon"] == false {
            return "The vdrive daemon is not running; no virtual drives.".into();
        }
        let drives = v["drives"].as_array().cloned().unwrap_or_default();
        let views = v["data"].as_array().cloned().unwrap_or_default();
        if drives.is_empty() && views.is_empty() {
            o.push_str("No virtual drives or data views.");
        }
        for d in &drives {
            render_drive(&mut o, d);
        }
        for d in &views {
            render_view(&mut o, d);
        }
        o
    })
}

/// `vdrive eject`.
pub fn eject(drive: u32, force: bool, json: bool) -> Done {
    let r = call(&Request::Eject { drive, force });
    finish("vdrive eject", json, None, r, |v| {
        format!("Drive {drive}: {}", s(&v["message"]))
    })
}

/// `vdrive load`.
pub fn load(drive: u32, source: Option<&SourceArgs>, json: bool) -> Done {
    let spec = source.map(|s| {
        // Keep the drive's vendor: ask the daemon what it is.
        let vendor = list_value().ok().and_then(|v| {
            v["drives"].as_array().and_then(|ds| {
                ds.iter()
                    .find(|d| d["drive"] == drive)
                    .and_then(|d| d["spec"]["vendor"].as_str().map(str::to_string))
            })
        });
        drive_spec(s, vendor.as_deref(), None)
    });
    let r = call(&Request::Load { drive, spec });
    finish("vdrive load", json, None, r, |v| {
        format!("Drive {drive}: {}", s(&v["message"]))
    })
}

fn timestamp() -> String {
    drivesalvage_image::caselog::rfc3339_utc(std::time::SystemTime::now())
}

/// `vdrive daemon`: serve until SIGINT/SIGTERM/SIGHUP or a shutdown request.
pub fn run_daemon(detached: bool, stop_it: bool) -> Done {
    if stop_it {
        return match daemon::call(
            &paths::socket(),
            &Request::Shutdown,
            Duration::from_secs(60),
        ) {
            Ok(_) => Done::ok(
                "The vdrive daemon is stopping; its drives come back at its next start.".into(),
            ),
            Err(ClientError::NotRunning(_)) => Done::ok("The vdrive daemon is not running.".into()),
            Err(e) => Done::fail(e.to_string()),
        };
    }
    if detached {
        // Leave the starting terminal's session, so hanging up does not stop us.
        daemon::detach_session();
    }
    let stop = match drivesalvage_image::signal::install() {
        Ok(s) => s,
        Err(e) => return Done::fail(format!("cannot install the signal handlers: {e}")),
    };
    let sock = paths::socket();
    let listener = match daemon::bind(&sock) {
        Ok(l) => l,
        Err(e) => return Done::fail(e),
    };
    let log = |m: &str| {
        eprintln!("{} vdrive daemon: {m}", timestamp());
    };
    log(&format!(
        "listening on {} (pid {})",
        sock.display(),
        std::process::id()
    ));
    let mut d = daemon::default_daemon(Box::new(log));
    d.restore();
    daemon::run(&mut d, &listener, stop);
    drop(listener);
    let _ = std::fs::remove_file(&sock);
    log("stopped");
    Done::ok(String::new())
}

fn data_spec(a: &DataMountArgs) -> DataSpec {
    DataSpec {
        source: drive_spec(&a.source, None, None),
        track: a.track,
        allow_root: a.allow_root,
    }
}

fn render_data(v: &Value, attach: Option<&Result<datamount::Attached, String>>) -> String {
    let mut o = String::new();
    render_view(&mut o, v);
    match attach {
        Some(Ok(a)) => {
            line(&mut o, "  Loop device", a.device.display());
            for m in &a.mounted_at {
                line(&mut o, "  Mounted at", m.display());
            }
        }
        Some(Err(_)) => line(&mut o, "  Loop device", "not attached (see the error)"),
        None => line(&mut o, "  Loop device", "not attached (--no-attach)"),
    }
    o
}

/// `vdrive data-mount`.
pub fn data_mount(a: &DataMountArgs) -> Done {
    if a.foreground {
        return data_mount_foreground(a);
    }
    let note = match ensure_daemon() {
        Ok(n) => n,
        Err(e) => return Done::fail(e),
    };
    let v = match call(&Request::DataAdd { spec: data_spec(a) }) {
        Ok(v) => v,
        Err(e) => return finish("vdrive data-mount", a.json, note, Err(e), |_| String::new()),
    };
    let attach = (!a.no_attach)
        .then(|| datamount::udisks::attach(Path::new(v["file"].as_str().unwrap_or(""))));
    data_done(a.json, note, v, attach)
}

fn data_done(
    json: bool,
    note: Option<String>,
    mut v: Value,
    attach: Option<Result<datamount::Attached, String>>,
) -> Done {
    let mut err = note.map(|n| format!("note: {n}")).unwrap_or_default();
    let mut code = 0;
    if let Some(Err(e)) = &attach {
        if !err.is_empty() {
            err.push('\n');
        }
        let id = s(&v["id"]);
        let _ = write!(
            err,
            "{e}\nThe data view stays available at {}; remove it with `drivesalvage vdrive data-unmount {id}`.",
            s(&v["file"])
        );
        code = 1;
    }
    if let Some(Ok(at)) = &attach {
        v["attached"] = json!([at]);
    }
    if let Some(Err(e)) = &attach {
        v["attach_error"] = Value::String(e.clone());
    }
    Done {
        out: if json {
            envelope("vdrive data-mount", &v)
        } else {
            render_data(&v, attach.as_ref())
        },
        err,
        code,
    }
}

/// `vdrive data-mount --foreground`: the view lives in this process until
/// interrupted; an attached loop device is removed at the end.
pub fn data_mount_foreground(a: &DataMountArgs) -> Done {
    let stop = match drivesalvage_image::signal::install() {
        Ok(s) => s,
        Err(e) => return Done::fail(format!("cannot install the signal handlers: {e}")),
    };
    let mut spec = data_spec(a);
    spec.source = match spec.source.normalised() {
        Ok(s) => s,
        Err(e) => return Done::fail(e),
    };
    let base = paths::data_dir().join(format!("fg-{}", std::process::id()));
    let mut view = match DataView::start(0, spec, &base) {
        Ok(v) => v,
        Err(e) => return Done::fail(e),
    };
    let v = serde_json::to_value(view.info()).unwrap_or(Value::Null);
    let attach = (!a.no_attach).then(|| datamount::udisks::attach(&view.file));
    let mut d = data_done(a.json, None, v, attach.clone());
    let mut so = std::io::stdout();
    let text = if a.json {
        // One line, so a script can read it while we keep serving.
        let v: Value = serde_json::from_str(&d.out).unwrap_or(Value::Null);
        let mut t = serde_json::to_string(&json!({"event": "ready", "tool": TOOL, "version": VERSION, "command": "vdrive data-mount", "result": v["result"]})).unwrap_or_default();
        t.push('\n');
        t
    } else {
        format!(
            "{}\nServing in the foreground; Ctrl-C removes the view.\n",
            d.out
        )
    };
    let _ = so.write_all(text.as_bytes());
    let _ = so.flush();
    if !d.err.is_empty() {
        eprintln!("drivesalvage: {}", d.err);
    }
    while !stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(100));
    }
    let mut errs = Vec::new();
    if matches!(attach, Some(Ok(_))) {
        if let Err(e) = datamount::udisks::detach(&view.file) {
            errs.push(e);
        }
    }
    if let Err(e) = view.stop() {
        errs.push(e);
    }
    let _ = std::fs::remove_dir(&base);
    d.out = String::new();
    d.err = errs.join("\n");
    if !errs.is_empty() {
        d.code = 1;
    }
    d
}

/// `vdrive data-unmount`: unmounts and removes the udisks loop devices over
/// the view(s), then the view(s). A view whose loop device cannot be removed
/// is kept unless `force`.
pub fn data_unmount(id: Option<u32>, force: bool, json: bool) -> Done {
    if let Err(e) = ensure_daemon() {
        return Done::fail(e);
    }
    let list = match list_value() {
        Ok(v) => v,
        Err(e) => return Done::fail(e),
    };
    let views: Vec<Value> = list["data"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|v| id.is_none_or(|i| v["id"] == i))
        .collect();
    if views.is_empty() {
        return Done::fail(match id {
            Some(i) => format!("there is no data view {i}"),
            None => "there are no data views".into(),
        });
    }
    let mut errors = Vec::new();
    let mut removed = Vec::new();
    for v in views {
        let vid = v["id"].as_u64().unwrap_or(u64::MAX) as u32;
        if let Some(f) = v["file"].as_str() {
            let has_loops = v["attached"].as_array().is_some_and(|a| !a.is_empty());
            if has_loops {
                if let Err(e) = datamount::udisks::detach(Path::new(f)) {
                    if !force {
                        errors.push(format!(
                            "data view {vid}: {e} (kept; --force removes it anyway)"
                        ));
                        continue;
                    }
                    errors.push(format!("data view {vid}: {e} (removed anyway: --force)"));
                }
            }
        }
        match call(&Request::DataRemove { id: Some(vid) }) {
            Ok(_) => removed.push(vid),
            Err(e) => errors.push(format!("data view {vid}: {e}")),
        }
    }
    let v = json!({ "removed": removed, "errors": errors });
    Done {
        out: if json {
            envelope("vdrive data-unmount", &v)
        } else {
            removed
                .iter()
                .map(|i| format!("Data view {i} removed"))
                .collect::<Vec<_>>()
                .join("\n")
        },
        err: errors.join("\n"),
        code: u8::from(!errors.is_empty()),
    }
}

/// Runs a parsed subcommand.
pub fn run_cmd(c: &Cmd) -> Done {
    match c {
        Cmd::Mount(a) => mount(a),
        Cmd::Unmount { drive, force, json } => unmount(*drive, *force, *json),
        Cmd::List { json } => list(*json),
        Cmd::Eject { drive, force, json } => eject(*drive, *force, *json),
        Cmd::Load {
            drive,
            source,
            json,
        } => load(*drive, source.as_ref(), *json),
        Cmd::Daemon { detached, stop } => run_daemon(*detached, *stop),
        Cmd::DataMount(a) => data_mount(a),
        Cmd::DataUnmount { id, force, json } => data_unmount(*id, *force, *json),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(a: &[&str]) -> Result<Cmd, String> {
        parse(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn parses_a_recorder() {
        let Cmd::Mount(m) = p(&[
            "mount",
            "--recorder",
            "cd-r",
            "--save",
            "out/disc",
            "--force",
            "--foreground",
        ])
        .unwrap() else {
            panic!()
        };
        assert_eq!(m.source.recorder.as_deref(), Some("cd-r"));
        assert_eq!(m.source.save, Some(PathBuf::from("out/disc")));
        assert_eq!(m.source.image, PathBuf::new());
        assert!(m.force && m.foreground);
        let s = drive_spec(&m.source, None, None);
        assert_eq!(s.recorder.as_deref(), Some("cd-r"));
        // An image and a recorder at once, --save alone, a recorder view.
        assert!(p(&["mount", "a.iso", "--recorder", "cd-r"]).is_err());
        assert!(p(&["mount", "a.iso", "--save", "x"]).is_err());
        assert!(p(&["data-mount", "--recorder", "cd-r"]).is_err());
        let Cmd::Load { drive, source, .. } = p(&["load", "2", "--recorder", "bd-r"]).unwrap()
        else {
            panic!()
        };
        assert_eq!(drive, 2);
        assert_eq!(source.unwrap().recorder.as_deref(), Some("bd-r"));
        // Existing saves are kept unless --force.
        let dir = std::env::temp_dir().join(format!("ds-vdrive-save-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("disc.json"), b"{}").unwrap();
        let spec = DriveSpec::recorder("cd-r", Some(dir.join("disc")));
        assert!(check_save(&spec, false).unwrap_err().contains("disc.json"));
        assert!(check_save(&spec, true).is_ok());
        assert!(check_save(&DriveSpec::recorder("cd-r", Some(dir.join("new"))), false).is_ok());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn parses_every_subcommand() {
        let m = p(&[
            "mount", "a.cue", "--replay", "r.map", "--drive", "2", "--vendor", "DSTEST", "--json",
        ])
        .unwrap();
        let Cmd::Mount(m) = m else { panic!() };
        assert_eq!(m.source.image, PathBuf::from("a.cue"));
        assert_eq!(m.source.replay, Some(PathBuf::from("r.map")));
        assert_eq!(
            (m.drive, m.vendor.as_deref(), m.json, m.foreground),
            (Some(2), Some("DSTEST"), true, false)
        );
        assert_eq!(
            p(&["unmount", "3", "--force"]).unwrap(),
            Cmd::Unmount {
                drive: Some(3),
                force: true,
                json: false
            }
        );
        assert_eq!(
            p(&["unmount", "--all"]).unwrap(),
            Cmd::Unmount {
                drive: None,
                force: false,
                json: false
            }
        );
        assert!(p(&["unmount"]).unwrap_err().contains("--all"));
        assert!(p(&["unmount", "x"]).is_err());
        assert_eq!(p(&["list", "--json"]).unwrap(), Cmd::List { json: true });
        assert_eq!(
            p(&["eject", "1"]).unwrap(),
            Cmd::Eject {
                drive: 1,
                force: false,
                json: false
            }
        );
        assert_eq!(
            p(&["load", "1"]).unwrap(),
            Cmd::Load {
                drive: 1,
                source: None,
                json: false
            }
        );
        let Cmd::Load { drive, source, .. } = p(&["load", "--drive", "4", "b.iso"]).unwrap() else {
            panic!()
        };
        assert_eq!((drive, source.unwrap().image), (4, PathBuf::from("b.iso")));
        assert_eq!(
            p(&["daemon", "--stop"]).unwrap(),
            Cmd::Daemon {
                detached: false,
                stop: true
            }
        );
        let Cmd::DataMount(d) = p(&["data-mount", "c.ccd", "--track", "2", "--no-attach"]).unwrap()
        else {
            panic!()
        };
        assert_eq!((d.track, d.no_attach), (Some(2), true));
        assert_eq!(
            p(&["data-unmount", "0"]).unwrap(),
            Cmd::DataUnmount {
                id: Some(0),
                force: false,
                json: false
            }
        );
        assert!(p(&["mount"]).unwrap_err().contains("missing <IMAGE>"));
        assert!(p(&["mount", "a", "b"]).unwrap_err().contains("unexpected"));
        assert!(p(&["mount", "a", "--drive", "x"])
            .unwrap_err()
            .contains("number"));
        assert!(p(&["mount", "a", "--bogus"])
            .unwrap_err()
            .contains("unknown option"));
        assert!(p(&["frobnicate"])
            .unwrap_err()
            .contains("unknown subcommand"));
    }

    #[test]
    fn renders_drives_and_views() {
        let d = json!({"drive": 0, "address": "7:0:0:0", "block": "/dev/sr1", "generic": "/dev/sg3",
            "spec": {"image": "/x.iso", "vendor": "DSTEST"}, "ready": true, "media": "cd-rom",
            "capacity": 300, "locked": true, "tray_open": false});
        let mut o = String::new();
        render_drive(&mut o, &d);
        assert!(
            o.contains("/dev/sr1") && o.contains("locked by the host") && o.contains("Replay"),
            "{o}"
        );
        let f = json!({"drive": 2, "spec": {"image": "/gone.iso"}, "error": "no such file"});
        let mut o = String::new();
        render_drive(&mut o, &f);
        assert!(o.contains("NOT RUNNING: no such file"), "{o}");
        let v = json!({"id": 1, "file": "/run/x/data/1/x-track01.iso", "spec": {"source": {"image": "/x.cue"}},
            "track": {"track": 1, "first_lba": 0, "sectors": 10}, "bytes": 20480,
            "attached": [{"device": "/dev/loop9", "mounted_at": ["/media/u/X"]}]});
        let mut o = String::new();
        render_view(&mut o, &v);
        assert!(o.contains("/dev/loop9 mounted at /media/u/X"), "{o}");
    }
}

/// Live comparison of the in-process virtual drive with the same drive behind
/// the kernel (vhba): runs only with `DS_VHBA_LIVE=1`, vendor `DSTEST`.
#[cfg(test)]
mod live {
    use std::fs;
    use std::path::{Path, PathBuf};

    use drivesalvage_cdsector::synth::{random_sector, Rng};
    use drivesalvage_cdsector::{BitOrder, Mode, SECTOR_SIZE};
    use drivesalvage_dsr::Project;
    use drivesalvage_merge::{c2_set, ReadSample, SampleStore, SourceId};
    use drivesalvage_vdrive::{in_process, VirtualDrive};
    use drivesalvage_vhba::drive::RunningDrive;
    use drivesalvage_vhba::{medium, paths, DriveSpec, TEST_VENDOR};
    use serde_json::Value;

    use crate::optical::{open_device, probe, read_with, ModeArg, ReadArgs};
    use crate::testutil::TempDir;

    const S: usize = SECTOR_SIZE;
    const SECTORS: usize = 1500;

    fn live() -> bool {
        let on = std::env::var("DS_VHBA_LIVE").as_deref() == Ok("1");
        if !on {
            eprintln!("skipped: set DS_VHBA_LIVE=1 (docs/VTEST.md)");
        }
        on
    }

    /// A Mode 1 CUE/BIN of generated sectors.
    fn disc(dir: &Path) -> (PathBuf, Vec<u8>) {
        let mut rng = Rng::new(77);
        let bin: Vec<u8> = (0..SECTORS as i32)
            .flat_map(|l| random_sector(&mut rng, Mode::Mode1, l))
            .collect();
        fs::write(dir.join("disc.bin"), &bin).unwrap();
        let cue = dir.join("disc.cue");
        fs::write(
            &cue,
            "FILE \"disc.bin\" BINARY\n  TRACK 01 MODE1/2352\n    INDEX 01 00:00:00\n",
        )
        .unwrap();
        (cue, bin)
    }

    /// Captured damage in the middle of the disc (away from the sectors the
    /// kernel and udev read by themselves): LBA 610 only ever read with
    /// C2-flagged errors, 620-621 never read, 630 failed once then read clean.
    fn store(path: &Path, bin: &[u8]) {
        let src = || SourceId::new("captured", 0, "read-cd-raw-c2");
        let sector = |l: usize| &bin[l * S..(l + 1) * S];
        let mut st = SampleStore::create(path, S).unwrap();
        for range in [40..700, 900..1600, 1700..2300] {
            let mut b = sector(610).to_vec();
            let mut c2 = vec![0u8; 294];
            for i in range {
                b[i] ^= 0xA5;
                c2_set(&mut c2, i, true);
            }
            st.append(&ReadSample::data(610, 1, src(), b, Some(c2)))
                .unwrap();
        }
        for lba in [620, 621] {
            st.append(&ReadSample::failed(lba, 1, src(), Some((3, 0x11, 0))))
                .unwrap();
        }
        st.append(&ReadSample::failed(630, 1, src(), Some((3, 0x11, 0))))
            .unwrap();
        st.append(&ReadSample::data(
            630,
            2,
            src(),
            sector(630).to_vec(),
            Some(vec![0; 294]),
        ))
        .unwrap();
        st.sync().unwrap();
    }

    fn mapfile(path: &Path) {
        let b = |l: usize| l * S;
        fs::write(
            path,
            format!(
                "# Mapfile\n0x0 +\n0x0 0x{:x} +\n0x{:x} 0x{:x} -\n0x{:x} 0x{:x} +\n0x{:x} 0x{:x} -\n0x{:x} 0x{:x} +\n",
                b(700),
                b(700),
                b(5),
                b(705),
                b(100),
                b(805),
                b(1),
                b(806),
                b(SECTORS - 806),
            ),
        )
        .unwrap();
    }

    fn read_args(device: &Path, project: &Path) -> ReadArgs {
        ReadArgs {
            device: device.to_path_buf(),
            store: project.to_path_buf(),
            project: Some(project.to_path_buf()),
            mode: ModeArg::Auto,
            range: None,
            passes: 3,
            reverse_retries: false,
            chunk: None,
            no_c2: false,
            c2_block: false,
            c2_order: BitOrder::MsbFirst,
            c2_shift: 0,
            read12: false,
            max_samples: None,
            timeout_s: 30,
            json: true,
            drive_state: Default::default(),
            strategy: Default::default(),
        }
    }

    /// Merges the project and returns its resolved mapfile and image.
    fn resolved(project: &Path) -> (String, Vec<u8>) {
        let d = crate::dsr::run(&[
            "merge".into(),
            project.display().to_string(),
            "--json".into(),
        ]);
        assert_eq!(d.code, 0, "{}\n{}", d.out, d.err);
        let p = Project::open_read_only(project).unwrap();
        let r = p.manifest().resolved.clone().unwrap();
        let file = |role: &str| {
            p.path_of(&r.files.iter().find(|f| f.role == role).unwrap().path)
                .unwrap()
        };
        let map = fs::read_to_string(file("mapfile")).unwrap();
        // Compare the blocks, not the comment lines (they hold times).
        let blocks: String = map
            .lines()
            .filter(|l| !l.starts_with('#'))
            .collect::<Vec<_>>()
            .join("\n");
        (blocks, fs::read(file("image")).unwrap())
    }

    fn unrecovered(d: &crate::Done) -> Value {
        let v: Value = serde_json::from_str(&d.out).unwrap_or(Value::Null);
        v["result"]["unrecovered_ranges"].clone()
    }

    fn compare(dir: &Path, cue: &Path, evidence: &Path, slot: u32) -> (String, Value) {
        let mut spec = DriveSpec::new(cue);
        spec.vendor = TEST_VENDOR.into();
        spec.replay = Some(evidence.to_path_buf());
        let spec = spec.normalised().unwrap();

        // In process.
        let loaded = medium::open(&spec).unwrap();
        let mut t = in_process(VirtualDrive::with_medium(spec.config(slot), loaded.medium));
        let id_a = serde_json::to_value(probe::probe(&mut t).unwrap()).unwrap();
        let pa = dir.join(format!("a{slot}.dsr"));
        let da = read_with(
            &mut t,
            &read_args(cue, &pa),
            Some(65_536),
            &|| false,
            &mut |_| {},
        );
        assert!(da.code <= 1, "{}\n{}", da.out, da.err);

        // The same drive behind the kernel.
        let mut d = RunningDrive::start(slot, spec, &paths::control()).unwrap();
        let sg = d.nodes.generic.clone().unwrap();
        let mut dev = open_device(&sg, 30).unwrap();
        let id_b = serde_json::to_value(probe::probe(&mut dev).unwrap()).unwrap();
        let pb = dir.join(format!("b{slot}.dsr"));
        let db = read_with(
            &mut dev,
            &read_args(&sg, &pb),
            Some(65_536),
            &|| false,
            &mut |_| {},
        );
        drop(dev);
        d.shutdown();
        assert_eq!(db.code, da.code, "{}\n{}", db.out, db.err);

        // The one host-made difference: the kernel locks the tray while the
        // device is open (PREVENT ALLOW MEDIUM REMOVAL), which page 2Ah shows.
        let (mut id_a, mut id_b) = (id_a, id_b);
        id_a["capabilities_page"]["lock_state"] = Value::Null;
        id_b["capabilities_page"]["lock_state"] = Value::Null;
        assert_eq!(id_a, id_b, "optical identify sees the same drive and disc");
        assert_eq!(unrecovered(&da), unrecovered(&db));
        let (ma, ia) = resolved(&pa);
        let (mb, ib) = resolved(&pb);
        assert_eq!(ma, mb, "the same mapfile");
        assert!(ia == ib, "the same resolved image");
        (ma, unrecovered(&da))
    }

    #[test]
    fn identify_and_read_match_the_in_process_drive() {
        if !live() {
            return;
        }
        let dir = TempDir::new("vhba-live-compare");
        let (cue, _) = disc(dir.path());
        let bin = fs::read(dir.join("disc.bin")).unwrap();
        let st = dir.join("captured.dsm");
        store(&st, &bin);
        let (_, un) = compare(dir.path(), &cue, &st, 80);
        assert_eq!(un, serde_json::json!([[620, 622]]));

        let map = dir.join("captured.map");
        mapfile(&map);
        let (_, un) = compare(dir.path(), &cue, &map, 81);
        assert_eq!(un, serde_json::json!([[700, 705], [805, 806]]));
    }
}

/// `.dsr` projects as virtual discs (no vhba needed: the medium is checked in
/// process).
#[cfg(test)]
mod projects {
    use std::fs;

    use drivesalvage_cdsector::synth::{random_sector, Rng};
    use drivesalvage_cdsector::{Mode, SECTOR_SIZE};
    use drivesalvage_vhba::{medium, DriveSpec};

    use crate::testutil::TempDir;

    fn dsr(args: &[&str]) {
        let d = crate::dsr::run(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(d.code, 0, "dsr {args:?}: {}\n{}", d.out, d.err);
    }

    fn map(sector: usize, sectors: usize, bad: std::ops::Range<usize>) -> String {
        format!(
            "# Mapfile\n0x0 +\n0x0 0x{:x} +\n0x{:x} 0x{:x} -\n0x{:x} 0x{:x} +\n",
            bad.start * sector,
            bad.start * sector,
            bad.len() * sector,
            bad.end * sector,
            (sectors - bad.end) * sector
        )
    }

    fn project(
        dir: &TempDir,
        name: &str,
        size: usize,
        medium: &str,
        image: &[u8],
        m: &str,
    ) -> std::path::PathBuf {
        let img = dir.join(&format!("{name}.img"));
        fs::write(&img, image).unwrap();
        let mf = dir.join(&format!("{name}.map"));
        fs::write(&mf, m).unwrap();
        let p = dir.join(&format!("{name}.dsr"));
        let ps = p.display().to_string();
        dsr(&[
            "init",
            &ps,
            "--sector-size",
            &size.to_string(),
            "--medium",
            medium,
        ]);
        dsr(&[
            "import",
            &ps,
            "--image",
            &img.display().to_string(),
            "--map",
            &mf.display().to_string(),
        ]);
        dsr(&["merge", &ps]);
        p
    }

    #[test]
    fn a_project_replays_its_unrecovered_sectors() {
        let dir = TempDir::new("vdrive-dsr");
        let cache = dir.join("cache");

        // 2048-byte project: served from the resolved image directly.
        let data: Vec<u8> = (0..300 * 2048u32).map(|i| (i % 251) as u8).collect();
        let p = project(&dir, "dvd", 2048, "dvd", &data, &map(2048, 300, 100..103));
        let mut l = medium::open_with_cache(&DriveSpec::new(&p), &cache).unwrap();
        assert_eq!(l.medium.capacity(), 300);
        assert!(
            l.replay
                .as_deref()
                .unwrap()
                .contains("3 unreadable sectors"),
            "{:?}",
            l.replay
        );
        assert_eq!(l.medium.read_user(99).unwrap(), data[99 * 2048..100 * 2048]);
        assert!(l.medium.read_user(101).is_err());
        let mut spec = DriveSpec::new(&p);
        spec.no_replay = true;
        let mut l = medium::open_with_cache(&spec, &cache).unwrap();
        assert!(l.replay.is_none());
        assert!(
            l.medium.read_user(101).is_ok(),
            "best guess served without replay"
        );
        assert!(!cache.exists(), "nothing exported for a 2048-byte project");

        // Raw CD project: exported once to BIN/CUE in the cache.
        let mut rng = Rng::new(5);
        let raw: Vec<u8> = (0..200)
            .flat_map(|l| random_sector(&mut rng, Mode::Mode1, l))
            .collect();
        let p = project(
            &dir,
            "cd",
            SECTOR_SIZE,
            "cd",
            &raw,
            &map(SECTOR_SIZE, 200, 50..52),
        );
        let mut l = medium::open_with_cache(&DriveSpec::new(&p), &cache).unwrap();
        assert_eq!(l.medium.capacity(), 200);
        assert_eq!(
            l.medium.read_user(10).unwrap(),
            raw[10 * SECTOR_SIZE + 16..10 * SECTOR_SIZE + 16 + 2048]
        );
        assert!(l.medium.read_user(50).is_err());
        assert!(
            l.notes.iter().any(|n| n.contains("BIN/CUE export")),
            "{:?}",
            l.notes
        );
        let exported: Vec<_> = fs::read_dir(&cache).unwrap().collect();
        assert_eq!(exported.len(), 1);
        // A second open reuses the export.
        medium::open_with_cache(&DriveSpec::new(&p), &cache).unwrap();
        assert_eq!(fs::read_dir(&cache).unwrap().count(), 1);

        // A project without a resolution is refused with the fix.
        let e = dir.join("empty.dsr");
        dsr(&["init", &e.display().to_string(), "--sector-size", "2048"]);
        let err = medium::open_with_cache(&DriveSpec::new(&e), &cache).unwrap_err();
        assert!(err.contains("dsr merge"), "{err}");
    }
}
