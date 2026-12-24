// SPDX-License-Identifier: GPL-3.0-or-later
//! Optional backend: run PhotoRec (CGSecurity, GPL-2.0-or-later) as an external
//! program over an image file and summarise what it carved.
//!
//! Provenance: the command line comes from PhotoRec's public documentation
//! only (`photorec /help`, the photorec(8) man page, and the CGSecurity wiki
//! page "Scripted run": `/log`, `/logname`, `/d recup_dir` with PhotoRec
//! appending `.1`, `.2`, ...; `/cmd <image> <commands>` with
//! `partition_none`, `options`, `paranoid`, `wholespace`, `search`).
//! PhotoRec's source was not read; it is only run.
//!
//! PhotoRec is given a regular image file, never a device, and opens it for
//! reading. It runs in its own directory with a timeout; cancellation kills it.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;

/// The commands passed after `/cmd <image>`: no partition table, paranoid
/// checks, the whole space, and PhotoRec's default file types. Not
/// `fileopt,everything,enable`: that also enables types PhotoRec leaves off
/// because they match too easily; one of them carved every 80 KiB of zeros as
/// a file and lost the photos between them (docs/HWTEST.md).
pub const COMMANDS: &str = "partition_none,options,paranoid,wholespace,search";

/// Files carved with one extension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExtCount {
    /// Extension (lower case; `none` without one).
    pub extension: String,
    /// Files.
    pub files: u64,
    /// Bytes.
    pub bytes: u64,
}

/// Result of a PhotoRec run.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PhotorecReport {
    /// Program run.
    pub program: String,
    /// Its arguments.
    pub arguments: Vec<String>,
    /// Exit status (absent when killed).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Killed after the timeout.
    pub timed_out: bool,
    /// Killed because the run was cancelled.
    pub cancelled: bool,
    /// Wall time.
    pub seconds: f64,
    /// Directory holding `recup.N/`, the log and PhotoRec's terminal output.
    pub directory: String,
    /// PhotoRec's log file, when written.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
    /// Files carved.
    pub files: u64,
    /// Bytes carved.
    pub bytes: u64,
    /// Per extension, most files first.
    pub by_extension: Vec<ExtCount>,
}

/// `photorec` on `PATH`, if any.
pub fn find() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join("photorec"))
        .find(|p| fs::metadata(p).is_ok_and(|m| m.is_file()))
}

/// What to run.
#[derive(Debug, Clone)]
pub struct PhotorecOptions {
    /// The program (see [`find`]).
    pub program: PathBuf,
    /// The image (a regular file).
    pub image: PathBuf,
    /// Output directory (created; must not exist or be empty).
    pub dir: PathBuf,
    /// Kill PhotoRec after this long.
    pub timeout: Duration,
}

/// Count the files under `dir/recup.*`.
pub fn summarise(dir: &Path) -> (u64, u64, Vec<ExtCount>) {
    let mut m: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut stack: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("recup."))
        .map(|e| e.path())
        .collect();
    let mut seen = 0;
    while let Some(d) = stack.pop() {
        seen += 1;
        if seen > 100_000 {
            break;
        }
        for e in fs::read_dir(&d).into_iter().flatten().flatten() {
            let Ok(t) = e.file_type() else { continue };
            if t.is_dir() {
                stack.push(e.path());
            } else if t.is_file() {
                let name = e.file_name().to_string_lossy().into_owned();
                if name == "report.xml" {
                    continue;
                }
                let ext = name
                    .rsplit_once('.')
                    .map(|(_, x)| x.to_ascii_lowercase())
                    .unwrap_or_else(|| "none".into());
                let len = e.metadata().map(|m| m.len()).unwrap_or(0);
                let c = m.entry(ext).or_default();
                c.0 += 1;
                c.1 += len;
            }
        }
    }
    let mut v: Vec<ExtCount> = m
        .into_iter()
        .map(|(extension, (files, bytes))| ExtCount {
            extension,
            files,
            bytes,
        })
        .collect();
    v.sort_by(|a, b| b.files.cmp(&a.files).then(a.extension.cmp(&b.extension)));
    (
        v.iter().map(|e| e.files).sum(),
        v.iter().map(|e| e.bytes).sum(),
        v,
    )
}

/// Run PhotoRec. `tick` gets the elapsed seconds about once a second.
pub fn run(
    opts: &PhotorecOptions,
    cancel: &AtomicBool,
    tick: &mut dyn FnMut(f64),
) -> Result<PhotorecReport, String> {
    let meta = fs::metadata(&opts.image)
        .map_err(|e| format!("cannot stat {}: {e}", opts.image.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "{} is not a regular file; PhotoRec is only run on image files",
            opts.image.display()
        ));
    }
    let image = fs::canonicalize(&opts.image)
        .map_err(|e| format!("cannot resolve {}: {e}", opts.image.display()))?;
    fs::create_dir_all(&opts.dir)
        .map_err(|e| format!("cannot create {}: {e}", opts.dir.display()))?;
    let dir = fs::canonicalize(&opts.dir)
        .map_err(|e| format!("cannot resolve {}: {e}", opts.dir.display()))?;
    let log = dir.join("photorec.log");
    let args: Vec<String> = vec![
        "/log".into(),
        "/logname".into(),
        log.display().to_string(),
        "/d".into(),
        dir.join("recup").display().to_string(),
        "/cmd".into(),
        image.display().to_string(),
        COMMANDS.into(),
    ];
    let out = fs::File::create(dir.join("photorec.out"))
        .map_err(|e| format!("cannot create the PhotoRec output file: {e}"))?;
    let err = out
        .try_clone()
        .map_err(|e| format!("cannot create the PhotoRec output file: {e}"))?;
    let started = Instant::now();
    let mut child = Command::new(&opts.program)
        .args(&args)
        .current_dir(&dir)
        .env("TERM", "dumb")
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err)
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", opts.program.display()))?;
    let mut timed_out = false;
    let mut cancelled = false;
    let mut last_tick = 0u64;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {}
            Err(e) => return Err(format!("waiting for PhotoRec failed: {e}")),
        }
        let el = started.elapsed();
        if cancel.load(Ordering::SeqCst) {
            cancelled = true;
        } else if el >= opts.timeout {
            timed_out = true;
        }
        if cancelled || timed_out {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        if el.as_secs() > last_tick {
            last_tick = el.as_secs();
            tick(el.as_secs_f64());
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let (files, bytes, by_extension) = summarise(&dir);
    Ok(PhotorecReport {
        program: opts.program.display().to_string(),
        arguments: args,
        exit_code: status.and_then(|s| s.code()),
        timed_out,
        cancelled,
        seconds: (started.elapsed().as_secs_f64() * 10.0).round() / 10.0,
        directory: dir.display().to_string(),
        log: log.exists().then(|| log.display().to_string()),
        files,
        bytes,
        by_extension,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("ds-salvage-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn summary_counts_by_extension() {
        let d = tmp("sum");
        fs::create_dir_all(d.join("recup.1")).unwrap();
        fs::create_dir_all(d.join("recup.2")).unwrap();
        fs::write(d.join("recup.1/f1.jpg"), [0; 10]).unwrap();
        fs::write(d.join("recup.1/f2.JPG"), [0; 5]).unwrap();
        fs::write(d.join("recup.1/report.xml"), [0; 99]).unwrap();
        fs::write(d.join("recup.2/f3.png"), [0; 7]).unwrap();
        fs::write(d.join("recup.2/noext"), [0; 1]).unwrap();
        fs::write(d.join("photorec.log"), [0; 3]).unwrap();
        let (n, b, v) = summarise(&d);
        assert_eq!((n, b), (4, 23));
        assert_eq!(v[0].extension, "jpg");
        assert_eq!((v[0].files, v[0].bytes), (2, 15));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_fake_program_is_killed_on_cancel_and_timeout() {
        let d = tmp("run");
        let img = d.join("img");
        fs::write(&img, [0; 4096]).unwrap();
        // `sleep` ignores PhotoRec's arguments' meaning but runs long enough.
        let Some(sleep) = ["/bin/sleep", "/usr/bin/sleep"]
            .iter()
            .map(PathBuf::from)
            .find(|p| p.exists())
        else {
            return;
        };
        // `sleep /log ...` fails at once: exit code 1, not killed.
        let o = PhotorecOptions {
            program: sleep,
            image: img.clone(),
            dir: d.join("pr"),
            timeout: Duration::from_millis(300),
        };
        let r = run(&o, &AtomicBool::new(false), &mut |_| {}).unwrap();
        assert!(!r.timed_out && !r.cancelled);
        assert_eq!(r.files, 0);
        // A device or directory is refused.
        let bad = PhotorecOptions {
            image: d.clone(),
            ..o.clone()
        };
        assert!(run(&bad, &AtomicBool::new(false), &mut |_| {}).is_err());
        // A program that hangs: a shell script waiting forever.
        let script = d.join("hang.sh");
        fs::write(&script, "#!/bin/sh\nexec sleep 30\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let hang = PhotorecOptions {
            program: script,
            dir: d.join("pr2"),
            ..o.clone()
        };
        let t = Instant::now();
        let r = run(&hang, &AtomicBool::new(false), &mut |_| {}).unwrap();
        assert!(r.timed_out && t.elapsed() < Duration::from_secs(10));
        let hang = PhotorecOptions {
            dir: d.join("pr3"),
            timeout: Duration::from_secs(60),
            ..hang
        };
        let r = run(&hang, &AtomicBool::new(true), &mut |_| {}).unwrap();
        assert!(r.cancelled && !r.timed_out);
        let _ = fs::remove_dir_all(&d);
    }
}
