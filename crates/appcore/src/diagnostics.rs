// SPDX-License-Identifier: GPL-3.0-or-later
//! The diagnostics bundle of the About page: a new folder of plain-text
//! facts a user can look over and attach to a bug report. Version and
//! system, the settings file (keys that look like secrets are blanked), which
//! alert channels are on (no addresses, topics or tokens), the drives as the
//! front end lists them, and the last jobs of the job index. Nothing is
//! sent anywhere and no device is opened.
//!
//! Provenance: original code.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::Result;

/// How many jobs of the index go into the bundle.
pub const JOBS: usize = 40;

fn read(p: &Path) -> String {
    fs::read_to_string(p).unwrap_or_default()
}

/// `PRETTY_NAME` of an os-release file.
pub fn os_name(os_release: &str) -> Option<String> {
    os_release.lines().find_map(|l| {
        l.strip_prefix("PRETTY_NAME=")
            .map(|v| v.trim().trim_matches('"').to_owned())
    })
}

fn secret_key(k: &str) -> bool {
    let k = k.to_ascii_lowercase();
    ["password", "token", "secret", "key"]
        .iter()
        .any(|s| k.contains(s))
}

fn blank_secrets(v: &mut Value) {
    match v {
        Value::Object(m) => {
            for (k, x) in m.iter_mut() {
                if secret_key(k) {
                    *x = Value::String("(removed)".into());
                } else {
                    blank_secrets(x);
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(blank_secrets),
        _ => {}
    }
}

/// The settings file's text with secret-looking keys blanked (a file that
/// is not JSON is left out, not copied).
pub fn settings_text(text: &str) -> String {
    match serde_json::from_str::<Value>(text) {
        Ok(mut v) => {
            blank_secrets(&mut v);
            serde_json::to_string_pretty(&v).unwrap_or_default()
        }
        Err(_) if text.trim().is_empty() => "(no settings file: the defaults)".into(),
        Err(e) => format!("(the settings file is not valid JSON: {e})"),
    }
}

/// Which alert channels are on, without their addresses or tokens.
pub fn alerts_text(dir: &Path) -> String {
    match crate::alerts::load(dir) {
        Ok(f) => format!(
            "desktop: {}\nntfy: {}\nwebhook: {}\ne-mail: {}\n",
            on(f.desktop),
            on(f.ntfy),
            on(f.webhook),
            on(f.email)
        ),
        Err(e) => format!("(alert settings unreadable: {e})\n"),
    }
}

fn on(b: bool) -> &'static str {
    if b {
        "on"
    } else {
        "off"
    }
}

/// The last `n` jobs of the index, one line each.
pub fn jobs_text(index: &Path, n: usize) -> String {
    let jobs = crate::worklog::load_index(index);
    if jobs.is_empty() {
        return "(no jobs recorded)\n".into();
    }
    let from = jobs.len().saturating_sub(n);
    let mut s = String::new();
    for j in &jobs[from..] {
        let end = match &j.end {
            crate::worklog::End::Open => "open".to_string(),
            crate::worklog::End::Ok(v) => format!("ok: {v}"),
            crate::worklog::End::Damaged(v) => format!("damaged: {v}"),
            crate::worklog::End::Cancelled(v) => format!("cancelled: {v}"),
            crate::worklog::End::Failed(v) => format!("failed: {v}"),
        };
        s.push_str(&format!(
            "{}  {}  {}  {}\n",
            j.started,
            j.kind_title(),
            j.label,
            end
        ));
    }
    s
}

/// The files of the bundle: (name, text).
pub fn collect(
    version: &str,
    settings: &Path,
    alerts_dir: &Path,
    index: &Path,
    drives: &[String],
) -> Vec<(String, String)> {
    let os = os_name(&read(Path::new("/etc/os-release"))).unwrap_or_else(|| "unknown".into());
    let kernel = read(Path::new("/proc/version"));
    let system = format!(
        "drivesalvage {version}\nsystem: {os}\narchitecture: {}\nkernel: {}\n",
        std::env::consts::ARCH,
        kernel.trim()
    );
    let drives = if drives.is_empty() {
        "(none listed)\n".to_string()
    } else {
        drives.iter().map(|d| format!("{d}\n")).collect()
    };
    vec![
        ("version.txt".into(), system),
        ("settings.json".into(), settings_text(&read(settings))),
        ("alerts.txt".into(), alerts_text(alerts_dir)),
        ("drives.txt".into(), drives),
        ("jobs.txt".into(), jobs_text(index, JOBS)),
    ]
}

/// Write `files` into a new folder `drivesalvage-diagnostics-STAMP` (with
/// `-2`, `-3` … when taken) under `parent`. Returns the folder.
pub fn write(parent: &Path, stamp: &str, files: &[(String, String)]) -> Result<PathBuf> {
    if !parent.is_dir() {
        return Err(format!("{} is not a folder", parent.display()));
    }
    let base = format!("drivesalvage-diagnostics-{stamp}");
    let mut dir = parent.join(&base);
    let mut n = 2;
    loop {
        match fs::create_dir(&dir) {
            Ok(()) => break,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 100 => {
                dir = parent.join(format!("{base}-{n}"));
                n += 1;
            }
            Err(e) => return Err(format!("{}: {e}", dir.display())),
        }
    }
    for (name, text) in files {
        let p = dir.join(name);
        fs::write(&p, text).map_err(|e| format!("{}: {e}", p.display()))?;
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_blanked_and_folders_are_new() {
        let t = settings_text(r#"{"passes": 3, "smtp_password": "x", "n": {"api_token": "y"}}"#);
        assert!(t.contains("\"passes\": 3"), "{t}");
        assert!(!t.contains("\"x\"") && !t.contains("\"y\""), "{t}");
        assert!(settings_text("").contains("defaults"));
        assert!(settings_text("{").contains("not valid"));
        assert_eq!(
            os_name("NAME=x\nPRETTY_NAME=\"Debian GNU/Linux 13\"\n").as_deref(),
            Some("Debian GNU/Linux 13")
        );
        let dir = std::env::temp_dir().join(format!("ds-diag-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let files = collect(
            "1.0",
            &dir.join("none.json"),
            &dir.join("alerts"),
            &dir.join("jobs.jsonl"),
            &["/dev/sr1 DSTEST Virtual".into()],
        );
        assert_eq!(files.len(), 5);
        let a = write(&dir, "20261223-101500", &files).unwrap();
        let b = write(&dir, "20261223-101500", &files).unwrap();
        assert_ne!(a, b);
        assert!(read(&a.join("drives.txt")).contains("DSTEST"));
        assert!(read(&a.join("jobs.txt")).contains("no jobs"));
        assert!(write(&dir.join("missing"), "x", &files).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
