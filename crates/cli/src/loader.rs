// SPDX-License-Identifier: GPL-3.0-or-later
//! `drivesalvage loader`: robot disc loaders (docs/LOADER.md).
//!
//! Provenance: original code over the `drivesalvage-loader` crate.

use std::fmt::Write as _;
use std::path::PathBuf;

use drivesalvage_loader::program::ProgramLoader;
use drivesalvage_loader::sim::SimLoader;
use drivesalvage_loader::{self as loader, Disposition, Loader};
use serde_json::{json, Value};

use crate::{to_json, Done, TOOL, VERSION};

pub const HELP: &str = "\
drivesalvage loader: robot disc loaders

    drivesalvage loader list [--json]
    drivesalvage loader info|status [--loader SPEC] [--json]
    drivesalvage loader load|unload|reject --drive N [--loader SPEC] [--json]
    drivesalvage loader home|pause|resume|recover|abort [--loader SPEC] [--json]
    drivesalvage loader test [--loader SPEC] [--discs N] [--json]

SPEC is the loader to use (default sim):
    sim, sim:DRIVES:DISCS   a simulated loader (no hardware)
    program:PATH[#ROBOT]    a driver program that speaks the JSON contract in
                            docs/LOADER.md (write one for your robot)
    --sim-state FILE        keep the simulated loader's state in FILE, so
                            separate commands see the same robot

list   The simulated loader and the robots that the driver programs in
       ~/.config/drivesalvage/loaders/ and /usr/lib/drivesalvage/loaders/
       report (their `discover` operation).
load   Take a disc from the input into drive N; unload puts it in the output
       bin, reject in the reject bin.
test   Move N discs (default 3 simulated, 1 real) through drive 0 and out
       again, without reading them, and show each step.

drivesalvage has no built-in driver for any robot model: no vendor publishes
the protocols. See docs/LOADER.md to write one.";

fn usage(msg: impl Into<String>) -> Done {
    Done {
        out: String::new(),
        err: format!("{}\n\n{HELP}", msg.into()),
        code: 2,
    }
}

/// Parsed arguments.
#[derive(Debug, Clone, Default)]
pub struct LoaderArgs {
    pub op: String,
    pub spec: String,
    pub drive: Option<u32>,
    pub discs: Option<u32>,
    pub sim_state: Option<PathBuf>,
    pub json: bool,
}

const OPS: &[&str] = &[
    "list", "info", "status", "load", "unload", "reject", "home", "pause", "resume", "recover",
    "abort", "test",
];

pub fn parse(args: &[String]) -> Result<Option<LoaderArgs>, String> {
    let mut a = LoaderArgs {
        spec: "sim".into(),
        ..Default::default()
    };
    let mut it = args.iter();
    while let Some(w) = it.next() {
        let mut val = |f: &str| it.next().cloned().ok_or(format!("{f} needs a value"));
        match w.as_str() {
            "-h" | "--help" => return Ok(None),
            "--json" => a.json = true,
            "--loader" => a.spec = val("--loader")?,
            "--sim-state" => a.sim_state = Some(PathBuf::from(val("--sim-state")?)),
            "--drive" => {
                let v = val("--drive")?;
                a.drive = Some(
                    v.parse()
                        .map_err(|_| format!("--drive: '{v}' is not a number"))?,
                );
            }
            "--discs" => {
                let v = val("--discs")?;
                a.discs = Some(
                    v.parse()
                        .map_err(|_| format!("--discs: '{v}' is not a number"))?,
                );
            }
            s if s.starts_with('-') => return Err(format!("unknown option {s}")),
            s if a.op.is_empty() && OPS.contains(&s) => a.op = s.into(),
            s => return Err(format!("unexpected '{s}'")),
        }
    }
    if a.op.is_empty() {
        return Ok(None);
    }
    if matches!(a.op.as_str(), "load" | "unload" | "reject") && a.drive.is_none() {
        return Err(format!("loader {} needs --drive N", a.op));
    }
    if a.sim_state.is_some() && !a.spec.starts_with("sim") {
        return Err("--sim-state goes with a simulated loader".into());
    }
    Ok(Some(a))
}

fn open(a: &LoaderArgs) -> Result<Box<dyn Loader>, String> {
    match &a.sim_state {
        Some(p) => {
            let (d, n) = match a.spec.strip_prefix("sim:") {
                Some(r) => {
                    let mut it = r.split(':').map(|x| x.parse::<u32>().ok());
                    (
                        it.next().flatten().unwrap_or(1),
                        it.next().flatten().unwrap_or(5),
                    )
                }
                None => (1, 5),
            };
            Ok(Box::new(SimLoader::with_state(p, d.clamp(1, 16), n)?))
        }
        None => loader::open(&a.spec).map_err(|e| e.to_string()),
    }
}

fn envelope(op: &str, spec: &str, result: Value) -> String {
    to_json(&json!({
        "tool": TOOL, "version": VERSION, "command": format!("loader {op}"),
        "loader": spec, "result": result,
    }))
}

/// The folders searched for driver programs.
pub fn driver_dirs() -> Vec<PathBuf> {
    vec![
        drivesalvage_notify::config::dir().join("loaders"),
        PathBuf::from("/usr/lib/drivesalvage/loaders"),
    ]
}

fn drivers(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut v = Vec::new();
    for d in dirs {
        if let Ok(rd) = std::fs::read_dir(d) {
            for e in rd.flatten() {
                let p = e.path();
                #[cfg(unix)]
                let exec = {
                    use std::os::unix::fs::PermissionsExt;
                    p.metadata()
                        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                };
                #[cfg(not(unix))]
                let exec = p.is_file();
                if exec {
                    v.push(p);
                }
            }
        }
    }
    v.sort();
    v
}

fn list(dirs: &[PathBuf], json: bool) -> Done {
    let mut rows =
        vec![json!({"spec": "sim", "name": "Simulated loader", "model": "drivesalvage simulator"})];
    let mut problems = Vec::new();
    for p in drivers(dirs) {
        let path = p.display().to_string();
        match ProgramLoader::new(&path, None).and_then(|l| l.discover()) {
            Ok(robots) => {
                for r in robots {
                    rows.push(json!({"spec": format!("program:{path}#{}", r.id), "name": r.name, "model": r.model}));
                }
            }
            Err(e) => problems.push(json!({"driver": path, "error": e.to_string()})),
        }
    }
    if json {
        return Done::ok(envelope(
            "list",
            "",
            json!({"loaders": rows, "problems": problems}),
        ));
    }
    let mut s = String::new();
    for r in &rows {
        let _ = writeln!(
            s,
            "{:<40} {} {}",
            r["spec"].as_str().unwrap_or(""),
            r["name"].as_str().unwrap_or(""),
            r["model"]
                .as_str()
                .map(|m| format!("({m})"))
                .unwrap_or_default()
        );
    }
    for p in &problems {
        let _ = writeln!(
            s,
            "driver {}: {}",
            p["driver"].as_str().unwrap_or(""),
            p["error"].as_str().unwrap_or("")
        );
    }
    Done::ok(s)
}

/// `loader ...` (the words after `loader`).
pub fn run(args: &[String]) -> Done {
    run_in(args, &driver_dirs())
}

fn run_in(args: &[String], dirs: &[PathBuf]) -> Done {
    let a = match parse(args) {
        Ok(Some(a)) => a,
        Ok(None) => return Done::ok(HELP.into()),
        Err(e) => return usage(e),
    };
    if a.op == "list" {
        return list(dirs, a.json);
    }
    let mut l = match open(&a) {
        Ok(l) => l,
        Err(e) => return Done::fail(e),
    };
    let drive = a.drive.unwrap_or(0);
    let r: Result<(Value, String), loader::Error> = (|| {
        Ok(match a.op.as_str() {
            "info" => {
                let i = l.info()?;
                let mut s = format!("{} ({})\n", i.name, i.model);
                for d in &i.drives {
                    let _ = writeln!(
                        s,
                        "  drive {}: {} {}",
                        d.index,
                        d.name,
                        d.device.as_deref().unwrap_or("")
                    );
                }
                let _ = write!(s, "  can: {}", i.capabilities.join(", "));
                (serde_json::to_value(&i).unwrap_or_default(), s)
            }
            "status" => {
                let st = l.status()?;
                (
                    serde_json::to_value(&st).unwrap_or_default(),
                    status_text(&st),
                )
            }
            "test" => return Ok(self_test(l.as_mut(), &a)),
            op => {
                match op {
                    "load" => l.load(drive)?,
                    "unload" => l.unload(drive)?,
                    "reject" => l.reject(drive)?,
                    "home" => l.home()?,
                    "pause" => l.pause()?,
                    "resume" => l.resume()?,
                    "recover" => l.recover()?,
                    _ => l.abort()?,
                }
                (json!({"ok": true}), format!("{op}: done"))
            }
        })
    })();
    match r {
        Ok((v, text)) => Done::ok(if a.json {
            envelope(&a.op, &a.spec, v)
        } else {
            text
        }),
        Err(e) => {
            let mut d = Done::fail(e.to_string());
            if a.json {
                d.out = envelope(&a.op, &a.spec, json!({"ok": false, "error": e}));
            }
            d
        }
    }
}

fn status_text(st: &loader::Status) -> String {
    let n = |o: Option<u32>| o.map(|x| x.to_string()).unwrap_or_else(|| "?".into());
    let mut s = format!(
        "state {:?}; input {}, output {}, reject {}",
        st.state,
        n(st.input),
        n(st.output),
        n(st.reject)
    )
    .to_lowercase();
    for d in &st.drives {
        let _ = write!(
            s,
            "\n  drive {}: {}",
            d.index,
            match d.disc {
                Some(true) => "disc",
                Some(false) => "empty",
                None => "?",
            }
        );
    }
    if let Some(m) = &st.message {
        let _ = write!(s, "\n  {m}");
    }
    s
}

fn self_test(l: &mut dyn Loader, a: &LoaderArgs) -> (Value, String) {
    let mut steps: Vec<Value> = Vec::new();
    let mut text = String::new();
    let mut step = |name: &str, r: Result<String, loader::Error>| {
        let ok = r.is_ok();
        let detail = r.unwrap_or_else(|e| e.to_string());
        let _ = writeln!(
            text,
            "{:<8} {}  {detail}",
            name,
            if ok { "ok    " } else { "FAILED" }
        );
        steps.push(json!({"step": name, "ok": ok, "detail": detail}));
        ok
    };
    let caps = match l.info() {
        Ok(i) => {
            step(
                "info",
                Ok(format!("{}, {} drive(s)", i.name, i.drives.len())),
            );
            i.capabilities
        }
        Err(e) => {
            step("info", Err(e));
            Vec::new()
        }
    };
    if caps.iter().any(|c| c == "home") {
        step("home", l.home().map(|_| "at start position".into()));
    }
    step(
        "status",
        l.status().map(|s| status_text(&s).replace('\n', ";")),
    );
    let n = a
        .discs
        .unwrap_or(if a.spec.starts_with("sim") { 3 } else { 1 });
    let s = loader::run(l, 0, Some(n), &|| false, &mut || Disposition::Accept);
    let ok_run = s.error.is_none();
    step(
        "cycle",
        if ok_run {
            Ok(format!(
                "{} disc(s) through drive 0 ({})",
                s.accepted, s.ended
            ))
        } else {
            Err(loader::Error::Driver(format!(
                "after {} disc(s): {}",
                s.accepted,
                s.error.clone().unwrap_or_default()
            )))
        },
    );
    step(
        "status",
        l.status().map(|s| status_text(&s).replace('\n', ";")),
    );
    (json!({"steps": steps, "run": s}), text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;
    use std::path::Path;

    fn s(a: &[&str]) -> Vec<String> {
        a.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn simulated_loader_across_commands() {
        let t = TempDir::new("loader");
        let st = t.join("sim.json");
        let st = st.to_str().unwrap();
        let run = |a: &[&str]| {
            let mut v = s(a);
            v.extend(s(&["--loader", "sim:2:4", "--sim-state", st]));
            run_in(&v, &[t.path().to_owned()])
        };
        assert_eq!(run(&["load", "--drive", "1"]).code, 0);
        let r = run(&["status", "--json"]);
        let v: Value = serde_json::from_str(&r.out).unwrap();
        assert_eq!(v["result"]["input"], 3);
        assert_eq!(v["result"]["drives"][1]["disc"], true);
        assert_eq!(run(&["reject", "--drive", "1"]).code, 0);
        let r = run(&["unload", "--drive", "1", "--json"]);
        assert_eq!(r.code, 1);
        let v: Value = serde_json::from_str(&r.out).unwrap();
        assert_eq!(v["result"]["error"]["kind"], "no-disc");
        let r = run(&["test"]);
        assert_eq!(r.code, 0, "{}", r.err);
        assert!(
            r.out.contains("3 disc(s) through drive 0 (limit)"),
            "{}",
            r.out
        );
        assert!(run(&["info"]).out.contains("Simulated drive 1"));
        assert_eq!(run(&["load"]).code, 2);
        assert_eq!(run(&["fly"]).code, 2);
        let r = run_in(&s(&["list"]), &[Path::new("/no/such").to_owned()]);
        assert!(r.out.starts_with("sim "));
    }
}
