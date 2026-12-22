// SPDX-License-Identifier: GPL-3.0-or-later
//! The "storage low" check: free space where a library lives.
//!
//! Provenance: original code; free space from statvfs(3) (`f_bavail` times
//! `f_frsize`, the space an unprivileged user can use).

use std::path::Path;

use crate::event::{Alert, Event};
use crate::Result;

/// Bytes free for an unprivileged user on the file system holding `path`.
#[cfg(target_os = "linux")]
pub fn free_bytes(path: &Path) -> Result<u64> {
    let st = rustix::fs::statvfs(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(st.f_bavail.saturating_mul(st.f_frsize))
}

#[cfg(not(target_os = "linux"))]
pub fn free_bytes(path: &Path) -> Result<u64> {
    Err(format!(
        "{}: free space is only checked on Linux",
        path.display()
    ))
}

/// The alert for `free` bytes left under `min_gb`, if it is below.
pub fn alert_for(path: &Path, free: u64, min_gb: u64) -> Option<Alert> {
    let min = min_gb.saturating_mul(1_000_000_000);
    (free < min).then(|| {
        Alert::new(
            Event::StorageLow,
            "The disc library's disk is nearly full",
            format!(
                "{:.1} GB free where {} is kept (alert below {min_gb} GB). \
                 Free some space or move the library before archiving more discs.",
                free as f64 / 1e9,
                path.display()
            ),
        )
        .library(path.display().to_string())
    })
}

/// Checks `path` against `min_gb`.
pub fn check(path: &Path, min_gb: u64) -> Result<Option<Alert>> {
    Ok(alert_for(path, free_bytes(path)?, min_gb))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threshold() {
        let p = Path::new("/lib");
        assert!(alert_for(p, 5_000_000_000, 20).is_some());
        assert!(alert_for(p, 25_000_000_000, 20).is_none());
        assert!(alert_for(p, 0, 0).is_none());
        let a = alert_for(p, 5_000_000_000, 20).unwrap();
        assert!(a.message.starts_with("5.0 GB free"));
        #[cfg(target_os = "linux")]
        assert!(free_bytes(&std::env::temp_dir()).unwrap() > 0);
        assert!(check(Path::new("/no/such/folder"), 1).is_err());
    }
}
