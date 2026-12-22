// SPDX-License-Identifier: GPL-3.0-or-later
//! The systemd **user** units the app switches on and off: the background
//! service and the weekly library check. Nothing here is enabled by the
//! package; only the user's choice (the app's settings, `service enable`,
//! `service library-check LIB on`) runs `systemctl --user enable --now`.
//!
//! Provenance: original code. Unit name escaping after systemd.unit(5),
//! "String Escaping for Inclusion in Unit Names" (the `--path` rules of
//! systemd-escape(1)); `systemctl --user` after systemctl(1).

use std::path::Path;
use std::process::{Command, Stdio};

use super::config::UNIT;

/// Runs another program instead of `systemctl` (tests).
pub const ENV_SYSTEMCTL: &str = "DRIVESALVAGE_SYSTEMCTL";

/// `systemctl --user ARGS`; its output, or why it failed.
pub fn systemctl(args: &[&str]) -> Result<String, String> {
    let prog = std::env::var(ENV_SYSTEMCTL).unwrap_or_else(|_| "systemctl".into());
    let o = Command::new(&prog)
        .arg("--user")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run {prog}: {e}"))?;
    let out = String::from_utf8_lossy(&o.stdout).trim().to_owned();
    if o.status.success() {
        Ok(out)
    } else {
        let err = String::from_utf8_lossy(&o.stderr).trim().to_owned();
        Err(if err.is_empty() { out } else { err })
    }
}

/// A path as a unit name instance (`systemd-escape --path`): `/` between
/// parts becomes `-`; bytes other than ASCII letters, digits, `:`, `_` and
/// `.` become `\xNN`, and so does a `.` that starts the name; the root is
/// `-`.
pub fn escape_path(p: &Path) -> String {
    let s = p.to_string_lossy();
    let parts: Vec<&str> = s
        .split('/')
        .filter(|x| !x.is_empty() && *x != ".")
        .collect();
    if parts.is_empty() {
        return "-".into();
    }
    let mut out = String::new();
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            out.push('-');
        }
        for (j, b) in part.bytes().enumerate() {
            let plain = b.is_ascii_alphanumeric()
                || b == b':'
                || b == b'_'
                || (b == b'.' && (i, j) != (0, 0));
            if plain {
                out.push(char::from(b));
            } else {
                out.push_str(&format!("\\x{b:02x}"));
            }
        }
    }
    out
}

/// The library-check timer of `lib`.
pub fn library_check_timer(lib: &Path) -> String {
    format!("drivesalvage-library-check@{}.timer", escape_path(lib))
}

/// A unit's `is-enabled` and `is-active` words (`unknown` when systemctl
/// cannot say).
pub fn unit_state(unit: &str) -> (String, String) {
    let word = |r: Result<String, String>| match r {
        Ok(s) | Err(s) => s
            .lines()
            .next()
            .filter(|l| !l.trim().is_empty())
            .unwrap_or("unknown")
            .trim()
            .to_owned(),
    };
    (
        word(systemctl(&["is-enabled", unit])),
        word(systemctl(&["is-active", unit])),
    )
}

/// Turns a unit on (`enable --now`) or off (`disable --now`).
pub fn switch_unit(unit: &str, on: bool) -> Result<(), String> {
    let verb = if on { "enable" } else { "disable" };
    systemctl(&[verb, "--now", unit])
        .map(|_| ())
        .map_err(|e| format!("systemctl --user {verb} --now {unit}: {e}"))
}

/// "Keep archiving in the background": the service's unit on or off.
pub fn set_background(on: bool) -> Result<(), String> {
    switch_unit(UNIT, on)
}

/// The weekly library check of `lib` on or off.
pub fn set_library_check(lib: &Path, on: bool) -> Result<(), String> {
    if on && !lib.is_absolute() {
        return Err("the library check needs the library's absolute path".into());
    }
    switch_unit(&library_check_timer(lib), on)
}

/// Whether the library check of `lib` is switched on.
pub fn library_check_on(lib: &Path) -> bool {
    unit_state(&library_check_timer(lib)).0 == "enabled"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_like_systemd_escape_path() {
        // Expected values from systemd-escape --path (black box).
        assert_eq!(escape_path(Path::new("/")), "-");
        assert_eq!(
            escape_path(Path::new("/home/u/DiscLibrary")),
            "home-u-DiscLibrary"
        );
        assert_eq!(
            escape_path(Path::new("/media/My Discs/a-b")),
            "media-My\\x20Discs-a\\x2db"
        );
        assert_eq!(
            escape_path(Path::new("/srv/.hidden/x.y")),
            "srv-.hidden-x.y"
        );
        assert_eq!(escape_path(Path::new("/.lib")), "\\x2elib");
        assert_eq!(escape_path(Path::new("/m/Bjørn")), "m-Bj\\xc3\\xb8rn");
        assert_eq!(
            library_check_timer(Path::new("/home/u/DiscLibrary")),
            "drivesalvage-library-check@home-u-DiscLibrary.timer"
        );
    }
}
