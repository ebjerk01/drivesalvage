// SPDX-License-Identifier: GPL-3.0-or-later
//! The shared job runner: every job the app runs gets a folder with its own
//! work log (`worklog.jsonl` + `worklog.txt`) and an entry in the app's job
//! index, records every command it runs and how it ended, and can be
//! cancelled between steps.
//!
//! Provenance: original code.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use serde_json::{json, Value};

use crate::{log, Result, Update};

/// Where the work logs of jobs without an output folder of their own go
/// (`XDG_STATE_HOME/drivesalvage/jobs/KIND-TIME`).
pub fn state_job_folder(kind: &str) -> Result<PathBuf> {
    // Tests never write into the user's state directory.
    let base = if cfg!(test) {
        remove_finished_test_job_folders();
        std::env::temp_dir().join(format!("ds-ui-test-jobs-{}", std::process::id()))
    } else {
        crate::xdg("XDG_STATE_HOME", ".local/state").join("jobs")
    };
    std::fs::create_dir_all(&base).map_err(|e| e.to_string())?;
    let name = format!("{kind}-{}", crate::clock::stamp_ms(&crate::clock::now()));
    // Two jobs of one kind can start in the same millisecond (a batch on
    // several drives, parallel tests): the later ones get -2, -3, ...
    for n in 1u32.. {
        let p = if n == 1 {
            base.join(&name)
        } else {
            base.join(format!("{name}-{n}"))
        };
        match std::fs::create_dir(&p) {
            Ok(()) => return Ok(p),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 1000 => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    unreachable!("the loop returns")
}

/// Test runs keep their job folders in `TMP/ds-ui-test-jobs-PID`; remove the
/// ones of test processes that have ended (/tmp can be RAM-backed), once per
/// process.
fn remove_finished_test_job_folders() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let Ok(rd) = std::fs::read_dir(std::env::temp_dir()) else {
            return;
        };
        for e in rd.flatten() {
            let name = e.file_name();
            let Some(pid) = name
                .to_str()
                .and_then(|n| n.strip_prefix("ds-ui-test-jobs-"))
                .and_then(|p| p.parse::<u32>().ok())
            else {
                continue;
            };
            if pid != std::process::id() && !Path::new(&format!("/proc/{pid}")).exists() {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    });
}

/// A running job, handed to the job's body.
pub struct Ctx<'a> {
    pub folder: PathBuf,
    pub stop: &'a AtomicBool,
    pub update: &'a mut dyn FnMut(Update),
}

impl Ctx<'_> {
    /// Whether the user asked to stop.
    pub fn cancelled(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Fail with "Cancelled" when the user asked to stop.
    pub fn check(&self) -> Result<()> {
        if self.cancelled() {
            Err("Cancelled".into())
        } else {
            Ok(())
        }
    }

    /// Record an event in the work log.
    pub fn log(&self, event: &str, data: Value) -> Result<()> {
        log(Some(&self.folder), event, data)
    }

    /// Show a step and log its start with the equivalent command line.
    pub fn step(&mut self, name: &str, argv: &[String]) -> Result<Instant> {
        self.check()?;
        (self.update)(Update::Step(name.into()));
        let mut command = vec!["drivesalvage".to_owned()];
        command.extend_from_slice(argv);
        self.log("step-start", json!({"step": name, "command": command}))?;
        Ok(Instant::now())
    }

    /// Log a step's end.
    pub fn end(&self, name: &str, t: Instant, result: &Value) -> Result<()> {
        self.log(
            "step-end",
            json!({"step": name, "seconds": t.elapsed().as_secs_f64(), "result": result}),
        )
    }

    /// Run a command through the CLI library as one step. `--json` is added;
    /// the parsed output is returned whatever the exit code (callers decide
    /// what a non-zero code means), unless the output is not JSON.
    pub fn cli(&mut self, name: &str, argv: &[String]) -> Result<(u8, Value)> {
        let mut a = argv.to_vec();
        if !a.iter().any(|x| x == "--json") {
            a.push("--json".into());
        }
        let t = self.step(name, &a)?;
        let d = drivesalvage::api::run(&a);
        let v: Value = serde_json::from_str(&d.out).map_err(|_| {
            let msg = if d.err.is_empty() { &d.out } else { &d.err };
            let _ = self.log("error", json!({"step": name, "error": msg, "code": d.code}));
            msg.trim().to_owned()
        })?;
        if !d.err.is_empty() {
            self.log("message", json!(d.err))?;
        }
        self.end(name, t, &json!({"code": d.code, "output": v}))?;
        Ok((d.code, v))
    }
}

/// What a job reports when it ends: its verdict for people, and whether it
/// lost anything (unreadable sectors, damaged files), so the work log can
/// tell "complete" from "finished with damage" (`worklog::End::Damaged`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Verdict {
    pub text: String,
    pub damaged: bool,
}

impl From<String> for Verdict {
    fn from(text: String) -> Verdict {
        Verdict {
            text,
            damaged: false,
        }
    }
}

impl From<(String, bool)> for Verdict {
    fn from((text, damaged): (String, bool)) -> Verdict {
        Verdict { text, damaged }
    }
}

/// Run `body` as a job of `kind` in `folder`: logs `job-start` (with `start`
/// data merged in), the body's steps, and `job-end` with the verdict (and
/// `"damaged": true` when it lost something) or the error; a panic becomes
/// an error. The verdict is what the job reports to the user.
#[allow(clippy::too_many_arguments)]
pub fn run<T, V: Into<Verdict>>(
    kind: &str,
    label: &str,
    folder: &Path,
    start: Value,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
    body: impl FnOnce(&mut Ctx<'_>) -> Result<T>,
    verdict: impl Fn(&T) -> V,
) -> Result<T> {
    let _active = crate::Active::set(folder);
    let mut data = json!({
        "kind": kind,
        "label": label,
        "version": env!("CARGO_PKG_VERSION"),
        "commit": option_env!("DRIVESALVAGE_GIT_COMMIT"),
    });
    if let (Some(d), Value::Object(extra)) = (data.as_object_mut(), start) {
        d.extend(extra);
    }
    log(Some(folder), "job-start", data)?;
    let mut ctx = Ctx {
        folder: folder.to_owned(),
        stop,
        update,
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(&mut ctx)))
        .unwrap_or_else(|_| Err("Internal error; see the work log".into()));
    let cancelled = stop.load(Ordering::Relaxed);
    let event = match &result {
        Ok(r) => {
            let v: Verdict = verdict(r).into();
            let mut e = json!({"kind": kind, "label": label, "result": v.text});
            if v.damaged {
                e["damaged"] = json!(true);
            }
            e
        }
        Err(e) => json!({"kind": kind, "label": label, "error": e, "cancelled": cancelled}),
    };
    if result.is_err() {
        log(Some(folder), "error", event.clone())?;
    }
    log(Some(folder), "job-end", event)?;
    result
}

#[cfg(test)]
mod tests {
    #[test]
    fn jobs_of_one_kind_in_the_same_millisecond_get_their_own_folders() {
        let kind = "same-ms-test";
        let folders: Vec<_> = (0..20)
            .map(|_| super::state_job_folder(kind).unwrap())
            .collect();
        let mut unique = folders.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), folders.len(), "{folders:?}");
        for f in &folders {
            std::fs::remove_dir(f).unwrap();
        }
    }

    use super::*;

    #[test]
    fn a_job_logs_its_steps_and_end() {
        let dir = std::env::temp_dir().join(format!("ds-ui-jobs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let stop = AtomicBool::new(false);
        let mut steps = Vec::new();
        let r = run(
            "test-job",
            "Label",
            &dir,
            json!({"extra": 1}),
            &stop,
            &mut |u| {
                if let Update::Step(s) = u {
                    steps.push(s)
                }
            },
            |c| {
                let (code, v) = c.cli("Version", &["--version".into()])?;
                assert_eq!(code, 0);
                assert!(v.is_object() || v.is_string() || v.is_null());
                Ok(7)
            },
            |n| format!("{n} things"),
        );
        // `--version --json` prints plain text: not JSON, so the step fails.
        assert!(r.is_err());
        let r = run(
            "test-job",
            "Label",
            &dir,
            json!({}),
            &stop,
            &mut |_| {},
            |c| {
                let (code, v) = c.cli(
                    "Map check",
                    &["map".into(), "check".into(), "/nonexistent".into()],
                )?;
                Ok((code, v))
            },
            |_| "ok".to_string(),
        );
        // `map check` has no JSON output either: an error with the message.
        assert!(r.is_err());
        let r = run(
            "test-job",
            "L",
            &dir,
            json!({}),
            &stop,
            &mut |_| {},
            |_| Ok(1),
            |_| "fine".to_string(),
        );
        assert_eq!(r, Ok(1));
        stop.store(true, Ordering::Relaxed);
        let r: Result<()> = run(
            "test-job",
            "L",
            &dir,
            json!({}),
            &stop,
            &mut |_| {},
            |c| {
                c.step("x", &[])?;
                Ok(())
            },
            |_| String::new(),
        );
        assert_eq!(r, Err("Cancelled".into()));
        let r: Result<()> = run(
            "test-job",
            "L",
            &dir,
            json!({}),
            &AtomicBool::new(false),
            &mut |_| {},
            |_| panic!("boom"),
            |_| String::new(),
        );
        assert!(r.unwrap_err().contains("Internal error"));
        let log = crate::worklog::load_worklog(&dir);
        assert!(log.iter().any(|l| l.event == "job-start"));
        assert_eq!(log.iter().filter(|l| l.event == "job-end").count(), 5);
        assert!(std::fs::read_to_string(dir.join("worklog.jsonl"))
            .unwrap()
            .contains("\"cancelled\":true"));
        assert_eq!(steps, vec!["Version".to_owned()]);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
