// SPDX-License-Identifier: GPL-3.0-or-later
//! Helpers for tests that need a real virtual drive (`/dev/srN` through vhba).
//!
//! Live tests run only when `DS_VHBA_LIVE=1`; they always use the INQUIRY
//! vendor `DSTEST` (a udev rule on the test machine keeps such devices off the
//! desktop). See docs/VTEST.md.
//!
//! ```no_run
//! use drivesalvage_vhba::harness;
//! if let Some(d) = harness::live_drive("disc.cue".as_ref(), Some("damage.map".as_ref())).unwrap() {
//!     let sg = d.nodes.generic.clone().unwrap();
//!     // ... run the code under test against `sg` ...
//! } // dropping the drive removes it
//! ```
//!
//! Provenance: original code.

use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::drive::RunningDrive;
use crate::{paths, DriveSpec, TEST_VENDOR};

/// Whether live tests are enabled (`DS_VHBA_LIVE=1`).
pub fn live_enabled() -> bool {
    std::env::var("DS_VHBA_LIVE").as_deref() == Ok("1")
}

static NEXT: AtomicU32 = AtomicU32::new(200);

/// A `DSTEST` drive holding `image` (with `replay` evidence), or `None` when
/// live tests are off. The drive is removed when dropped.
pub fn live_drive(image: &Path, replay: Option<&Path>) -> Result<Option<RunningDrive>, String> {
    if !live_enabled() {
        return Ok(None);
    }
    let mut spec = DriveSpec::new(image);
    spec.vendor = TEST_VENDOR.into();
    spec.replay = replay.map(Path::to_path_buf);
    test_drive(spec).map(Some)
}

/// Starts a drive for `spec` with the vendor forced to `DSTEST`.
pub fn test_drive(mut spec: DriveSpec) -> Result<RunningDrive, String> {
    spec.vendor = TEST_VENDOR.into();
    let spec = spec.normalised()?;
    let slot = NEXT.fetch_add(1, Ordering::Relaxed);
    RunningDrive::start(slot, spec, &paths::control())
}
