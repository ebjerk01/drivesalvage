// SPDX-License-Identifier: GPL-3.0-or-later
//! The external driver program: one process per operation, a JSON request
//! on standard input, a JSON response on standard output, and an exit code
//! (docs/LOADER.md, "Driver contract").
//!
//! Provenance: original code; the contract is our own (docs/LOADER.md).
//! JSON per RFC 8259.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{Error, Info, Loader, Result, Status, CONTRACT};

/// Largest response accepted.
pub const MAX_OUTPUT: usize = 1 << 20;

/// A robot a driver reports in `discover`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Robot {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub model: String,
}

/// A loader behind a driver program.
#[derive(Debug, Clone)]
pub struct ProgramLoader {
    pub program: PathBuf,
    /// The robot (from `discover`), when the driver serves several.
    pub robot: Option<String>,
    /// Time limit for a move (load, unload, reject, home, recover).
    pub move_timeout: Duration,
    /// Time limit for the other operations.
    pub timeout: Duration,
}

impl ProgramLoader {
    pub fn new(program: &str, robot: Option<String>) -> Result<ProgramLoader> {
        let p = PathBuf::from(program);
        if !p.is_file() {
            return Err(Error::NotFound(format!("loader driver program {program}")));
        }
        Ok(ProgramLoader {
            program: p,
            robot,
            move_timeout: Duration::from_secs(180),
            timeout: Duration::from_secs(30),
        })
    }

    /// Sends one request; returns the response object of a success.
    pub fn call(&self, op: &str, drive: Option<u32>) -> Result<Value> {
        let mut req = json!({"contract": CONTRACT, "op": op});
        if let Some(r) = &self.robot {
            req["robot"] = r.clone().into();
        }
        if let Some(d) = drive {
            req["drive"] = d.into();
        }
        let limit = match op {
            "load" | "unload" | "reject" | "home" | "recover" => self.move_timeout,
            _ => self.timeout,
        };
        let (code, out, err) = exec(&self.program, &req.to_string(), limit)?;
        parse_response(op, code, &out, &err)
    }

    /// The robots this driver can see.
    pub fn discover(&self) -> Result<Vec<Robot>> {
        let v = self.call("discover", None)?;
        serde_json::from_value(v["robots"].clone())
            .map_err(|e| Error::Driver(format!("discover: bad robots list: {e}")))
    }
}

/// Runs the driver with `input` on standard input; (exit code, stdout,
/// stderr). Killed after `limit`.
fn exec(program: &Path, input: &str, limit: Duration) -> Result<(i32, Vec<u8>, String)> {
    let mut child = Command::new(program)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Error::Driver(format!("cannot start {}: {e}", program.display())))?;
    let mut stdin = child.stdin.take();
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let input = input.to_owned();
    let w = std::thread::spawn(move || {
        if let Some(s) = stdin.as_mut() {
            let _ = s.write_all(input.as_bytes());
            let _ = s.write_all(b"\n");
        }
    });
    let o = std::thread::spawn(move || {
        let mut b = Vec::new();
        if let Some(s) = stdout.as_mut() {
            let _ = s.take(MAX_OUTPUT as u64 + 1).read_to_end(&mut b);
        }
        b
    });
    let e = std::thread::spawn(move || {
        let mut b = Vec::new();
        if let Some(s) = stderr.as_mut() {
            let _ = s.take(64 * 1024).read_to_end(&mut b);
        }
        String::from_utf8_lossy(&b).into_owned()
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if start.elapsed() > limit => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Error::Driver(format!(
                    "{} did not answer within {} s",
                    program.display(),
                    limit.as_secs()
                )));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(Error::Driver(e.to_string())),
        }
    };
    let _ = w.join();
    let out = o.join().unwrap_or_default();
    let err = e.join().unwrap_or_default();
    Ok((status.code().unwrap_or(-1), out, err))
}

/// Interprets a driver's answer (exit code 0 success, 1 failure with an
/// error object, 2 bad request or unsupported operation).
pub fn parse_response(op: &str, code: i32, out: &[u8], stderr: &str) -> Result<Value> {
    if out.len() > MAX_OUTPUT {
        return Err(Error::Driver(format!("{op}: response too large")));
    }
    let text = String::from_utf8_lossy(out);
    let last = text
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("");
    let v: Option<Value> = serde_json::from_str(last).ok();
    let hint = || {
        let e = stderr.trim();
        if e.is_empty() {
            String::new()
        } else {
            format!(
                " ({})",
                e.lines()
                    .last()
                    .unwrap_or("")
                    .chars()
                    .take(200)
                    .collect::<String>()
            )
        }
    };
    let Some(v) = v.filter(|v| v.is_object()) else {
        return Err(Error::Driver(format!(
            "{op}: the driver did not answer with a JSON object (exit code {code}){}",
            hint()
        )));
    };
    if let Some(c) = v["contract"].as_u64() {
        if c > u64::from(CONTRACT) {
            return Err(Error::Driver(format!(
                "the driver speaks contract {c}; this drivesalvage knows {CONTRACT}"
            )));
        }
    }
    let ok = v["ok"].as_bool();
    match (code, ok) {
        (0, Some(true)) => Ok(v),
        (_, Some(false)) | (1 | 2, _) => {
            let kind = v["error"]["kind"].as_str().unwrap_or(if code == 2 {
                "unsupported"
            } else {
                "driver"
            });
            let msg = v["error"]["message"].as_str().unwrap_or(op);
            Err(Error::from_kind(kind, msg))
        }
        _ => Err(Error::Driver(format!(
            "{op}: exit code {code} with ok = {}{}",
            v["ok"],
            hint()
        ))),
    }
}

impl Loader for ProgramLoader {
    fn info(&mut self) -> Result<Info> {
        let v = self.call("info", None)?;
        serde_json::from_value(v).map_err(|e| Error::Driver(format!("info: {e}")))
    }

    fn home(&mut self) -> Result<()> {
        self.call("home", None).map(|_| ())
    }

    fn load(&mut self, drive: u32) -> Result<()> {
        self.call("load", Some(drive)).map(|_| ())
    }

    fn unload(&mut self, drive: u32) -> Result<()> {
        self.call("unload", Some(drive)).map(|_| ())
    }

    fn reject(&mut self, drive: u32) -> Result<()> {
        self.call("reject", Some(drive)).map(|_| ())
    }

    fn status(&mut self) -> Result<Status> {
        let v = self.call("status", None)?;
        serde_json::from_value(v).map_err(|e| Error::Driver(format!("status: {e}")))
    }

    fn pause(&mut self) -> Result<()> {
        self.call("pause", None).map(|_| ())
    }

    fn resume(&mut self) -> Result<()> {
        self.call("resume", None).map(|_| ())
    }

    fn recover(&mut self) -> Result<()> {
        self.call("recover", None).map(|_| ())
    }

    fn abort(&mut self) -> Result<()> {
        self.call("abort", None).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses() {
        let ok = parse_response("load", 0, br#"{"contract":1,"ok":true}"#, "").unwrap();
        assert_eq!(ok["ok"], true);
        // Chatter before the JSON line is ignored.
        assert!(parse_response("x", 0, b"moving arm\n{\"ok\":true}\n", "").is_ok());
        assert_eq!(
            parse_response(
                "load",
                1,
                br#"{"ok":false,"error":{"kind":"input-empty","message":"no discs"}}"#,
                ""
            ),
            Err(Error::InputEmpty)
        );
        assert!(matches!(
            parse_response("reject", 2, br#"{"ok":false}"#, ""),
            Err(Error::Unsupported(_))
        ));
        let e = parse_response("x", 3, b"garbage", "Traceback: boom").unwrap_err();
        assert!(e.to_string().contains("boom"), "{e}");
        assert!(parse_response("x", 0, br#"{"ok":false}"#, "").is_err());
        assert!(parse_response("x", 0, br#"{"ok":true,"contract":99}"#, "").is_err());
        assert!(parse_response("x", 0, br#"[1,2]"#, "").is_err());
        // Hostile output does not panic.
        let mut seed = 7u32;
        for i in 0..2000 {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let mut b = br#"{"ok":false,"error":{"kind":"jam","message":"x"}}"#.to_vec();
            let p = seed as usize % b.len();
            b[p] = (seed >> 8) as u8;
            b.truncate(b.len() - i % 5);
            let _ = parse_response("x", (seed % 4) as i32, &b, "");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_shell_driver_and_a_hanging_one() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("ds-loader-prog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let drv = d.join("driver.sh");
        // Answers by the op in the request; load fails with a jam.
        std::fs::write(
            &drv,
            "#!/bin/sh\nread -r req\ncase \"$req\" in\n\
             *'\"op\":\"info\"'*) echo '{\"ok\":true,\"name\":\"Test robot\",\"drives\":[{\"index\":0,\"device\":\"/dev/sr9\"}]}' ;;\n\
             *'\"op\":\"discover\"'*) echo '{\"ok\":true,\"robots\":[{\"id\":\"r1\",\"name\":\"Test\"}]}' ;;\n\
             *'\"op\":\"load\"'*) echo '{\"ok\":false,\"error\":{\"kind\":\"jam\",\"message\":\"arm stuck\"}}'; exit 1 ;;\n\
             *'\"op\":\"status\"'*) echo '{\"ok\":true,\"state\":\"error\",\"input\":null,\"message\":\"jam\"}' ;;\n\
             *) echo '{\"ok\":false,\"error\":{\"kind\":\"unsupported\",\"message\":\"no\"}}'; exit 2 ;;\n\
             esac\n",
        )
        .unwrap();
        std::fs::set_permissions(&drv, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut l = ProgramLoader::new(drv.to_str().unwrap(), None).unwrap();
        let i = l.info().unwrap();
        assert_eq!(
            (i.name.as_str(), i.drives[0].device.as_deref()),
            ("Test robot", Some("/dev/sr9"))
        );
        assert_eq!(l.discover().unwrap()[0].id, "r1");
        assert_eq!(l.load(0), Err(Error::Jam("arm stuck".into())));
        assert_eq!(l.status().unwrap().state, crate::State::Error);
        assert!(matches!(l.reject(0), Err(Error::Unsupported(_))));
        let hang = d.join("hang.sh");
        std::fs::write(&hang, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&hang, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut h = ProgramLoader::new(hang.to_str().unwrap(), None).unwrap();
        h.timeout = Duration::from_millis(300);
        let t = Instant::now();
        assert!(matches!(h.status(), Err(Error::Driver(_))));
        assert!(t.elapsed() < Duration::from_secs(5));
        std::fs::remove_dir_all(d).unwrap();
    }
}
