// SPDX-License-Identifier: GPL-3.0-or-later
//! The helper's command line. It is short, strict and fixed: the policy, one
//! or more drives each with the name the user saw (which the helper checks
//! against the drive and polkit shows in its prompt), and an idle timeout.
//!
//! ```text
//! drivesalvage-helper --policy drive-state --device /dev/srN --model "VENDOR PRODUCT"
//!                     [--device ... --model ...] [--idle-timeout SECONDS]
//! ```
//!
//! Provenance: original code.

use std::ffi::OsString;
use std::path::PathBuf;

use drivesalvage_core::Policy;
use drivesalvage_transport::helper::proto::MAX_DEVICES;

/// Default idle timeout: the helper exits when nothing is changed and no
/// request came for this long.
pub const DEFAULT_IDLE_S: u32 = 300;
/// Longest idle timeout accepted.
pub const MAX_IDLE_S: u32 = 24 * 3600;
/// Longest `--model` accepted.
pub const MAX_MODEL: usize = 64;

/// A drive to bind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceArg {
    pub path: PathBuf,
    pub model: String,
}

/// The parsed command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args {
    pub policy: Policy,
    pub devices: Vec<DeviceArg>,
    pub idle_timeout_s: u32,
}

/// What to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed {
    Run(Args),
    Version,
    Help,
}

pub const USAGE: &str =
    "usage: drivesalvage-helper --policy drive-state --device /dev/srN --model \
\"VENDOR PRODUCT\" [--device ... --model ...] [--idle-timeout SECONDS]

Started by drivesalvage through pkexec (polkit action org.drivesalvage.drive-state), not by
hand. It reads framed requests on stdin and answers on stdout; see docs/HELPER.md.";

fn text(v: OsString, flag: &str) -> Result<String, String> {
    v.into_string()
        .map_err(|_| format!("{flag}: not valid UTF-8"))
}

/// Parses the arguments after the program name.
pub fn parse<I: IntoIterator<Item = OsString>>(args: I) -> Result<Parsed, String> {
    let mut it = args.into_iter();
    let mut policy = None;
    let mut devices: Vec<DeviceArg> = Vec::new();
    let mut pending: Option<PathBuf> = None;
    let mut idle = None;
    while let Some(a) = it.next() {
        let a = text(a, "argument")?;
        let mut value = |flag: &str| -> Result<OsString, String> {
            it.next().ok_or_else(|| format!("{flag} needs a value"))
        };
        match a.as_str() {
            "--version" => return Ok(Parsed::Version),
            "--help" | "-h" => return Ok(Parsed::Help),
            "--policy" => {
                if policy.is_some() {
                    return Err("--policy given twice".into());
                }
                let v = text(value("--policy")?, "--policy")?;
                policy = Some(match v.as_str() {
                    "drive-state" => Policy::ReadOnlyWithDriveState,
                    "tape-motion" => {
                        return Err("--policy tape-motion: no tape command is carried yet".into())
                    }
                    _ => return Err(format!("--policy {v}: only drive-state")),
                });
            }
            "--device" => {
                if pending.is_some() {
                    return Err("--device needs a --model after it".into());
                }
                let p = PathBuf::from(value("--device")?);
                if !p.is_absolute() {
                    return Err(format!(
                        "--device {}: must be an absolute path",
                        p.display()
                    ));
                }
                pending = Some(p);
            }
            "--model" => {
                let Some(path) = pending.take() else {
                    return Err("--model must follow a --device".into());
                };
                let m = text(value("--model")?, "--model")?;
                if m.trim().is_empty()
                    || m.len() > MAX_MODEL
                    || !m.chars().all(|c| c.is_ascii_graphic() || c == ' ')
                {
                    return Err(format!(
                        "--model {m:?}: 1 to {MAX_MODEL} printable ASCII characters"
                    ));
                }
                if devices.len() == MAX_DEVICES {
                    return Err(format!("at most {MAX_DEVICES} devices"));
                }
                devices.push(DeviceArg { path, model: m });
            }
            "--idle-timeout" => {
                if idle.is_some() {
                    return Err("--idle-timeout given twice".into());
                }
                let v = text(value("--idle-timeout")?, "--idle-timeout")?;
                let s: u32 = v
                    .parse()
                    .ok()
                    .filter(|s| (1..=MAX_IDLE_S).contains(s))
                    .ok_or_else(|| format!("--idle-timeout {v}: 1 to {MAX_IDLE_S} seconds"))?;
                idle = Some(s);
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    if pending.is_some() {
        return Err("--device needs a --model after it".into());
    }
    let policy = policy.ok_or("--policy is required")?;
    if devices.is_empty() {
        return Err("at least one --device is required".into());
    }
    Ok(Parsed::Run(Args {
        policy,
        devices,
        idle_timeout_s: idle.unwrap_or(DEFAULT_IDLE_S),
    }))
}
