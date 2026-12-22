// SPDX-License-Identifier: GPL-3.0-or-later
//! Virtual drives for the app: the vdrive daemon's drives and data views
//! (`drivesalvage vdrive ...`, docs/VDRIVE.md), the systemd user unit that
//! brings them back at login, and plain-language errors. Every function
//! blocks: call it from a worker thread.
//!
//! Provenance: original code over `drivesalvage::vdrive_os` and the
//! `vdrive` commands of `drivesalvage::api`.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use crate::Result;

/// The systemd user unit (packaging/systemd/user/).
pub const UNIT: &str = "drivesalvage-vdrive.service";

/// One virtual drive.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Drive {
    pub number: u32,
    pub block: Option<String>,
    pub generic: Option<String>,
    pub image: String,
    pub vendor: String,
    /// "tray open", "DVD-ROM ready, 1065 blocks", "no medium".
    pub state: String,
    pub ready: bool,
    pub tray_open: bool,
    pub locked: bool,
    pub replay: Option<String>,
    /// Not running (the image could not be opened), with the reason.
    pub error: Option<String>,
    pub notes: Vec<String>,
}

/// One data view (FUSE file, maybe a loop device and a mount).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct View {
    pub id: u32,
    pub file: String,
    pub image: String,
    pub track: String,
    pub replay: Option<String>,
    /// Loop devices with where they are mounted.
    pub attached: Vec<(String, Vec<String>)>,
    pub error: Option<String>,
}

/// What the daemon has.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Status {
    pub daemon: bool,
    pub drives: Vec<Drive>,
    pub views: Vec<View>,
}

fn st(v: &Value) -> Option<String> {
    v.as_str().map(str::to_owned)
}

/// Parse `vdrive list --json`'s result (hostile input: never panics).
pub fn parse_status(v: &Value) -> Status {
    let drives = v["drives"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|d| {
            let ready = d["ready"] == true;
            let tray_open = d["tray_open"] == true;
            let locked = d["locked"] == true;
            let running = d["address"].is_string() || d["error"].is_null();
            let state = if !running {
                "not running".to_owned()
            } else if tray_open {
                "tray open".to_owned()
            } else if ready {
                format!(
                    "{} ready, {} sectors{}",
                    d["media"].as_str().unwrap_or("disc"),
                    d["capacity"].as_i64().unwrap_or(0),
                    if locked { ", in use (tray locked)" } else { "" }
                )
            } else {
                "no disc".to_owned()
            };
            Drive {
                number: d["drive"].as_u64().unwrap_or(0) as u32,
                block: st(&d["block"]),
                generic: st(&d["generic"]),
                image: st(&d["spec"]["image"]).unwrap_or_default(),
                vendor: st(&d["spec"]["vendor"]).unwrap_or_default(),
                state,
                ready,
                tray_open,
                locked,
                replay: st(&d["replay"]),
                error: st(&d["error"]),
                notes: d["notes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(st)
                    .collect(),
            }
        })
        .collect();
    let views = v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|w| View {
            id: w["id"].as_u64().unwrap_or(0) as u32,
            file: st(&w["file"]).unwrap_or_default(),
            image: st(&w["spec"]["source"]["image"]).unwrap_or_default(),
            track: match w["track"]["track"].as_u64() {
                Some(t) => format!(
                    "track {t}, {} sectors",
                    w["track"]["sectors"].as_u64().unwrap_or(0)
                ),
                None => String::new(),
            },
            replay: st(&w["replay"]),
            attached: w["attached"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|a| {
                    (
                        st(&a["device"]).unwrap_or_default(),
                        a["mounted_at"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(st)
                            .collect(),
                    )
                })
                .collect(),
            error: st(&w["error"]),
        })
        .collect();
    Status {
        daemon: v["daemon"] == true,
        drives,
        views,
    }
}

/// The daemon's drives and views (the daemon is not started for this).
pub fn status() -> Result<Status> {
    drivesalvage::vdrive_os::list_value()
        .map(|v| parse_status(&v))
        .map_err(|e| explain(&e))
}

/// Plain-language advice for the errors of docs/VDRIVE.md's troubleshooting
/// table, with the original message kept.
pub fn explain(e: &str) -> String {
    let e = e.trim();
    let hint = if e.contains("vhba_ctl does not exist") {
        Some("The vhba kernel module is missing. Install it (vhba-dkms on Debian and Ubuntu) and run: sudo modprobe vhba")
    } else if e.contains("no permission to open /dev/vhba_ctl") {
        Some("You may not create virtual drives. Join the group that owns /dev/vhba_ctl (cdemu on many systems) and log in again.")
    } else if e.contains("made no block device") {
        Some("The kernel made no /dev/srN for the drive. Run: sudo modprobe sr_mod")
    } else if e.contains("is mounted at") {
        Some("The disc is mounted. Unmount it in the file manager first.")
    } else if e.contains("udisks")
        && (e.contains("refus") || e.contains("authoriz") || e.contains("Authoriz"))
    {
        Some("The system did not allow the loop device and mount (polkit allows them only in the active desktop session). The data view stays available as a file; attach it from the desktop session, or as root: sudo losetup -r -f --show FILE, then mount it read-only.")
    } else if e.contains("Transport endpoint is not connected") {
        Some("A data view was left behind by a stopped program; the daemon clears it at its next start (or: fusermount3 -u DIR).")
    } else {
        None
    };
    match hint {
        // The daemon's own advice repeats the hint; keep only what udisks said.
        Some(h) => {
            let detail = e.rfind("udisks said:").map_or(e, |i| &e[i..]);
            format!("{h}\n\nDetails: {detail}")
        }
        None => crate::human::error(e),
    }
}

fn run_json(argv: &[String]) -> Result<Value> {
    let mut a = vec!["vdrive".to_owned()];
    a.extend_from_slice(argv);
    a.push("--json".into());
    let d = drivesalvage::api::run(&a);
    let v: Option<Value> = serde_json::from_str(&d.out).ok();
    if d.code != 0 {
        let msg = if d.err.trim().is_empty() {
            "the vdrive command failed".to_owned()
        } else {
            d.err.trim().trim_start_matches("note: ").to_owned()
        };
        return Err(explain(&msg));
    }
    Ok(v.map(|v| v["result"].clone()).unwrap_or(Value::Null))
}

fn p(x: &Path) -> String {
    x.to_string_lossy().into_owned()
}

/// What to put in a drive or view.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Source {
    pub image: PathBuf,
    /// Replay captured damage: a mapfile or sample store; for a `.dsr`
    /// project its own map is replayed unless `no_replay`.
    pub replay: Option<PathBuf>,
    pub no_replay: bool,
    /// cd, cdr, dvd or bd; chosen from the image when empty.
    pub media: Option<String>,
}

impl Source {
    /// The `vdrive` source arguments.
    pub fn args(&self) -> Vec<String> {
        let mut a = vec![p(&self.image)];
        if let Some(r) = &self.replay {
            a.extend(["--replay".into(), p(r)]);
        }
        if self.no_replay {
            a.push("--no-replay".into());
        }
        if let Some(m) = &self.media {
            a.extend(["--media".into(), m.clone()]);
        }
        a
    }

    /// A `.dsr` project replays its own unreadable sectors unless told not
    /// to: in the app replay is off by default, so say `--no-replay` unless
    /// the user switched it on.
    pub fn for_app(image: PathBuf, replay_damage: bool, replay: Option<PathBuf>) -> Source {
        let dsr = image.extension().is_some_and(|e| e == "dsr");
        Source {
            image,
            replay: replay.filter(|_| replay_damage),
            no_replay: dsr && !replay_damage,
            media: None,
        }
    }
}

/// The INQUIRY vendor for new drives: `DRIVESALVAGE_UI_VDRIVE_VENDOR` (test
/// runs use DSTEST, which the test machine never automounts), else the
/// default.
pub fn vendor() -> Option<String> {
    std::env::var("DRIVESALVAGE_UI_VDRIVE_VENDOR")
        .ok()
        .filter(|v| !v.is_empty())
}

/// `vdrive mount` argv (after `vdrive`).
pub fn mount_args(s: &Source, vendor: Option<&str>) -> Vec<String> {
    let mut a = vec!["mount".to_owned()];
    a.extend(s.args());
    if let Some(v) = vendor {
        a.extend(["--vendor".into(), v.into()]);
    }
    a
}

/// Put an image in a new virtual drive (starts the daemon when needed).
pub fn mount(s: &Source) -> Result<String> {
    let r = run_json(&mount_args(s, vendor().as_deref()))?;
    Ok(format!(
        "Drive {} is {}",
        r["drive"].as_u64().unwrap_or(0),
        r["block"].as_str().unwrap_or("ready")
    ))
}

/// Change the disc of a drive (`None`: close the tray with the same disc).
pub fn load(drive: u32, s: Option<&Source>) -> Result<String> {
    let mut a = vec!["load".to_owned(), drive.to_string()];
    if let Some(s) = s {
        a.extend(s.args());
    }
    let r = run_json(&a)?;
    Ok(r["message"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| format!("Drive {drive}: disc loaded")))
}

/// Press the eject button.
pub fn eject(drive: u32) -> Result<String> {
    let r = run_json(&["eject".into(), drive.to_string()])?;
    Ok(r["message"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| format!("Drive {drive}: ejected")))
}

/// Remove a drive from the system and from the list.
pub fn unmount(drive: u32) -> Result<String> {
    run_json(&["unmount".into(), drive.to_string()])?;
    Ok(format!("Drive {drive} removed"))
}

/// A data view's outcome: the view, and the loop device or why the system
/// refused it (the view stays available then).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataMounted {
    pub file: String,
    pub mounted_at: Vec<String>,
    pub refused: Option<String>,
}

/// `vdrive data-mount`: the data track as a file, attached and mounted
/// through udisks2 (read-only).
pub fn data_mount(s: &Source, track: Option<u8>) -> Result<DataMounted> {
    let mut a = vec!["vdrive".to_owned(), "data-mount".to_owned()];
    a.extend(s.args());
    if let Some(t) = track {
        a.extend(["--track".into(), t.to_string()]);
    }
    a.push("--json".into());
    let d = drivesalvage::api::run(&a);
    let v: Value = match serde_json::from_str(&d.out) {
        Ok(v) => v,
        Err(_) => {
            return Err(explain(if d.err.is_empty() {
                "data-mount failed"
            } else {
                &d.err
            }))
        }
    };
    let r = &v["result"];
    let mounted_at = r["attached"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|a| a["mounted_at"].as_array().cloned().unwrap_or_default())
        .filter_map(|m| m.as_str().map(str::to_owned))
        .collect();
    Ok(DataMounted {
        file: r["file"].as_str().unwrap_or_default().to_owned(),
        mounted_at,
        refused: r["attach_error"].as_str().map(explain),
    })
}

/// `vdrive data-unmount ID`.
pub fn data_unmount(id: u32) -> Result<String> {
    run_json(&["data-unmount".into(), id.to_string()])?;
    Ok(format!("Data view {id} removed"))
}

/// Start the daemon (it brings back the drives of the last session).
pub fn daemon_start() -> Result<String> {
    drivesalvage::vdrive_os::ensure_daemon()
        .map(|n| n.unwrap_or_else(|| "The vdrive daemon is running".into()))
        .map_err(|e| explain(&e))
}

/// Stop the daemon: the drives leave the system and come back at its next
/// start.
pub fn daemon_stop() -> Result<String> {
    let d = drivesalvage::api::run(&["vdrive".into(), "daemon".into(), "--stop".into()]);
    if d.code == 0 {
        Ok(d.out.trim().to_owned())
    } else {
        Err(explain(&d.err))
    }
}

/// The systemd user unit's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Unit {
    pub installed: bool,
    pub enabled: bool,
    pub active: bool,
}

/// Interpret `systemctl --user is-enabled` / `is-active` answers.
pub fn parse_unit(is_enabled: &str, is_active: &str) -> Unit {
    let e = is_enabled.trim();
    Unit {
        // Anything else (not-found, no user manager to ask) is not installed.
        installed: matches!(
            e,
            "enabled"
                | "enabled-runtime"
                | "linked"
                | "linked-runtime"
                | "disabled"
                | "static"
                | "indirect"
                | "generated"
                | "transient"
                | "alias"
                | "masked"
                | "masked-runtime"
        ),
        enabled: matches!(e, "enabled" | "enabled-runtime" | "linked"),
        active: is_active.trim() == "active",
    }
}

fn systemctl(args: &[&str]) -> Result<String> {
    let out = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .map_err(|e| format!("cannot run systemctl: {e}"))?;
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    if s.trim().is_empty() {
        s = String::from_utf8_lossy(&out.stderr).into_owned();
    }
    Ok(s)
}

/// Ask systemd (read-only).
pub fn unit_status() -> Unit {
    let e = systemctl(&["is-enabled", UNIT]).unwrap_or_default();
    let a = systemctl(&["is-active", UNIT]).unwrap_or_default();
    parse_unit(&e, &a)
}

/// Enable (and start) or disable (and stop) the unit for this user.
pub fn set_unit(enable: bool) -> Result<Unit> {
    let out = Command::new("systemctl")
        .args([
            "--user",
            if enable { "enable" } else { "disable" },
            "--now",
            UNIT,
        ])
        .output()
        .map_err(|e| format!("cannot run systemctl: {e}"))?;
    if !out.status.success() {
        return Err(crate::human::error(
            String::from_utf8_lossy(&out.stderr).trim(),
        ));
    }
    Ok(unit_status())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lists_parse_and_hostile_lists_do_not_panic() {
        let v = json!({"daemon": true, "drives": [
            {"drive": 0, "address": "7:0:0:0", "block": "/dev/sr1", "generic": "/dev/sg3",
             "spec": {"image": "/x/disc.iso", "vendor": "DSTEST"}, "tray_open": false, "ready": true,
             "locked": true, "media": "DVD-ROM", "capacity": 1065, "replay": "map (2 bad ranges)"},
            {"drive": 1, "spec": {"image": "/gone.cue", "vendor": "DRVSALV"}, "error": "cannot open /gone.cue"},
            {"drive": 2, "address": "7:0:1:0", "spec": {"image": "/y.iso"}, "tray_open": true}
        ], "data": [
            {"id": 0, "file": "/run/user/1000/drivesalvage/data/0/disc-track01.iso",
             "spec": {"source": {"image": "/x/disc.cue"}}, "track": {"track": 1, "first_lba": 0, "sectors": 300},
             "attached": [{"device": "/dev/loop7", "mounted_at": ["/media/u/DISC"]}]}
        ]});
        let s = parse_status(&v);
        assert!(s.daemon);
        assert_eq!(s.drives.len(), 3);
        assert_eq!(
            s.drives[0].state,
            "DVD-ROM ready, 1065 sectors, in use (tray locked)"
        );
        assert_eq!(s.drives[0].block.as_deref(), Some("/dev/sr1"));
        assert_eq!(s.drives[1].state, "not running");
        assert_eq!(s.drives[1].error.as_deref(), Some("cannot open /gone.cue"));
        assert_eq!(s.drives[2].state, "tray open");
        assert_eq!(s.views[0].track, "track 1, 300 sectors");
        assert_eq!(
            s.views[0].attached,
            vec![("/dev/loop7".into(), vec!["/media/u/DISC".into()])]
        );
        for bad in [
            json!(null),
            json!([1]),
            json!({"drives": {"a": 1}, "data": [null, 5]}),
            json!({"drives": [[]]}),
        ] {
            let _ = parse_status(&bad);
        }
    }

    #[test]
    fn arguments_and_replay_default_off() {
        let s = Source::for_app("/b/disc.dsr".into(), false, None);
        assert_eq!(
            mount_args(&s, None),
            ["mount", "/b/disc.dsr", "--no-replay"]
        );
        let s = Source::for_app("/b/disc.dsr".into(), true, None);
        assert_eq!(
            mount_args(&s, Some("DSTEST")),
            ["mount", "/b/disc.dsr", "--vendor", "DSTEST"]
        );
        let s = Source::for_app("/b/d.iso".into(), true, Some("/b/d.map".into()));
        assert_eq!(s.args(), ["/b/d.iso", "--replay", "/b/d.map"]);
        let s = Source::for_app("/b/d.iso".into(), false, Some("/b/d.map".into()));
        assert_eq!(s.args(), ["/b/d.iso"]);
    }

    #[test]
    fn errors_and_unit_states_read_well() {
        assert!(explain("/dev/vhba_ctl does not exist")
            .starts_with("The vhba kernel module is missing"));
        assert!(explain("udisks refused the loop device: Not authorized").contains("polkit"));
        let long = explain("udisks refused to set up a loop device: polkit allows it only for the active local session (run it from there). udisks said: NotAuthorized");
        assert!(
            long.ends_with("Details: udisks said: NotAuthorized"),
            "{long}"
        );
        assert!(explain("drive 0's disc is mounted at /media/x").contains("Unmount it"));
        let u = parse_unit("not-found\n", "inactive\n");
        assert!(!u.installed && !u.enabled && !u.active);
        let u = parse_unit("enabled\n", "active\n");
        assert!(u.installed && u.enabled && u.active);
        let u = parse_unit("disabled", "inactive");
        assert!(u.installed && !u.enabled);
        let u = parse_unit("Failed to connect to bus: No medium found", "");
        assert!(!u.installed);
    }
}
