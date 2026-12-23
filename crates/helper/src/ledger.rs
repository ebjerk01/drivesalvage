// SPDX-License-Identifier: GPL-3.0-or-later
//! What the helper changed on one drive, and how it puts it back.
//!
//! - The read speed: changed once a non-default speed was requested (even
//!   if the drive refused it: it may have taken part of it); clean again
//!   when the client itself asked for the default with the same command.
//!   Restored by asking for the drive's default (MMC has no way to read a
//!   previously selected speed), as `optical read` does.
//! - The Read Retry Count: the helper reads page 01h itself before its first
//!   change and keeps it; changed while the last request did not set the
//!   original count successfully. Restored by setting the original count and
//!   verifying that the whole page equals the original again.
//!
//! The restore uses `drivesalvage_transport::drivestate`, the primitives
//! `optical read`'s own restore uses.
//!
//! Provenance: original code (MMC-6 6.39, 6.41, 7.3).

use drivesalvage_transport::drivestate::{self, SpeedMethod, SpeedRestore};
use drivesalvage_transport::Transport;

/// Changes on one drive.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ledger {
    /// The speed was changed with this command.
    speed: Option<SpeedMethod>,
    /// Page 01h before the helper's first Read Retry Count change.
    original_page: Option<Vec<u8>>,
    retry_dirty: bool,
}

/// The outcome of a restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restored {
    /// Everything is back (true when nothing was changed).
    pub ok: bool,
    /// One line per step.
    pub lines: Vec<String>,
}

impl Ledger {
    /// Whether anything is changed.
    pub fn is_dirty(&self) -> bool {
        self.speed.is_some() || self.retry_dirty
    }

    /// Whether the speed is changed.
    pub fn speed_changed(&self) -> Option<SpeedMethod> {
        self.speed
    }

    /// Whether the Read Retry Count is changed.
    pub fn retry_changed(&self) -> bool {
        self.retry_dirty
    }

    /// The page 01h kept before the first Read Retry Count change.
    pub fn original_page(&self) -> Option<&[u8]> {
        self.original_page.as_deref()
    }

    /// Keeps `page` as the original page 01h (once).
    pub fn keep_original_page(&mut self, page: Vec<u8>) {
        if self.original_page.is_none() {
            self.original_page = Some(page);
        }
    }

    /// Records a speed request: `default` when it asked for the drive's
    /// default, `ok` when the drive accepted it.
    pub fn speed_request(&mut self, method: SpeedMethod, default: bool, ok: bool) {
        if !default {
            self.speed = Some(method);
        } else if ok && self.speed == Some(method) {
            self.speed = None;
        }
    }

    /// Records a Read Retry Count request for `count`; `ok` when it
    /// succeeded. Needs the original page kept first.
    pub fn retry_request(&mut self, count: u8, ok: bool) {
        if let Some(orig) = &self.original_page {
            self.retry_dirty = !(ok && orig.get(3) == Some(&count));
        }
    }

    /// Undoes every change on `dev` and verifies it. Steps that succeed are
    /// cleared; failed ones stay recorded for a later attempt.
    pub fn restore<T: Transport + ?Sized>(&mut self, dev: &mut T) -> Restored {
        let mut ok = true;
        let mut lines = Vec::new();
        if let Some(method) = self.speed {
            match drivestate::restore_speed(dev, method) {
                SpeedRestore::Done => {
                    lines.push("read speed: back to the drive's default".into());
                    self.speed = None;
                }
                SpeedRestore::NoMedium => {
                    lines.push(
                        "read speed: no medium; the drive dropped the selected speed with it"
                            .into(),
                    );
                    self.speed = None;
                }
                SpeedRestore::Failed(e) => {
                    ok = false;
                    lines.push(format!(
                        "read speed: could not return the drive to its default: {e}"
                    ));
                }
            }
        }
        if self.retry_dirty {
            if let Some(orig) = self.original_page.clone() {
                let r = drivestate::restore_retry_count(dev, &orig);
                if r.verified(&orig) {
                    lines.push(format!(
                        "read retry count: back to {} (page 01h verified)",
                        orig[3]
                    ));
                    self.retry_dirty = false;
                } else {
                    ok = false;
                    if let Some(e) = &r.set_error {
                        lines.push(format!(
                            "read retry count: could not set it back to {}: {e}",
                            orig[3]
                        ));
                    }
                    match &r.after {
                        Ok(p) if !drivestate::same_page(p, &orig) => lines.push(format!(
                            "read retry count: page 01h after the restore ({p:02x?}) differs \
                             from before ({orig:02x?})"
                        )),
                        Ok(_) => {}
                        Err(e) => lines.push(format!(
                            "read retry count: could not verify the restore: {e}"
                        )),
                    }
                }
            }
        }
        Restored { ok, lines }
    }
}
