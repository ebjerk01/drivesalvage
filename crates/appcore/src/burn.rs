// SPDX-License-Identifier: GPL-3.0-or-later
//! Burning discs (`drivesalvage burn`, docs/BURN.md) and writing images to
//! USB sticks (`drivesalvage write-image`, docs/WRITE-IMAGE.md) from the app.
//!
//! The dry run is the default and runs in-process: the drive is opened
//! read-only (burn) or not at all (write-image checks read sysfs). The
//! write needs the Writing setting (off by default) and the identity the
//! dry run printed, typed by the user; it then runs as a child process of
//! this program (`<exe> burn|write-image ... --write --confirm ID
//! --progress jsonl`), so the command's own signal handling stops it
//! cleanly between writes (SIGINT on Cancel) and the window never holds a
//! writable descriptor.
//!
//! Provenance: original code over the CLI library.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{json, Value};

use crate::{human, jobs, Result, Update};

/// What to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// An image or folder to an optical disc.
    Disc {
        device: PathBuf,
        source: PathBuf,
        /// Test write: nothing is recorded (CD-R/RW, DVD-R/RW).
        simulate: bool,
        /// Allow blanking or overwriting a rewritable disc that holds data.
        erase: bool,
        /// Leave the disc appendable.
        multisession: bool,
        /// Read back and compare (default).
        verify: bool,
        /// `--speed max|Nx|Nk`; `None`: the drive's choice.
        speed: Option<String>,
        /// `--write-offset N|auto` (audio tracks); `None`: no correction.
        write_offset: Option<String>,
    },
    /// An image to a USB stick or memory card.
    Usb {
        image: PathBuf,
        target: PathBuf,
        /// Unmount its mounted partitions after the confirmation.
        unmount: bool,
        verify: bool,
    },
}

impl Request {
    pub fn command(&self) -> &'static str {
        match self {
            Request::Disc { .. } => "burn",
            Request::Usb { .. } => "write-image",
        }
    }

    /// The command line (without the program name); `confirm` adds
    /// `--write --confirm ID`.
    pub fn args(&self, confirm: Option<&str>) -> Vec<String> {
        let s = |p: &Path| p.to_string_lossy().into_owned();
        let mut a: Vec<String> = match self {
            Request::Disc {
                device,
                source,
                simulate,
                erase,
                multisession,
                verify,
                speed,
                write_offset,
            } => {
                let mut a = vec!["burn".into(), s(device), s(source)];
                if let Some(v) = speed.as_deref().filter(|v| !v.trim().is_empty()) {
                    a.extend(["--speed".into(), v.trim().to_owned()]);
                }
                if let Some(v) = write_offset.as_deref().filter(|v| !v.trim().is_empty()) {
                    a.extend(["--write-offset".into(), v.trim().to_owned()]);
                }
                for (on, flag) in [
                    (*simulate, "--simulate"),
                    (*erase, "--erase"),
                    (*multisession, "--multisession"),
                    (!*verify, "--no-verify"),
                ] {
                    if on {
                        a.push(flag.into());
                    }
                }
                a
            }
            Request::Usb {
                image,
                target,
                unmount,
                verify,
            } => {
                let mut a = vec!["write-image".into(), s(image), "--to".into(), s(target)];
                if *unmount {
                    a.push("--unmount".into());
                }
                if !*verify {
                    a.push("--no-verify".into());
                }
                a
            }
        };
        if let Some(id) = confirm {
            a.extend(["--write".into(), "--confirm".into(), id.into()]);
        }
        a
    }
}

/// The dry run's answer.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Plan {
    /// Nothing refused: the write may be confirmed.
    pub ok: bool,
    /// What the user types to confirm.
    pub identity: Option<String>,
    /// The target in words.
    pub target: String,
    /// What would be written, line by line.
    pub lines: Vec<String>,
    /// Checks: (passed, warning, name and detail).
    pub checks: Vec<(bool, bool, String)>,
    /// The disc holds data: the write needs "Erase".
    pub needs_erase: bool,
    /// Why it was refused.
    pub error: Option<String>,
    /// What a write to a disk (a USB stick) destroys: shown as a warning
    /// of its own, not as one line among the others.
    pub overwrite: Option<Overwrite>,
}

/// The part of a disk a write overwrites.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Overwrite {
    /// "/dev/sdb".
    pub device: String,
    /// "DSTEST Stick".
    pub name: String,
    /// The whole disk.
    pub size_bytes: u64,
    /// Written from the start of the disk; what was there is lost.
    pub write_bytes: u64,
}

fn str_of<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or_default()
}

/// A `burn --json` dry-run report in words.
pub fn burn_plan(v: &Value) -> Plan {
    let mut p = Plan {
        identity: v["identity"].as_str().map(str::to_owned),
        error: v["error"].as_str().map(str::to_owned),
        ..Plan::default()
    };
    let d = &v["drive"];
    if d.is_object() {
        let medium = p
            .identity
            .as_deref()
            .and_then(|i| i.rsplit_once(':'))
            .map_or("disc", |x| x.1);
        let state = match (d["disc_status"].as_u64(), d["formatted"].as_bool()) {
            (Some(0), _) => "blank".to_string(),
            (Some(1), _) => format!("appendable, {} session(s) written", sessions_written(d)),
            (Some(2), _) => "finalized: nothing more can be written".into(),
            (Some(3), Some(false)) => "rewritable, unformatted".into(),
            (Some(3), _) if d["holds_data"] == true => "rewritable, holds data".into(),
            (Some(3), _) => "rewritable, empty".into(),
            _ => "no disc".into(),
        };
        p.target = format!(
            "{} {} · {medium}, {state}",
            str_of(d, "vendor").trim(),
            str_of(d, "product").trim()
        );
        let free = d["free_blocks"].as_u64().unwrap_or(0);
        if free > 0 && !v["plan"].is_object() {
            p.lines
                .push(format!("{} free on the disc", data_size(free)));
        }
    }
    for t in v["program"]["tracks"].as_array().into_iter().flatten() {
        let kind = t["kind"].as_str().unwrap_or("data").to_lowercase();
        let blocks = t["blocks"].as_u64().unwrap_or(0);
        let mut l = format!(
            "Track {}: {kind}, {} ({blocks} blocks)",
            t["number"].as_u64().unwrap_or(0),
            if kind == "audio" {
                human::duration(blocks as f64 / 75.0)
            } else {
                data_size(blocks)
            },
        );
        if let Some(title) = t["title"].as_str() {
            l.push_str(&format!(" · “{title}”"));
        }
        p.lines.push(l);
    }
    let pl = &v["plan"];
    if pl.is_object() {
        let (write, free) = (
            pl["write_blocks"].as_u64().unwrap_or(0),
            pl["free_blocks"].as_u64().unwrap_or(0),
        );
        let mut l = format!(
            "Write {} of {} free ({write} of {free} blocks), {}",
            data_size(write),
            data_size(free),
            strategy(pl["strategy"].as_str().unwrap_or(""))
        );
        if pl["simulate"] == true {
            l.push_str(" · test write only: nothing is recorded");
        }
        if pl["cdtext"] == true {
            l.push_str(" · with CD-TEXT");
        }
        p.lines.push(l);
        p.lines.push(
            match pl["close"].as_str().unwrap_or("") {
                "multisession" => "The disc stays appendable: more can be added later",
                "no_close" => "The session stays open",
                _ => "The disc is finalized: nothing can be added later",
            }
            .to_string(),
        );
        for n in pl["notes"].as_array().into_iter().flatten() {
            if let Some(n) = n.as_str() {
                p.lines.push(n.to_owned());
            }
        }
    }
    if let Some(e) = &p.error {
        if e.contains("--erase") {
            p.needs_erase = true;
        }
    }
    p.ok = p.error.is_none() && p.identity.is_some() && pl.is_object();
    p
}

/// The sessions on a disc that hold data: READ DISC INFORMATION counts the
/// empty session an appendable disc ends with (last session state 0).
fn sessions_written(d: &Value) -> u64 {
    let n = d["sessions"].as_u64().unwrap_or(0);
    if d["last_session_state"].as_u64() == Some(0) {
        n.saturating_sub(1)
    } else {
        n
    }
}

/// The size of `blocks` 2048-byte blocks in words.
fn data_size(blocks: u64) -> String {
    human::bytes(blocks.saturating_mul(2048))
}

/// A burn strategy (`plan.strategy`) in words.
fn strategy(s: &str) -> String {
    match s {
        "cd_tao" => "track at once".into(),
        "cd_sao" => "session at once".into(),
        "dvd_incremental" => "incremental".into(),
        "dvd_dao" => "disc at once".into(),
        "sequential" => "sequential".into(),
        "random" => "overwriting in place".into(),
        o => o.replace('_', " "),
    }
}

/// A burn phase (`progress.phase`) in words.
fn phase_words(p: &str) -> String {
    match p {
        "blank" => "Erasing".into(),
        "format" => "Formatting".into(),
        "calibrate" => "Calibrating the laser".into(),
        "cue sheet" => "Sending the track layout".into(),
        "lead-in" => "Writing the lead-in".into(),
        "write" => "Writing".into(),
        "reserve" => "Reserving the track".into(),
        "close" => "Closing".into(),
        "verify" => "Reading back and comparing".into(),
        o => {
            let mut t = o.to_owned();
            if let Some(c) = t.get(..1) {
                t = c.to_uppercase() + &t[1..];
            }
            t
        }
    }
}

/// A `write-image --json` dry-run report in words.
pub fn usb_plan(v: &Value) -> Plan {
    let pl = &v["plan"];
    let id = &pl["identity"];
    let mut p = Plan {
        identity: id["token"].as_str().map(str::to_owned),
        error: v["error"].as_str().map(str::to_owned),
        ..Plan::default()
    };
    if id.is_object() {
        let name = format!(
            "{} {}",
            str_of(id, "vendor").trim(),
            str_of(id, "model").trim()
        );
        p.target = format!(
            "{} ({}) · {}{}",
            name.trim(),
            str_of(id, "device"),
            human::bytes(id["size_bytes"].as_u64().unwrap_or(0)),
            if id["usb"] == true { ", USB" } else { "" }
        );
    }
    let write = pl["write_bytes"].as_u64().unwrap_or(0);
    if write > 0 {
        p.overwrite = Some(Overwrite {
            device: str_of(id, "device").to_owned(),
            name: format!(
                "{} {}",
                str_of(id, "vendor").trim(),
                str_of(id, "model").trim()
            )
            .trim()
            .to_owned(),
            size_bytes: id["size_bytes"].as_u64().unwrap_or(0),
            write_bytes: write,
        });
        let left = pl["leftover_bytes"].as_u64().unwrap_or(0);
        if left > 0 {
            p.lines.push(format!(
                "The {} after it are left as they are",
                human::bytes(left)
            ));
        }
    }
    let mut failed = false;
    for c in pl["checks"].as_array().into_iter().flatten() {
        let st = str_of(c, "status");
        failed |= st == "fail";
        p.checks.push((
            st != "fail",
            st == "warn",
            format!("{}: {}", str_of(c, "name"), str_of(c, "detail")),
        ));
    }
    if p.error.is_none() && failed {
        p.error = Some("Some checks failed: nothing can be written to this disk".into());
    }
    p.ok = p.error.is_none() && p.identity.is_some();
    p
}

/// The dry run: plan and checks, nothing written.
pub fn dry_run(r: &Request) -> Result<Plan> {
    let mut a = r.args(None);
    a.push("--json".into());
    let d = drivesalvage::api::run(&a);
    let v: Value = serde_json::from_str(&d.out).map_err(|_| {
        let e = d.err.trim();
        if e.is_empty() {
            format!("{} gave no report", r.command())
        } else {
            e.to_owned()
        }
    })?;
    Ok(match r {
        Request::Disc { .. } => burn_plan(&v),
        Request::Usb { .. } => usb_plan(&v),
    })
}

/// The drive database's write offset (samples) for an optical drive and
/// the name of the entry it matched; `None` when the drive is not in the
/// database or the entry has no write offset (no device I/O).
pub fn db_write_offset(vendor: &str, product: &str) -> Option<(i32, String)> {
    let (_, w, name) = drivesalvage::burn::db_offsets(vendor, product)?;
    Some((w?, name))
}

/// Whether the typed confirmation matches (surrounding spaces ignored, as
/// the command does).
pub fn confirmed(identity: &str, typed: &str) -> bool {
    !identity.is_empty() && typed.trim() == identity
}

/// One progress line of the child in words, and the fraction when known.
pub fn progress(line: &Value) -> Option<(Option<f64>, String)> {
    let p = &line["progress"];
    if p.is_null() {
        return None;
    }
    // burn: {"event":"phase"|"progress"|"note", ...}
    if let Some(ev) = p["event"].as_str() {
        let phase = str_of(p, "phase");
        let words = phase_words(phase);
        return Some(match ev {
            "progress" => {
                let (d, t) = (
                    p["done"].as_u64().unwrap_or(0),
                    p["total"].as_u64().unwrap_or(0),
                );
                let f = (t > 0).then_some(d as f64 / t as f64);
                let pct = f.map_or(String::new(), |f| format!(" ({:.0} %)", f * 100.0));
                // Blank, format and close count in 1/65536 of the whole.
                if matches!(phase, "blank" | "format" | "close") {
                    (f, format!("{words}{pct}"))
                } else {
                    (f, format!("{words}: {d} of {t} blocks{pct}"))
                }
            }
            "phase" => (None, format!("{words}: {}", str_of(p, "detail"))),
            _ => (None, str_of(p, "message").to_owned()),
        });
    }
    // write-image: {"phase":"write"|"flush"|"verify","done_bytes",...}
    let (d, t) = (
        p["done_bytes"].as_u64().unwrap_or(0),
        p["total_bytes"].as_u64().unwrap_or(0),
    );
    let what = match str_of(p, "phase") {
        "write" => "Writing",
        "flush" => "Flushing the disk's cache",
        "verify" => "Reading back and comparing",
        _ => "Working",
    };
    Some((
        (t > 0).then_some(d as f64 / t as f64),
        format!(
            "{what}: {} of {} ({}/s)",
            human::bytes(d),
            human::bytes(t),
            human::bytes(p["rate_bps"].as_u64().unwrap_or(0))
        ),
    ))
}

/// What a write job reports.
#[derive(Debug, Clone)]
pub struct Written {
    /// Written (and verified, when asked).
    pub ok: bool,
    /// Stopped by Cancel (a signal) before the end.
    pub stopped: bool,
    pub verdict: String,
    /// The command's final report.
    pub result: Value,
}

/// The verdict of the final report.
pub fn verdict(command: &str, code: i32, v: &Value) -> (bool, String) {
    if let Some(e) = v["error"].as_str() {
        return (false, human::error(e));
    }
    let text = if command == "burn" {
        burn_words(v).unwrap_or_else(|| v["result"].as_str().unwrap_or("finished").to_owned())
    } else {
        v["state"].as_str().unwrap_or("finished").to_owned()
    };
    let mut t = text;
    if let Some(c) = t.get(..1) {
        t = c.to_uppercase() + &t[1..];
    }
    (code == 0, t)
}

/// Whether a final report says the write was stopped (Cancel).
pub fn stopped(v: &Value) -> bool {
    !v["signal"].is_null() || v["outcome"]["cancelled"] == true
}

/// A `burn` final report in plain words: what happened, the read-back, and
/// the state the disc is in now. `None` without an outcome.
fn burn_words(v: &Value) -> Option<String> {
    let o = &v["outcome"];
    if !o.is_object() {
        return None;
    }
    let medium = o["plan"]["medium"]
        .as_str()
        .or(v["drive"]["medium"].as_str())
        .unwrap_or("disc")
        .to_uppercase();
    let written = o["blocks_written"].as_u64().unwrap_or(0);
    let total = o["plan"]["write_blocks"].as_u64().unwrap_or(0);
    let mut t = if o["simulated"] == true {
        "Test write finished: nothing was recorded.".to_string()
    } else if o["completed"] == true {
        let vr = &v["verify"];
        if vr.is_null() {
            format!("Burned {} (not read back).", data_size(written))
        } else if vr["ok"] == true {
            format!(
                "Burned {} and read back: every block matches the source.",
                data_size(written)
            )
        } else {
            let sum = |k: &str| -> u64 {
                vr["tracks"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|x| x[k].as_u64().unwrap_or(0))
                    .sum()
            };
            format!(
                "Burned, but the disc does not match the source: {} blocks differ, {} cannot be read.",
                sum("mismatched"),
                sum("unreadable")
            )
        }
    } else {
        let pct = if total > 0 {
            format!(" ({:.0} %)", written as f64 * 100.0 / total as f64)
        } else {
            String::new()
        };
        let what = if stopped(v) { "Stopped" } else { "Failed" };
        let mut s = format!(
            "{what} after {} of {}{pct}.",
            data_size(written),
            data_size(total)
        );
        if written > 0 {
            s.push_str(" The files written so far are incomplete.");
        }
        s
    };
    let d = &o["disc"];
    let state = match d["disc_status"].as_u64() {
        Some(0) => Some("blank".to_string()),
        Some(1) => Some(format!(
            "appendable: more can be added later ({} session(s) written)",
            sessions_written(d)
        )),
        Some(2) => Some("finalized: nothing more can be written".into()),
        Some(3) => Some("rewritable".into()),
        _ => None,
    };
    match state {
        Some(s) if o["simulated"] != true || s != "blank" => {
            t.push_str(&format!(" The {medium} is now {s}."));
        }
        Some(_) => {}
        None => {
            if let Some(desc) = d["description"].as_str() {
                t.push_str(&format!(" Disc: {desc}."));
            }
        }
    }
    Some(t)
}

/// The program that runs the write (this app; `DRIVESALVAGE_UI_CLI` for
/// tests).
pub fn program() -> Result<PathBuf> {
    match std::env::var_os("DRIVESALVAGE_UI_CLI") {
        Some(p) => Ok(PathBuf::from(p)),
        None => std::env::current_exe().map_err(|e| e.to_string()),
    }
}

/// The confirmed write, as a job. `allowed` is the Writing setting; the
/// identity is checked here once more and again by the command.
pub fn write(
    r: &Request,
    identity: &str,
    typed: &str,
    allowed: bool,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<Written> {
    write_with(&program()?, r, identity, typed, allowed, stop, update)
}

/// [`write`] with the program that runs the command.
#[allow(clippy::too_many_arguments)]
fn write_with(
    exe: &Path,
    r: &Request,
    identity: &str,
    typed: &str,
    allowed: bool,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<Written> {
    if !allowed {
        return Err("Writing is off in Settings: nothing written".into());
    }
    if !confirmed(identity, typed) {
        return Err(format!(
            "The typed text does not match {identity}: nothing written"
        ));
    }
    let folder = jobs::state_job_folder(r.command())?;
    let label = match r {
        Request::Disc { device, .. } => device.display().to_string(),
        Request::Usb { target, .. } => target.display().to_string(),
    };
    let mut argv = r.args(Some(identity));
    argv.extend(["--progress".into(), "jsonl".into()]);
    jobs::run(
        r.command(),
        &label,
        &folder,
        json!({"args": argv, "identity": identity}),
        stop,
        update,
        |c| {
            let name = if r.command() == "burn" {
                "Burn"
            } else {
                "Write image"
            };
            let t = c.step(name, &argv)?;
            let mut child = Command::new(exe)
                .args(&argv)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("cannot start {}: {e}", exe.display()))?;
            let pid = child.id();
            let stderr = child.stderr.take();
            let stdout = child.stdout.take();
            let done = AtomicBool::new(false);
            let stop = c.stop;
            let mut result = Value::Null;
            let (status, err) = std::thread::scope(|sc| {
                // Cancel: SIGINT, which the command handles between writes.
                sc.spawn(|| {
                    let mut sent = false;
                    while !done.load(Ordering::Relaxed) {
                        if stop.load(Ordering::Relaxed) && !sent {
                            let _ = Command::new("kill")
                                .args(["-INT", &pid.to_string()])
                                .status();
                            sent = true;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                });
                let err_reader = sc.spawn(move || {
                    let mut s = String::new();
                    if let Some(mut e) = stderr {
                        let _ = std::io::Read::read_to_string(&mut e, &mut s);
                    }
                    s
                });
                if let Some(out) = stdout {
                    for line in BufReader::new(out).lines() {
                        let Ok(line) = line else { break };
                        let Ok(v) = serde_json::from_str::<Value>(&line) else {
                            continue;
                        };
                        if v["type"] == "result" {
                            result = v;
                        } else if let Some((f, text)) = progress(&v) {
                            (c.update)(Update::Fraction(f, text));
                        }
                    }
                }
                let status = child.wait();
                done.store(true, Ordering::Relaxed);
                (status, err_reader.join().unwrap_or_default())
            });
            let status = status.map_err(|e| e.to_string())?;
            let code = status.code().unwrap_or(128 + 2);
            if result.is_null() {
                c.log("write-failed", json!({"code": code, "stderr": err}))?;
                return Err(human::error(err.trim()));
            }
            c.end(name, t, &result)?;
            let (ok, verdict) = verdict(r.command(), code, &result);
            Ok(Written {
                ok,
                stopped: stopped(&result),
                verdict,
                result,
            })
        },
        |w| w.verdict.clone(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_lines_and_confirmation() {
        let r = Request::Disc {
            device: "/dev/sr9".into(),
            source: "/x/a.iso".into(),
            simulate: true,
            erase: false,
            multisession: false,
            verify: true,
            speed: None,
            write_offset: None,
        };
        assert_eq!(r.args(None), ["burn", "/dev/sr9", "/x/a.iso", "--simulate"]);
        let mut r2 = r.clone();
        if let Request::Disc {
            speed,
            write_offset,
            ..
        } = &mut r2
        {
            *speed = Some("8x".into());
            *write_offset = Some("auto".into());
        }
        assert_eq!(
            r2.args(None),
            [
                "burn",
                "/dev/sr9",
                "/x/a.iso",
                "--speed",
                "8x",
                "--write-offset",
                "auto",
                "--simulate"
            ]
        );
        assert!(db_write_offset("NOSUCHVENDOR", "NO SUCH DRIVE").is_none());
        assert_eq!(
            r.args(Some("VR1:CD-R"))[4..],
            ["--write", "--confirm", "VR1:CD-R"]
        );
        let u = Request::Usb {
            image: "/x/a.iso".into(),
            target: "/dev/sdz".into(),
            unmount: true,
            verify: false,
        };
        assert_eq!(
            u.args(None),
            [
                "write-image",
                "/x/a.iso",
                "--to",
                "/dev/sdz",
                "--unmount",
                "--no-verify"
            ]
        );
        assert!(confirmed("VR1:CD-R", " VR1:CD-R \n"));
        assert!(!confirmed("VR1:CD-R", "VR1:CD-RW"));
        assert!(!confirmed("", ""));
        // Writing off, or a wrong confirmation: refused before anything runs.
        let stop = AtomicBool::new(false);
        let e = write(&r, "VR1:CD-R", "VR1:CD-R", false, &stop, &mut |_| {}).unwrap_err();
        assert!(e.contains("off in Settings"), "{e}");
        let e = write(&r, "VR1:CD-R", "VR1", true, &stop, &mut |_| {}).unwrap_err();
        assert!(e.contains("does not match"), "{e}");
    }

    #[test]
    fn dry_run_reports_in_words() {
        let v = json!({
            "identity": "VR0000000001:CD-R",
            "drive": {"vendor": "DSTEST", "product": "Recorder", "disc_status": 0, "free_blocks": 359_847},
            "program": {"tracks": [{"number": 1, "kind": "Data", "blocks": 180}]},
            "plan": {"strategy": "cd_tao", "write_blocks": 180, "free_blocks": 359_847,
                     "close": "finalize", "simulate": false, "cdtext": false, "notes": ["n1"]}
        });
        let p = burn_plan(&v);
        assert!(p.ok);
        assert_eq!(p.identity.as_deref(), Some("VR0000000001:CD-R"));
        assert_eq!(p.target, "DSTEST Recorder · CD-R, blank");
        assert!(p
            .lines
            .contains(&"Track 1: data, 368.6 kB (180 blocks)".to_string()));
        assert!(p.lines.contains(
            &"Write 368.6 kB of 737.0 MB free (180 of 359847 blocks), track at once".to_string()
        ));
        assert!(p
            .lines
            .contains(&"The disc is finalized: nothing can be added later".to_string()));
        assert!(p.lines.contains(&"n1".to_string()));
        let e = burn_plan(
            &json!({"identity": "X:DVD+RW", "error": "this erases the disc: add --erase"}),
        );
        assert!(!e.ok && e.needs_erase);

        let u = usb_plan(&json!({"plan": {
            "write_bytes": 1_048_576, "leftover_bytes": 0,
            "identity": {"device": "/dev/sdz", "vendor": "DSTEST", "model": "Stick", "size_bytes": 67_108_864, "usb": true, "token": "S1"},
            "checks": [{"name": "whole disk", "status": "pass", "detail": "sdz"},
                       {"name": "storage signatures", "status": "warn", "detail": "zfs"}]}}));
        assert!(u.ok);
        assert_eq!(u.identity.as_deref(), Some("S1"));
        // What is destroyed is its own field, not a line among the others.
        let o = u.overwrite.as_ref().unwrap();
        assert_eq!(
            (
                o.device.as_str(),
                o.name.as_str(),
                o.size_bytes,
                o.write_bytes
            ),
            ("/dev/sdz", "DSTEST Stick", 67_108_864, 1_048_576)
        );
        assert!(!u.lines.iter().any(|l| l.contains("overwritten")));
        assert!(
            u.target.starts_with("DSTEST Stick (/dev/sdz)"),
            "{}",
            u.target
        );
        assert_eq!(u.checks.len(), 2);
        assert!(u.checks[1].1);
        let bad = usb_plan(&json!({"plan": {"identity": {"token": "S1"},
            "checks": [{"name": "not a system disk", "status": "fail", "detail": "holds /"}]}}));
        assert!(!bad.ok && bad.error.is_some());
        // A device that does not exist: refused by the dry run, nothing opened.
        let p = dry_run(&Request::Usb {
            image: "/nonexistent/a.iso".into(),
            target: "/nonexistent/sdz".into(),
            unmount: false,
            verify: true,
        })
        .unwrap();
        assert!(!p.ok);
    }

    #[test]
    fn the_write_runs_as_a_child_and_stops_on_cancel() {
        let dir = std::env::temp_dir().join(format!("ds-ui-burn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // A stand-in for `<app> burn ...`: progress lines, then a result;
        // with SLOW in its arguments it waits for SIGINT like the command.
        let script = dir.join("fake-burn");
        std::fs::write(
            &script,
            r#"#!/bin/sh
case "$*" in *--write*--confirm\ VR1:CD-R*--progress\ jsonl*) ;; *) echo "bad args: $*" >&2; exit 2;; esac
trap 'echo "{\"type\":\"result\",\"error\":\"stopped by signal 2: the disc is appendable\",\"signal\":2}"; exit 130' INT
echo '{"type":"progress","progress":{"event":"phase","phase":"write","detail":"track 1"}}'
echo '{"type":"progress","progress":{"event":"progress","phase":"write","done":1,"total":4}}'
case "$*" in *SLOW*) i=0; while [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done;; esac
echo '{"type":"progress","progress":{"event":"progress","phase":"write","done":4,"total":4}}'
echo '{"type":"result","result":"finalized; verified: every block matches the source"}'
"#,
        )
        .unwrap();
        std::process::Command::new("chmod")
            .args(["+x", &script.to_string_lossy()])
            .status()
            .unwrap();
        let req = |src: &str| Request::Disc {
            device: "/dev/null-recorder".into(),
            source: src.into(),
            simulate: false,
            erase: false,
            multisession: false,
            verify: true,
            speed: None,
            write_offset: None,
        };
        let stop = AtomicBool::new(false);
        let mut fractions = Vec::new();
        let w = write_with(
            &script,
            &req("a.iso"),
            "VR1:CD-R",
            "VR1:CD-R",
            true,
            &stop,
            &mut |u| {
                if let Update::Fraction(Some(f), _) = u {
                    fractions.push(f);
                }
            },
        )
        .unwrap();
        assert!(w.ok, "{}", w.verdict);
        assert_eq!(
            w.verdict,
            "Finalized; verified: every block matches the source"
        );
        assert_eq!(fractions, [0.25, 1.0]);
        // Cancel while it writes: SIGINT, and the command's own report.
        let stop = AtomicBool::new(false);
        let t = std::time::Instant::now();
        let w = write_with(
            &script,
            &req("SLOW"),
            "VR1:CD-R",
            "VR1:CD-R",
            true,
            &stop,
            &mut |u| {
                if matches!(u, Update::Fraction(Some(_), _)) {
                    stop.store(true, Ordering::Relaxed);
                }
            },
        )
        .unwrap();
        assert!(!w.ok);
        assert!(w.verdict.contains("stopped by signal 2"), "{}", w.verdict);
        assert!(t.elapsed() < Duration::from_secs(5));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn progress_lines() {
        let (f, t) = progress(&json!({"type": "progress", "progress":
            {"event": "progress", "phase": "write", "done": 50, "total": 200}}))
        .unwrap();
        assert_eq!(f, Some(0.25));
        assert_eq!(t, "Writing: 50 of 200 blocks (25 %)");
        let (_, t) = progress(&json!({"type": "progress", "progress":
            {"event": "progress", "phase": "close", "done": 32768, "total": 65536}}))
        .unwrap();
        assert_eq!(t, "Closing (50 %)");
        let (f, t) = progress(&json!({"type": "progress", "progress":
            {"phase": "verify", "done_bytes": 1024, "total_bytes": 4096, "rate_bps": 0}}))
        .unwrap();
        assert_eq!(f, Some(0.25));
        assert!(t.starts_with("Reading back and comparing"), "{t}");
        assert!(progress(&json!({"type": "result"})).is_none());
        let (ok, v) = verdict(
            "burn",
            0,
            &json!({"result": "finalized; verified: every block matches the source"}),
        );
        assert!(ok && v.starts_with("Finalized"), "{v}");
        // With the outcome: plain words, and Cancel told apart from failure.
        let done = json!({"result": "burn completed: ...",
            "outcome": {"completed": true, "cancelled": false, "simulated": false, "blocks_written": 2138,
                "plan": {"medium": "cd-r", "write_blocks": 2138},
                "disc": {"disc_status": 2, "sessions": 1}},
            "verify": {"ok": true, "tracks": []}});
        let (ok, v) = verdict("burn", 0, &done);
        assert!(ok && !stopped(&done));
        assert_eq!(
            v,
            "Burned 4.4 MB and read back: every block matches the source. \
             The CD-R is now finalized: nothing more can be written."
        );
        let cancelled = json!({"signal": 2, "result": "burn stopped ...",
            "outcome": {"completed": false, "cancelled": true, "blocks_written": 30,
                "plan": {"medium": "cd-r", "write_blocks": 100},
                "disc": {"disc_status": 1, "sessions": 2, "last_session_state": 0}}});
        let (ok, v) = verdict("burn", 130, &cancelled);
        assert!(!ok && stopped(&cancelled));
        assert_eq!(
            v,
            "Stopped after 61.4 kB of 204.8 kB (30 %). The files written so far are incomplete. \
             The CD-R is now appendable: more can be added later (1 session(s) written)."
        );
        let bad = json!({"outcome": {"completed": true, "blocks_written": 10,
                "plan": {"medium": "dvd+r", "write_blocks": 10}, "disc": {"disc_status": 2}},
            "verify": {"ok": false, "tracks": [{"mismatched": 2, "unreadable": 1}]}});
        let (ok, v) = verdict("burn", 1, &bad);
        assert!(
            !ok && v.contains("2 blocks differ, 1 cannot be read"),
            "{v}"
        );
        let (ok, _) = verdict("write-image", 1, &json!({"error": "boom"}));
        assert!(!ok);
    }
}
