// SPDX-License-Identifier: GPL-3.0-or-later
//! Dry-run imaging plans: the GNU ddrescue command lines drivesalvage would run.
//!
//! This module never runs anything. It builds argument vectors for the user (or a
//! later, separately reviewed runner) and for the case log.
//!
//! # Provenance
//!
//! Written from the public GNU ddrescue manual, version 1.30 (1 January 2026):
//! - chapter 4, "Algorithm": the phases (copying, trimming, sweeping, scraping,
//!   retrying) and that retrying only happens when retry passes are requested;
//! - chapter 6, "Invoking ddrescue": `ddrescue [options] infile outfile [mapfile]`
//!   and the options `--no-scrape`, `--idirect`, `--retry-passes`,
//!   `--sector-size`, `--force` and `--log-events`;
//! - chapter 7, "Syntax of command-line arguments": `--` ends the options;
//! - chapter 11, "A small tutorial with examples": examples 2, 5 and 6 run a first
//!   pass with `-n` and then a second with `-d -r3`.
//!
//! # Future work
//!
//! OpenSuperClone could be offered as a second backend where its interface allows
//! (roadmap M2). That needs its own plan type written from its public
//! documentation; it is not stubbed here.

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

use serde::{Serialize, Serializer};

/// Options for the generated ddrescue passes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImageOptions {
    /// The ddrescue program to name in argv[0]. Default `ddrescue` (found on `PATH`).
    pub program: PathBuf,
    /// `--sector-size`. `None` leaves ddrescue's default of 512 bytes.
    /// [`crate::safety::prepare`] fills it in from the source's logical sector size
    /// (sysfs `queue/logical_block_size`) when it is `None`: `--idirect` needs the
    /// right value on 4Kn drives (manual chapter 6, `-b` and `-d`).
    /// [`crate::safety::preflight`] warns on a mismatch and when the size cannot be
    /// read.
    pub sector_size: Option<u32>,
    /// `--retry-passes` for the second pass. Default 3, as in the manual's examples.
    /// Each retry pass tries every bad sector once; more passes cost a failing drive
    /// more wear for little gain, and the user can always run more later from the
    /// same mapfile. 0 means the second pass only scrapes.
    pub retry_passes: u32,
    /// Use `--idirect` in the second pass. Default true: scraping and retrying read
    /// sector by sector, and bypassing the kernel cache makes each retry really reach
    /// the drive (manual chapter 6, `-d`; examples 2, 4, 5 and 6).
    pub direct_io_on_retry: bool,
    /// Allow a block device as `dest` and pass `--force`. Default false. ddrescue
    /// requires `--force` for a device or partition outfile as a safeguard against
    /// destroying partitions (manual chapter 6, `-f`); drivesalvage requires the
    /// same explicit opt-in before it will plan it.
    pub allow_device_dest: bool,
    /// `--log-events=FILE`: ddrescue appends pass starts and the end of the run to
    /// FILE. Default `None`. Useful next to the case log.
    pub event_log: Option<PathBuf>,
    /// Accept outputs (dest, mapfile, logs) whose physical disk cannot be resolved,
    /// for example a file on ZFS or btrfs, or a stacked device whose members are
    /// unknown. Default false: [`crate::safety::preflight`] refuses such a plan,
    /// because it cannot prove the output is not on the source drive. When set, the
    /// same checks only warn, and the warning is kept in the pre-check report (and so
    /// in the case log). Not passed to ddrescue.
    pub allow_unverified_placement: bool,
    /// Accept a source that belongs to an imported ZFS pool (or carries a ZFS
    /// label while the imported pools cannot be listed). Default false:
    /// [`crate::safety::preflight`] refuses, because the pool keeps writing to
    /// the disk while it is imaged. When set, the `source-zfs` check only warns.
    /// Not passed to ddrescue.
    pub allow_zfs_member: bool,
    /// The part of the source the run is limited to, as (`--input-position`,
    /// `--size`) in bytes; `None` for the whole source. Only sizes the
    /// `free-space` / `dest-size` pre-check; the native engine applies the
    /// domain itself. Not passed to ddrescue.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domain: Option<(u64, Option<u64>)>,
}

impl Default for ImageOptions {
    fn default() -> Self {
        ImageOptions {
            program: PathBuf::from("ddrescue"),
            sector_size: None,
            retry_passes: 3,
            direct_io_on_retry: true,
            allow_device_dest: false,
            event_log: None,
            allow_unverified_placement: false,
            allow_zfs_member: false,
            domain: None,
        }
    }
}

/// A full imaging plan: source, destination, mapfile and options.
///
/// The default plan has two passes:
/// 1. **fast**: `--no-scrape`. Copying, trimming and sweeping only. This rescues
///    the bulk of the readable data first and delimits the bad areas without
///    spending hours sector by sector inside them (manual chapter 4 and option
///    `-n`). It reads through the kernel cache, as in the manual's examples, so it
///    does not depend on the sector size being right.
/// 2. **retry**: `--idirect --retry-passes=3`. Scrapes what pass 1 skipped and
///    retries bad sectors three times, bypassing the kernel cache.
///
/// Both passes share the same mapfile, so pass 2 does not re-read anything pass 1
/// rescued, and either can be interrupted and run again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImagePlan {
    /// The failing drive (or an image file of it): ddrescue's infile.
    pub source: PathBuf,
    /// Where the image is written: ddrescue's outfile.
    pub dest: PathBuf,
    /// The ddrescue mapfile.
    pub mapfile: PathBuf,
    /// drivesalvage's own case log, if any. Not passed to ddrescue; included so the
    /// pre-checks also keep it off the source drive.
    pub case_log: Option<PathBuf>,
    /// Pass options.
    pub options: ImageOptions,
}

/// One planned ddrescue invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlannedPass {
    /// Short name: `fast` or `retry`.
    pub name: &'static str,
    /// What the pass does.
    pub purpose: &'static str,
    /// The full argument vector, program first.
    #[serde(serialize_with = "serialize_argv")]
    pub argv: Vec<OsString>,
}

fn serialize_argv<S: Serializer>(argv: &[OsString], s: S) -> Result<S::Ok, S::Error> {
    s.collect_seq(argv.iter().map(|a| a.to_string_lossy()))
}

impl PlannedPass {
    /// The command as one line of POSIX shell, for logs and display.
    pub fn shell_line(&self) -> String {
        self.argv
            .iter()
            .map(|a| shell_quote(a))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Quote an argument for a POSIX shell when it contains anything but safe
/// characters.
pub fn shell_quote(arg: &OsStr) -> String {
    let s = arg.to_string_lossy();
    let safe = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-./:=,+@%".contains(c));
    if safe {
        s.into_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

impl ImagePlan {
    /// A plan with default options.
    pub fn new(
        source: impl Into<PathBuf>,
        dest: impl Into<PathBuf>,
        mapfile: impl Into<PathBuf>,
    ) -> Self {
        ImagePlan {
            source: source.into(),
            dest: dest.into(),
            mapfile: mapfile.into(),
            case_log: None,
            options: ImageOptions::default(),
        }
    }

    /// Replace the options.
    pub fn with_options(mut self, options: ImageOptions) -> Self {
        self.options = options;
        self
    }

    /// Set the case log path.
    pub fn with_case_log(mut self, path: impl Into<PathBuf>) -> Self {
        self.case_log = Some(path.into());
        self
    }

    /// Options shared by every pass.
    fn common_args(&self) -> Vec<OsString> {
        let mut a = Vec::new();
        if self.options.allow_device_dest {
            a.push(OsString::from("--force"));
        }
        if let Some(ss) = self.options.sector_size {
            a.push(OsString::from(format!("--sector-size={ss}")));
        }
        if let Some(log) = &self.options.event_log {
            let mut s = OsString::from("--log-events=");
            s.push(log);
            a.push(s);
        }
        a
    }

    fn argv(&self, pass_args: &[&str]) -> Vec<OsString> {
        let mut v = vec![self.options.program.clone().into_os_string()];
        v.extend(pass_args.iter().map(OsString::from));
        v.extend(self.common_args());
        let positional = [&self.source, &self.dest, &self.mapfile];
        // A path starting with '-' would be read as an option; '--' ends options.
        if positional
            .iter()
            .any(|p| p.as_os_str().to_string_lossy().starts_with('-'))
        {
            v.push(OsString::from("--"));
        }
        v.extend(positional.iter().map(|p| p.as_os_str().to_owned()));
        v
    }

    /// The ddrescue invocations, in order.
    pub fn passes(&self) -> Vec<PlannedPass> {
        let fast = PlannedPass {
            name: "fast",
            purpose: "copy, trim and sweep; skip scraping so good data is rescued first",
            argv: self.argv(&["--no-scrape"]),
        };
        let mut retry_args: Vec<String> = Vec::new();
        if self.options.direct_io_on_retry {
            retry_args.push("--idirect".into());
        }
        retry_args.push(format!("--retry-passes={}", self.options.retry_passes));
        let retry_refs: Vec<&str> = retry_args.iter().map(String::as_str).collect();
        let retry = PlannedPass {
            name: "retry",
            purpose: "scrape the areas left by the fast pass, then retry bad sectors",
            argv: self.argv(&retry_refs),
        };
        vec![fast, retry]
    }

    /// The plan and its passes as one serialisable record (for the case log).
    pub fn record(&self) -> PlanRecord {
        PlanRecord {
            plan: self.clone(),
            passes: self.passes(),
        }
    }
}

/// A plan together with its generated passes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanRecord {
    /// The plan.
    pub plan: ImagePlan,
    /// Its passes.
    pub passes: Vec<PlannedPass>,
}
