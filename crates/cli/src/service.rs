// SPDX-License-Identifier: GPL-3.0-or-later
//! `drivesalvage service`: the opt-in background service (docs/SERVICE.md).
//! Off by default: the package installs its systemd user unit but never
//! enables it; the app's "Keep archiving in the background" switch (or
//! `service enable`) does. While it runs it archives discs as they are
//! inserted into its drives, keeps a job queue across restarts, and answers
//! a local control API (docs/API.md) that the app and scripts use.
//!
//! Provenance: original code.

pub mod api;
pub mod client;
pub mod config;
pub mod daemon;
pub mod server;
pub mod systemd;
#[cfg(test)]
mod tests;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::{json, Value};

use crate::{to_json, Done, TOOL, VERSION};
use config::ServiceConfig;

pub const HELP: &str = "\
drivesalvage service: archive discs in the background (opt-in, off by default)

    drivesalvage service enable | disable
    drivesalvage service status [--json]
    drivesalvage service config [--json]
    drivesalvage service config set KEY VALUE
    drivesalvage service call CMD [JSON]
    drivesalvage service watch
    drivesalvage service run
    drivesalvage service library-check LIB on|off|status

enable starts the background service now and at every login (systemctl
--user enable --now drivesalvage-service.service); disable stops it and
turns it off. While it runs, a disc inserted into one of its drives starts
a batch into its library (`archive run` with its settings); the batch ends
when no new disc arrives for idle-minutes. The desktop app shows that batch
and controls it.

config set KEY VALUE (the service reads its settings before each batch):
    library DIR          the disc library (needed)
    drives all|DEV,DEV   the drives it watches (default: every optical drive)
    drive-vendor V       with drives all: only drives of this vendor
    preset NAME          a preset of the library for its batches
    idle-minutes N       end a batch when no new disc arrives for N minutes
                         (default 10)
    poll-seconds N       look for a new disc every N seconds (default 3)
    alerts on|off        send alerts (default on; the alert settings decide
                         which and where)
    names on|off         name audio CDs from MusicBrainz (online; default off)
    loader SPEC|none     a robot loader feeds the drives

call sends one request to the control API and prints the response, e.g.
`service call status`, `service call stop_drive '{\"drive\":\"/dev/sr1\"}'`.
watch prints the event stream (JSON Lines) until Ctrl-C. run is the service
itself (the systemd unit runs it; it stops on SIGTERM, and a batch it
stopped goes on at its next start).

library-check LIB on|off|status: the weekly bit-rot check of LIB (a
systemd user timer, off by default; see `archive check`).";

#[derive(Debug, Clone, PartialEq)]
enum Cmd {
    Run,
    Enable,
    Disable,
    Status { json: bool },
    Config { json: bool },
    ConfigSet { key: String, value: String },
    Call { cmd: String, args: Value },
    Watch,
    LibraryCheck { lib: PathBuf, what: String },
}

fn parse(args: &[String]) -> Result<Option<Cmd>, String> {
    let json = args.iter().any(|a| a == "--json");
    let words: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|a| *a != "--json")
        .collect();
    if words.iter().any(|w| matches!(*w, "-h" | "--help")) {
        return Ok(None);
    }
    Ok(Some(match words.as_slice() {
        [] | ["help"] => return Ok(None),
        ["run"] => Cmd::Run,
        ["enable"] => Cmd::Enable,
        ["disable"] => Cmd::Disable,
        ["status"] => Cmd::Status { json },
        ["config"] | ["config", "show"] => Cmd::Config { json },
        ["config", "set", key, value] => Cmd::ConfigSet {
            key: (*key).into(),
            value: (*value).into(),
        },
        ["config", "set", ..] => return Err("service config set: give KEY VALUE".into()),
        ["call", cmd] => Cmd::Call {
            cmd: (*cmd).into(),
            args: json!({}),
        },
        ["call", cmd, body] => Cmd::Call {
            cmd: (*cmd).into(),
            args: serde_json::from_str(body)
                .ok()
                .filter(Value::is_object)
                .ok_or("service call: the arguments are a JSON object")?,
        },
        ["watch"] => Cmd::Watch,
        ["library-check", lib, what @ ("on" | "off" | "status")] => Cmd::LibraryCheck {
            lib: PathBuf::from(lib),
            what: (*what).into(),
        },
        ["library-check", ..] => {
            return Err("service library-check: give LIB and on, off or status".into())
        }
        [w, ..] => return Err(format!("service: unknown command '{w}'")),
    }))
}

fn envelope(command: &str, result: Value) -> String {
    to_json(
        &json!({"tool": TOOL, "version": VERSION, "command": format!("service {command}"), "result": result}),
    )
}

/// `service ...` (the words after `service`).
pub fn run(args: &[String]) -> Done {
    let c = match parse(args) {
        Ok(Some(c)) => c,
        Ok(None) => return Done::ok(HELP.into()),
        Err(e) => {
            return Done {
                out: String::new(),
                err: format!("{e}\n\n{HELP}"),
                code: 2,
            }
        }
    };
    match exec(c) {
        Ok(d) => d,
        Err(e) => Done::fail(e),
    }
}

/// The library-check timer's state of `lib`: on or off.
pub fn library_check_on(lib: &Path) -> bool {
    systemd::library_check_on(lib)
}

/// Whether the background service runs (it answers on its socket).
pub fn is_running() -> bool {
    client::running(&config::socket())
}

/// "Keep archiving in the background" on: needs a library in the settings.
pub fn enable() -> Result<(), String> {
    let cfg = ServiceConfig::load(&config::config_file())?;
    if cfg.library.is_none() {
        return Err(
            "set the library first: drivesalvage service config set library DIR (the app does \
             this when you switch the service on)"
                .into(),
        );
    }
    systemd::set_background(true)
}

/// "Keep archiving in the background" off.
pub fn disable() -> Result<(), String> {
    systemd::set_background(false)
}

fn exec(c: Cmd) -> Result<Done, String> {
    let sock = config::socket();
    let timeout = Duration::from_secs(30);
    Ok(match c {
        Cmd::Run => serve(),
        Cmd::Enable => {
            enable()?;
            Done::ok(
                "The background service is on: it starts now and at every login. Turn it off \
                 with `drivesalvage service disable`."
                    .into(),
            )
        }
        Cmd::Disable => {
            disable()?;
            Done::ok("The background service is off.".into())
        }
        Cmd::Status { json } => {
            let (enabled, active) = systemd::unit_state(config::UNIT);
            let status = client::call(&sock, "status", json!({}), timeout).ok();
            if json {
                Done::ok(envelope(
                    "status",
                    json!({"running": status.is_some(), "unit": {"name": config::UNIT,
                           "enabled": enabled, "active": active}, "status": status}),
                ))
            } else {
                Done::ok(render_status(status.as_ref(), &enabled, &active))
            }
        }
        Cmd::Config { json } => {
            let p = config::config_file();
            let cfg = ServiceConfig::load(&p)?;
            if json {
                Done::ok(envelope(
                    "config",
                    serde_json::to_value(&cfg).unwrap_or_default(),
                ))
            } else {
                let v = serde_json::to_value(&cfg).unwrap_or_default();
                let mut o = format!("Settings ({}):\n", p.display());
                if let Value::Object(m) = v {
                    for (k, v) in m {
                        let _ = writeln!(o, "  {:<14} {v}", k.replace('_', "-"));
                    }
                }
                Done::ok(o)
            }
        }
        Cmd::ConfigSet { key, value } => {
            let p = config::config_file();
            let mut cfg = ServiceConfig::load(&p)?;
            cfg.set(&key, &value)?;
            cfg.save(&p)?;
            Done::ok(format!(
                "{key} set; the service uses it from its next batch."
            ))
        }
        Cmd::Call { cmd, args } => match client::call(&sock, &cmd, args, timeout) {
            Ok(v) => Done::ok(to_json(&v)),
            Err(e) => Done::fail(e.to_string()),
        },
        Cmd::Watch => {
            let stop = drivesalvage_image::signal::install()
                .map_err(|e| format!("cannot install the signal handlers: {e}"))?;
            let mut sub =
                client::subscribe(&sock, Duration::from_secs(60)).map_err(|e| e.to_string())?;
            while !stop.load(Ordering::SeqCst) {
                match sub.next_event() {
                    Some(v) => println!("{v}"),
                    None => break,
                }
            }
            Done::ok(String::new())
        }
        Cmd::LibraryCheck { lib, what } => {
            let lib = std::path::absolute(&lib).map_err(|e| e.to_string())?;
            match what.as_str() {
                "on" => {
                    systemd::set_library_check(&lib, true)?;
                    Done::ok(format!(
                        "The weekly library check of {} is on ({}).",
                        lib.display(),
                        systemd::library_check_timer(&lib)
                    ))
                }
                "off" => {
                    systemd::set_library_check(&lib, false)?;
                    Done::ok(format!(
                        "The weekly library check of {} is off.",
                        lib.display()
                    ))
                }
                _ => Done::ok(format!(
                    "The weekly library check of {} is {}.",
                    lib.display(),
                    if systemd::library_check_on(&lib) {
                        "on"
                    } else {
                        "off"
                    }
                )),
            }
        }
    })
}

fn render_status(s: Option<&Value>, enabled: &str, active: &str) -> String {
    let mut o = String::new();
    let Some(s) = s else {
        let _ = writeln!(
            o,
            "The background service is not running (unit {}: {enabled}, {active}).",
            config::UNIT
        );
        return o;
    };
    let _ = writeln!(
        o,
        "The background service is running (pid {}, since {}; unit: {enabled}).",
        s["pid"],
        s["started"].as_str().unwrap_or("?")
    );
    let _ = writeln!(
        o,
        "Library: {} · intake {} · alerts {} · names {}",
        s["library"].as_str().unwrap_or("(not set)"),
        s["intake"].as_str().unwrap_or("?"),
        if s["alerts"] == true { "on" } else { "off" },
        if s["names"] == true { "on" } else { "off" },
    );
    for d in s["drives"].as_array().into_iter().flatten() {
        let _ = writeln!(
            o,
            "  {}  {}{}{}",
            d["path"].as_str().unwrap_or("?"),
            d["state"].as_str().unwrap_or("?"),
            d["disc"]
                .as_str()
                .map(|x| format!(": {x}"))
                .unwrap_or_default(),
            d["step"]
                .as_str()
                .filter(|x| !x.is_empty())
                .map(|x| format!(" ({x})"))
                .unwrap_or_default(),
        );
    }
    if let Some(b) = s["batch"].as_object() {
        let _ = writeln!(
            o,
            "Batch {} ({}) running since {}",
            b["batch"].as_str().unwrap_or("?"),
            b["job"].as_str().unwrap_or("?"),
            b["started"].as_str().unwrap_or("?")
        );
    }
    let q = s["queue"].as_array().map_or(0, Vec::len);
    if q > 0 {
        let _ = writeln!(o, "{q} batch(es) waiting");
    }
    if let Some(r) = s["last_batch"].as_object() {
        let _ = writeln!(
            o,
            "Last batch {}: {} ({} discs)",
            r["batch"].as_str().unwrap_or("?"),
            r["reason"].as_str().unwrap_or("?"),
            r["discs"]
        );
    }
    o
}

/// `service run`: serves until SIGTERM/SIGINT/SIGHUP.
fn serve() -> Done {
    #[cfg(target_os = "linux")]
    {
        let stop = match drivesalvage_image::signal::install() {
            Ok(s) => s,
            Err(e) => return Done::fail(format!("cannot install the signal handlers: {e}")),
        };
        let cfg_path = config::config_file();
        let cfg = match ServiceConfig::load(&cfg_path) {
            Ok(c) => c,
            Err(e) => return Done::fail(e),
        };
        let sock = config::socket();
        let listener = match server::bind(&sock) {
            Ok(l) => l,
            Err(e) => return Done::fail(e),
        };
        let env = daemon::Env::linux();
        let log = env.log.clone();
        let svc = daemon::Service::new(env, Some(cfg_path), cfg);
        log(&format!(
            "listening on {} (pid {}, API version {})",
            sock.display(),
            std::process::id(),
            api::API_VERSION
        ));
        let threads = svc.start_threads();
        server::serve(&svc, &listener, stop, server::MAX_CLIENTS);
        log("stopping");
        svc.shutdown();
        for t in threads {
            let _ = t.join();
        }
        drop(listener);
        let _ = std::fs::remove_file(&sock);
        log("stopped");
        Done::ok(String::new())
    }
    #[cfg(not(target_os = "linux"))]
    {
        Done::fail("the background service needs Linux")
    }
}
