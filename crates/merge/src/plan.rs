// SPDX-License-Identifier: GPL-3.0-or-later
//! Planning targeted retry passes from a merge run. Pure functions; no device I/O.
//!
//! # Provenance
//!
//! Our own design.

use serde::Serialize;

use crate::merge::Class;
use crate::run::SectorSummary;

/// What to include in a retry plan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetryOptions {
    /// Leave out Repaired and Searched sectors (recovered, but not read cleanly).
    /// Default `false`: every sector that is not Verified is worth another read.
    pub skip_recovered: bool,
    /// Leave out sectors that already have at least this many samples (hopeless
    /// sectors stop costing drive time). `None` = no limit.
    pub max_samples: Option<u32>,
    /// Join two ranges separated by at most this many sectors that do not need a
    /// retry, so the reader seeks less. Default 0.
    pub join_gap: u64,
}

/// A contiguous LBA range worth re-reading.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RetryRange {
    /// First LBA.
    pub start: i64,
    /// End LBA (exclusive).
    pub end: i64,
    /// Sectors never read.
    pub untried: u64,
    /// Sectors read without data.
    pub no_data: u64,
    /// BestGuess sectors.
    pub best_guess: u64,
    /// Repaired or Searched sectors.
    pub recovered_unverified: u64,
    /// Sectors inside the range that need no retry (from `join_gap`).
    pub filler: u64,
    /// Fewest samples of any sector in the range that needs a retry.
    pub min_samples: u32,
}

impl RetryRange {
    /// Number of LBAs in the range.
    pub fn len(&self) -> u64 {
        (self.end - self.start) as u64
    }

    /// Whether the range is empty (never true for ranges from [`plan_retries`]).
    pub fn is_empty(&self) -> bool {
        self.end <= self.start
    }
}

fn wanted(s: &SectorSummary, opts: &RetryOptions) -> bool {
    let by_class = match s.status.class() {
        Class::Verified | Class::Agreed => false,
        Class::Repaired | Class::Searched => !opts.skip_recovered,
        Class::BestGuess | Class::NoData => true,
    };
    let under_limit = match opts.max_samples {
        None => true,
        Some(max) => s.samples < max,
    };
    by_class && under_limit
}

/// The LBA ranges still worth re-reading, ascending. `sectors` must be sorted by
/// LBA (as in [`crate::run::MergeRun::sectors`]).
pub fn plan_retries(sectors: &[SectorSummary], opts: &RetryOptions) -> Vec<RetryRange> {
    let mut out: Vec<RetryRange> = Vec::new();
    // Filler sectors seen since the last wanted sector (pending a possible join).
    let mut pending_gap = 0u64;
    let mut prev_lba: Option<i64> = None;
    for s in sectors {
        let contiguous = prev_lba.is_some_and(|p| s.lba == p + 1);
        prev_lba = Some(s.lba);
        if !contiguous {
            // A hole in the input breaks any join.
            pending_gap = u64::MAX;
        }
        if !wanted(s, opts) {
            pending_gap = pending_gap.saturating_add(1);
            continue;
        }
        let join = out.last().is_some_and(|r| {
            pending_gap != u64::MAX
                && pending_gap <= opts.join_gap
                && r.end.checked_add(pending_gap as i64) == Some(s.lba)
        });
        if join {
            let r = out.last_mut().expect("checked");
            r.filler += s.lba as u64 - r.end as u64;
            r.end = s.lba + 1;
            r.min_samples = r.min_samples.min(s.samples);
        } else {
            out.push(RetryRange {
                start: s.lba,
                end: s.lba + 1,
                min_samples: s.samples,
                ..RetryRange::default()
            });
        }
        pending_gap = 0;
        let r = out.last_mut().expect("just pushed");
        match s.status.class() {
            Class::NoData if s.samples == 0 => r.untried += 1,
            Class::NoData => r.no_data += 1,
            Class::BestGuess => r.best_guess += 1,
            Class::Repaired | Class::Searched => r.recovered_unverified += 1,
            Class::Verified | Class::Agreed => {}
        }
    }
    out
}

/// Every LBA of `ranges`, ascending (convenience for a reader's retry loop).
pub fn retry_lbas(ranges: &[RetryRange]) -> impl Iterator<Item = i64> + '_ {
    ranges.iter().flat_map(|r| r.start..r.end)
}
