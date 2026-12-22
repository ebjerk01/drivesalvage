// SPDX-License-Identifier: GPL-3.0-or-later
//! Where the daemon keeps its socket, state and cache: the XDG Base Directory
//! locations, with environment overrides for tests.
//!
//! Provenance: XDG Base Directory Specification 0.8 (XDG_RUNTIME_DIR,
//! XDG_STATE_HOME, XDG_CACHE_HOME and their defaults). Original code.

use std::env;
use std::path::{Path, PathBuf};

/// Overrides the control socket path.
pub const ENV_SOCKET: &str = "DRIVESALVAGE_VDRIVE_SOCKET";
/// Overrides the state file path.
pub const ENV_STATE: &str = "DRIVESALVAGE_VDRIVE_STATE";
/// Overrides the vhba control device (tests).
pub const ENV_CONTROL: &str = "DRIVESALVAGE_VHBA_CTL";

fn var(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

fn home() -> PathBuf {
    var("HOME").unwrap_or_else(env::temp_dir)
}

fn uid() -> u32 {
    #[cfg(target_os = "linux")]
    {
        rustix::process::getuid().as_raw()
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

/// `$XDG_RUNTIME_DIR`, else `/run/user/UID` when it exists, else a directory
/// under the temporary directory.
pub fn runtime_dir() -> PathBuf {
    if let Some(p) = var("XDG_RUNTIME_DIR") {
        return p;
    }
    let run = PathBuf::from(format!("/run/user/{}", uid()));
    if run.is_dir() {
        return run;
    }
    env::temp_dir().join(format!("drivesalvage-{}", uid()))
}

/// `$XDG_STATE_HOME`, else `~/.local/state`.
pub fn state_home() -> PathBuf {
    var("XDG_STATE_HOME").unwrap_or_else(|| home().join(".local/state"))
}

/// `$XDG_CACHE_HOME`, else `~/.cache`.
pub fn cache_home() -> PathBuf {
    var("XDG_CACHE_HOME").unwrap_or_else(|| home().join(".cache"))
}

/// The daemon's own runtime directory (mode 0700).
pub fn daemon_dir() -> PathBuf {
    runtime_dir().join("drivesalvage")
}

/// The control socket.
pub fn socket() -> PathBuf {
    var(ENV_SOCKET).unwrap_or_else(|| daemon_dir().join("vdrive.sock"))
}

/// The state file: the drives and data mounts to bring back at the next start.
pub fn state_file() -> PathBuf {
    var(ENV_STATE).unwrap_or_else(|| state_home().join("drivesalvage").join("vdrive-state.json"))
}

/// The daemon's log when it runs detached.
pub fn log_file() -> PathBuf {
    state_home().join("drivesalvage").join("vdrive-daemon.log")
}

/// The vhba control device.
pub fn control() -> PathBuf {
    var(ENV_CONTROL).unwrap_or_else(|| PathBuf::from("/dev/vhba_ctl"))
}

/// Where data mounts put their FUSE file systems.
pub fn data_dir() -> PathBuf {
    daemon_dir().join("data")
}

/// Creates `dir` (and missing parents) with mode 0700 and makes sure `dir`
/// itself is 0700 even when it already existed.
#[cfg(unix)]
pub fn private_dir(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .and_then(|()| std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)))
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))
}
