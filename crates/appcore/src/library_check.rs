// SPDX-License-Identifier: GPL-3.0-or-later
//! The library check as the app runs it: the choices the dialog offers,
//! progress as [`Update`]s and the result as text. No toolkit code here; the
//! check itself is `drivesalvage_archive::check`.
//!
//! Provenance: original code.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use drivesalvage_archive::check::{self, Hooks, Options, Repair, Report};
use drivesalvage_archive::Library;

use crate::{Result, Update};

/// What the "Check library" dialog lets one choose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Choice {
    /// Only discs not checked in the last 30 days.
    pub only_due: bool,
    /// Repair damaged images that have ECC data into a copy next to them.
    pub repair_copies: bool,
    /// Make ECC data for images that have none.
    pub create_ecc: bool,
}

impl Default for Choice {
    fn default() -> Self {
        Choice {
            only_due: true,
            repair_copies: false,
            create_ecc: false,
        }
    }
}

/// Days after which a disc is due again.
pub const DUE_DAYS: u64 = 30;

impl Choice {
    pub fn options(&self) -> Options {
        Options {
            older_than_days: self.only_due.then_some(DUE_DAYS),
            repair: if self.repair_copies {
                Repair::Copy { force: false }
            } else {
                Repair::No
            },
            // The CLI's default redundancy.
            create_ecc: if self.create_ecc {
                drivesalvage_ecc::parse_redundancy("normal").ok()
            } else {
                None
            },
            ..Options::default()
        }
    }
}

/// A line for the dialog about an unfinished earlier check, if any.
pub fn unfinished(root: &Path) -> Option<String> {
    let lib = Library::open(root, false).ok()?;
    check::unfinished(&lib).map(|(done, total)| {
        format!("An earlier check stopped after {done} of {total} discs; this one goes on with it.")
    })
}

/// Runs the check; progress goes to `update`.
pub fn run(
    root: &Path,
    choice: Choice,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<Report> {
    let lib = Library::open(root, false)?;
    let stop = || stop.load(Ordering::Relaxed);
    let mut progress = |p: &check::Progress| {
        let disc = if p.total > 0 {
            p.done as f64 / p.total as f64
        } else {
            1.0
        };
        let f = if p.discs > 0 {
            ((p.disc.saturating_sub(1)) as f64 + disc) / p.discs as f64
        } else {
            0.0
        };
        update(Update::Fraction(
            Some(f.clamp(0.0, 1.0)),
            format!("Disc {} of {}: {}", p.disc, p.discs, p.id),
        ));
    };
    check::run(
        &lib,
        &choice.options(),
        &mut Hooks {
            stop: &stop,
            progress: &mut progress,
        },
    )
}

/// A one-line verdict for the job list and the dialog heading.
pub fn verdict(r: &Report) -> String {
    if r.cancelled {
        format!(
            "Library check stopped after {} of {} discs",
            r.discs_checked, r.discs_chosen
        )
    } else if r.discs_chosen == 0 {
        "Library check: no disc was due".into()
    } else if r.ok() {
        format!(
            "Library check: {} discs, everything matches",
            r.discs_checked
        )
    } else {
        format!(
            "Library check: {} changed, {} missing, {} unreadable",
            r.changed, r.missing, r.unreadable
        )
    }
}

/// The full result, as the CLI prints it.
pub fn details(r: &Report) -> String {
    drivesalvage::archive_check::human_report(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choices_map_to_options() {
        let o = Choice::default().options();
        assert_eq!(o.older_than_days, Some(DUE_DAYS));
        assert_eq!(o.repair, Repair::No);
        assert!(o.create_ecc.is_none());
        let o = Choice {
            only_due: false,
            repair_copies: true,
            create_ecc: true,
        }
        .options();
        assert_eq!(o.older_than_days, None);
        assert_eq!(o.repair, Repair::Copy { force: false });
        assert!(o.create_ecc.is_some());
    }

    #[test]
    fn verdicts() {
        let mut r = Report::default();
        assert_eq!(verdict(&r), "Library check: no disc was due");
        r.discs_chosen = 3;
        r.discs_checked = 3;
        assert!(verdict(&r).contains("everything matches"));
        r.missing = 1;
        assert!(verdict(&r).contains("1 missing"));
        r.cancelled = true;
        assert!(verdict(&r).contains("stopped after 3 of 3"));
    }
}
