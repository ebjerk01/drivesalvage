// SPDX-License-Identifier: GPL-3.0-or-later
//! The native imaging engine: a ddrescue-compatible rescue of a [`BlockSource`]
//! into a destination, driven by and continuously saving a GNU ddrescue mapfile.
//!
//! # Provenance
//!
//! Written from the public GNU ddrescue manual, version 1.30 (1 January 2026),
//! <https://www.gnu.org/software/ddrescue/manual/ddrescue_manual.html>:
//! chapter 4, "Algorithm" (the five phases and their passes, described below);
//! chapter 5, "Output" (the progress fields); chapter 6, "Invoking ddrescue"
//! (`--cluster-size`, `--sector-size`, `--skip-size` and its doubling and reset,
//! `--min-read-rate` and its auto mode, `--retry-passes`, `--reverse`,
//! `--unidirectional`, `--no-trim`, `--no-sweep`, `--no-scrape`, `--sparse`,
//! `--mapfile-interval`, and the domain options); chapter 8, "Mapfile structure"
//! (heading comments, the status line with `current_pos`, `current_status` and
//! `current_pass`, which lets a rescue resume the copying phase at its pass and the
//! retrying phase in its direction). **No ddrescue, OpenSuperClone or
//! HDDSuperClone source code was read**; where the manual leaves a detail open,
//! the choice made here is marked "(our choice)".
//!
//! # Algorithm
//!
//! Sectors go non-tried `?`, non-trimmed `*`, non-scraped `/`, bad-sector `-`,
//! until read, when they become finished `+`. Only non-tried areas are read in
//! large (cluster-sized) blocks; everything else is read one sector at a time.
//!
//! 1. **Copying** (`?`), up to four passes.
//!    - Pass 1 reads the non-tried areas in clusters. A failed read marks the
//!      unread rest of the cluster non-trimmed and skips ahead by the skip size,
//!      counted from the end of the failed read. The skip size starts at
//!      `--skip-size` initial (default `size / 32768`, at least 64 KiB), doubles
//!      on each error or slow read up to the maximum (default 1% of the size) and
//!      goes back to the initial value when a read succeeds at normal speed.
//!    - Pass 2 runs the other way over the remaining non-tried blocks; in each block
//!      it stops at the first error and leaves the rest of the block for sweeping.
//!    - Passes 1 and 2 also skip beyond *slow* reads (below `--min-read-rate`,
//!      after an initial delay); pass 3 reads what pass 1 skipped for slowness,
//!      in pass 1's direction, and pass 4 what pass 2 skipped, in pass 2's.
//!      Passes 3 and 4 also stop at the first error in each block. The slow-skip
//!      lists live in memory only: after a resume, those areas are swept.
//! 2. **Trimming** (`*`), one pass. For each non-trimmed block: if the block before
//!    it is finished, read forwards from its leading edge one sector at a time
//!    until a sector fails; then, if the block after it is finished, read
//!    backwards from its trailing edge until a sector fails. Failed sectors become
//!    bad-sector, the rest of the block non-scraped, unless it touches a
//!    non-tried block inside the domain, in which case it stays non-trimmed until
//!    sweeping.
//! 3. **Sweeping** (`%`), one pass with skipping disabled: every remaining
//!    non-tried block is read in clusters (failures become non-trimmed), then all
//!    non-trimmed blocks are trimmed as above; the rest becomes non-scraped.
//! 4. **Scraping** (`/`), one pass: each non-scraped block is read one sector at a
//!    time; failed sectors become bad-sector. With `--no-trim`, non-trimmed
//!    blocks are scraped too (our choice; otherwise they would never be read).
//! 5. **Retrying** (`-`), `--retry-passes` passes: every bad sector is read once
//!    per pass. The first retry pass runs against the scraping direction
//!    (backwards by default) and the direction alternates after each pass (our
//!    choice for the first direction; the manual says only that it reverses).
//!
//! `--reverse` swaps every direction; `--unidirectional` runs every pass in the
//! base direction. A read never leaves the rescue domain.
//!
//! # Guarantees
//!
//! - **The source is only read.** [`BlockSource`] has no write method.
//! - **The mapfile never claims more than the destination holds.** Data is
//!   written before the map marks it finished, and before every mapfile save the
//!   destination is `fdatasync`ed. Mapfiles are written to a temporary file,
//!   `fsync`ed and renamed over the old one ([`AtomicMapfile`]), so a crash leaves
//!   either the old or the new mapfile, never a torn one.
//! - **Saves**: at the start of every pass, every `mapfile_interval` (default 30 s),
//!   on interruption (the `stop` flag, set by Ctrl-C/SIGTERM in the CLI) and at the
//!   end. An interruption is noticed between two reads.
//! - **Compatible both ways**: the mapfile is the GNU format (same status
//!   characters, status line with the pass number, hexadecimal blocks), so GNU
//!   ddrescue can resume a rescue this engine started, and this engine resumes
//!   GNU ddrescue's mapfiles (`current_status` and `current_pass` select the copying
//!   pass or retry pass to continue; other phases re-run, which is idempotent).
//! - Areas not finished are never written: in a new destination they read as
//!   zeros (holes).
//!
//! # Read timeouts (opt-in)
//!
//! With [`RescueOptions::read_timeout`], a failed read that took at least that
//! long, or one the source reports as [`ReadError::TimedOut`], counts as a
//! *timeout* ([`Progress::timeouts`], an [`EventKind::ReadTimedOut`] event). The
//! engine cannot cancel a read; bounding it is the source's or the host's job
//! (the CLI shortens the kernel's SCSI command timeout, see
//! [`crate::scsi_timeout`]). A timeout is handled like a failed read, in terms
//! GNU ddrescue's mapfile already has (our choice): while copying and sweeping
//! the unread rest becomes non-trimmed `*` and pass 1 skips ahead by the skip
//! size (doubling it); while trimming the sector becomes non-scraped `/`
//! instead of bad `-`, so scraping reads it once more; while scraping it becomes
//! bad `-`, and retry passes read it again.
//!
//! # A source that goes away (opt-in reconnect)
//!
//! A [`ReadError::Gone`] stops the run like a fatal error, unless the run was
//! started with [`rescue_with`] and a [`Reconnect`] handler (the CLI's
//! `--wait-reconnect` uses [`crate::reconnect::Reconnector`]). Then the engine
//! marks the read that was under way as non-trimmed (if it was non-tried),
//! saves the mapfile, reports [`EventKind::SourceLost`] and lets the handler
//! wait for the same drive, reopen it through [`BlockSource::reopen`] and report
//! its progress through events. When the drive is back, the read that was
//! under way counts as failed (our choice, to spare the drive): pass 1 skips
//! ahead by the current skip size, so the engine does not go straight back to
//! the sector that made the drive hang; the suspect area is read again only in
//! the trimming, sweeping or scraping phase. When the handler gives up or
//! refuses the drive, the run stops as it would have without it; Ctrl-C while
//! waiting ends the run as interrupted. The mapfile stays the GNU format.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;

use crate::caselog::rfc3339_utc;
use crate::mapfile::{BlockStatus, CurrentStatus, Mapfile, Phase};
use crate::rescuemap::{Domain, RescueMap};
use crate::source::{BlockSource, ReadError};

/// A monotonic time source. The engine measures read rates and decides when to
/// save with it; tests use a [`VirtualClock`].
pub trait Clock {
    /// Time since an arbitrary fixed point.
    fn now(&self) -> Duration;
}

/// The real monotonic clock.
#[derive(Debug, Clone, Copy)]
pub struct MonotonicClock(Instant);

impl Default for MonotonicClock {
    fn default() -> Self {
        MonotonicClock(Instant::now())
    }
}

impl Clock for MonotonicClock {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }
}

/// A clock that only moves when told to (shared by clones).
#[derive(Debug, Clone, Default)]
pub struct VirtualClock(Arc<AtomicU64>);

impl VirtualClock {
    /// Move the clock forward.
    pub fn advance(&self, d: Duration) {
        let ns = u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
        self.0.fetch_add(ns, Ordering::SeqCst);
    }
}

impl Clock for VirtualClock {
    fn now(&self) -> Duration {
        Duration::from_nanos(self.0.load(Ordering::SeqCst))
    }
}

/// Where rescued data goes.
pub trait Sink {
    /// Write `data` at `pos`.
    fn write_at(&mut self, pos: u64, data: &[u8]) -> io::Result<()>;
    /// Make everything written so far durable.
    fn sync(&mut self) -> io::Result<()>;
    /// Grow the destination to at least `len` bytes (for sparse output).
    fn extend_to(&mut self, len: u64) -> io::Result<()>;
}

impl Sink for File {
    fn write_at(&mut self, pos: u64, data: &[u8]) -> io::Result<()> {
        self.write_all_at(data, pos)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.sync_data()
    }

    fn extend_to(&mut self, len: u64) -> io::Result<()> {
        if self.metadata()?.len() < len {
            self.set_len(len)?;
        }
        Ok(())
    }
}

/// An in-memory destination, for tests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemSink {
    /// The bytes written (zero where nothing was written).
    pub data: Vec<u8>,
    /// Number of `write_at` calls.
    pub writes: usize,
}

impl Sink for MemSink {
    fn write_at(&mut self, pos: u64, data: &[u8]) -> io::Result<()> {
        let end = pos as usize + data.len();
        if self.data.len() < end {
            self.data.resize(end, 0);
        }
        self.data[pos as usize..end].copy_from_slice(data);
        self.writes += 1;
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn extend_to(&mut self, len: u64) -> io::Result<()> {
        if (self.data.len() as u64) < len {
            self.data.resize(len as usize, 0);
        }
        Ok(())
    }
}

/// Where the mapfile is saved.
pub trait MapStore {
    /// Replace the stored mapfile with `map`, atomically.
    fn save(&mut self, map: &Mapfile) -> io::Result<()>;
}

/// A mapfile on disk, replaced atomically on every save: the text goes to
/// `<mapfile>.tmp`, which is `fsync`ed and renamed over the mapfile; then the
/// directory is `fsync`ed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtomicMapfile {
    path: PathBuf,
    tmp: PathBuf,
}

impl AtomicMapfile {
    /// A store for the mapfile at `path`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(".tmp");
        let tmp = path.with_file_name(name);
        AtomicMapfile { path, tmp }
    }

    /// The mapfile's path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The temporary file used while saving.
    pub fn tmp_path(&self) -> &Path {
        &self.tmp
    }
}

impl MapStore for AtomicMapfile {
    fn save(&mut self, map: &Mapfile) -> io::Result<()> {
        if let Ok(m) = fs::symlink_metadata(&self.tmp) {
            if !m.file_type().is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} exists and is not a regular file", self.tmp.display()),
                ));
            }
        }
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&self.tmp)?;
        f.write_all(map.to_canonical_string().as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::rename(&self.tmp, &self.path)?;
        let dir = match self.path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        // Directory fsync makes the rename durable; some filesystems refuse it.
        if let Ok(d) = File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    }
}

/// Every saved mapfile, in memory (for tests).
#[derive(Debug, Clone, Default)]
pub struct MemMapStore {
    /// The saved mapfiles, oldest first.
    pub saves: Vec<Mapfile>,
}

impl MemMapStore {
    /// The last saved mapfile.
    pub fn last(&self) -> Option<&Mapfile> {
        self.saves.last()
    }
}

impl MapStore for MemMapStore {
    fn save(&mut self, map: &Mapfile) -> io::Result<()> {
        self.saves.push(map.clone());
        Ok(())
    }
}

/// Direction of a pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Direction {
    /// Increasing positions.
    Forwards,
    /// Decreasing positions.
    Backwards,
}

impl Direction {
    /// The other direction.
    pub fn reversed(self) -> Self {
        match self {
            Direction::Forwards => Direction::Backwards,
            Direction::Backwards => Direction::Forwards,
        }
    }

    /// `forwards` or `backwards`, as in ddrescue's status messages.
    pub fn word(self) -> &'static str {
        match self {
            Direction::Forwards => "forwards",
            Direction::Backwards => "backwards",
        }
    }

    fn fwd(self) -> bool {
        self == Direction::Forwards
    }
}

/// Retry passes meaning "until no bad sector is left or interrupted"
/// (ddrescue's `-r -1`).
pub const RETRY_FOREVER: u32 = u32::MAX;

/// Engine options. The defaults are GNU ddrescue's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RescueOptions {
    /// Sector size in bytes; 0 uses the source's ([`BlockSource::sector_size`]).
    pub sector_size: u32,
    /// Sectors per large read; 0 means 64 KiB worth (ddrescue's default).
    pub cluster_sectors: u32,
    /// Initial skip size in bytes. `None`: `size / 32768`, at least 64 KiB.
    /// `Some(0)` disables skipping. Rounded up to whole sectors.
    pub skip_initial: Option<u64>,
    /// Largest skip size. `None`: 1% of the source size. Never below the initial
    /// size.
    pub skip_max: Option<u64>,
    /// `--min-read-rate` in bytes/s for copying passes 1 and 2. `None` disables
    /// slow-area skipping; `Some(0)` means auto (a tenth of the average rate).
    pub min_read_rate: Option<u64>,
    /// No slow-read checks until the run has lasted this long (ddrescue's
    /// `--delay-slow`, default 30 s).
    pub slow_delay: Duration,
    /// Retry passes over bad sectors (default 0). [`RETRY_FOREVER`] = unlimited.
    pub retry_passes: u32,
    /// Reverse every direction.
    pub reverse: bool,
    /// Run every pass in the base direction.
    pub unidirectional: bool,
    /// Skip trimming.
    pub no_trim: bool,
    /// Skip sweeping.
    pub no_sweep: bool,
    /// Skip scraping.
    pub no_scrape: bool,
    /// Restrict reads to these byte ranges. `None`: the whole source.
    pub domain: Option<Domain>,
    /// Do not write blocks of zeros (use only with a new or zeroed destination).
    pub sparse: bool,
    /// Save the mapfile at least this often (default 30 s).
    pub mapfile_interval: Duration,
    /// Report progress at most this often (default 1 s).
    pub progress_interval: Duration,
    /// The command line, for the mapfile's heading comments.
    pub command_line: String,
    /// A failed read that took at least this long counts as a timeout (see the
    /// module docs). `None` (default): only [`ReadError::TimedOut`] does.
    pub read_timeout: Option<Duration>,
}

impl Default for RescueOptions {
    fn default() -> Self {
        RescueOptions {
            sector_size: 0,
            cluster_sectors: 0,
            skip_initial: None,
            skip_max: None,
            min_read_rate: None,
            slow_delay: Duration::from_secs(30),
            retry_passes: 0,
            reverse: false,
            unidirectional: false,
            no_trim: false,
            no_sweep: false,
            no_scrape: false,
            domain: None,
            sparse: false,
            mapfile_interval: Duration::from_secs(30),
            progress_interval: Duration::from_secs(1),
            command_line: "drivesalvage".into(),
            read_timeout: None,
        }
    }
}

/// A progress report (the fields of ddrescue's screen output, chapter 5).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Progress {
    /// Current phase.
    pub phase: Phase,
    /// Pass within the phase.
    pub pass: u32,
    /// Direction of the pass.
    pub direction: Direction,
    /// Position being tried.
    pub pos: u64,
    /// Rescue domain size.
    pub domain_size: u64,
    /// Finished bytes in the domain.
    pub rescued: u64,
    /// Non-tried bytes in the domain.
    pub non_tried: u64,
    /// Non-trimmed bytes in the domain.
    pub non_trimmed: u64,
    /// Non-scraped bytes in the domain.
    pub non_scraped: u64,
    /// Bad-sector bytes in the domain.
    pub bad_sector: u64,
    /// Separate bad-sector blocks in the domain.
    pub bad_areas: u64,
    /// Percentage of the domain rescued.
    pub pct_rescued: f64,
    /// Failed reads in this run (timeouts included).
    pub read_errors: u64,
    /// Reads that timed out in this run.
    pub timeouts: u64,
    /// Times the source went away and came back in this run.
    pub reconnects: u32,
    /// Reads below the minimum rate in this run.
    pub slow_reads: u64,
    /// Bytes/s read successfully since the previous report.
    pub current_rate: f64,
    /// Bytes/s read successfully over the run.
    pub average_rate: f64,
    /// Seconds since the run started.
    pub run_time_s: f64,
    /// Estimated seconds left for the bytes not yet tried, trimmed or scraped (and
    /// bad sectors while retrying) at the average rate; `None` before any data.
    pub remaining_s: Option<f64>,
    /// Seconds since the last successful read.
    pub since_last_good_s: f64,
}

/// What an [`EngineEvent`] reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum EventKind {
    /// The run started (after loading the mapfile).
    RunStarted,
    /// A pass started.
    PassStarted,
    /// A pass ended.
    PassFinished,
    /// The run completed every phase.
    RunFinished,
    /// The run was interrupted; the mapfile was saved.
    Interrupted,
    /// The run stopped on an error; the mapfile was saved if possible.
    Failed,
    /// A read failed by timing out (see the module docs).
    ReadTimedOut,
    /// The source went away; the mapfile was saved.
    SourceLost,
    /// Waiting for the source to come back.
    SourceWaiting,
    /// A device that is not the lost source was seen and ignored.
    SourceIgnored,
    /// The source is back (identity matched) and passed the safety checks.
    SourceBack,
    /// The run goes on with the source that came back.
    SourceResumed,
}

impl EventKind {
    /// Whether the event is about a lost source and its reconnection.
    pub fn is_reconnect(self) -> bool {
        matches!(
            self,
            EventKind::SourceLost
                | EventKind::SourceWaiting
                | EventKind::SourceIgnored
                | EventKind::SourceBack
                | EventKind::SourceResumed
        )
    }
}

/// A start, stop or pass event, for the case log and the UI.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EngineEvent {
    /// What happened.
    pub kind: EventKind,
    /// Human-readable status, as in the mapfile's heading comment.
    pub message: String,
    /// The state at the event.
    pub progress: Progress,
}

/// Receives progress reports and events. Both default to doing nothing.
pub trait Observer {
    /// A periodic progress report.
    fn progress(&mut self, _p: &Progress) {}
    /// A start, stop or pass event.
    fn event(&mut self, _e: &EngineEvent) {}
    /// Bytes `[start, end)` now have `status`: every block of the map once at
    /// the start of a run, then every change (for a live map).
    fn map_change(&mut self, _start: u64, _end: u64, _status: BlockStatus) {}
}

impl Observer for () {}

/// How a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RunEnd {
    /// Every phase ran.
    Finished,
    /// Stopped by the stop flag; resume with the same mapfile.
    Interrupted,
}

/// The result of a run that did not fail.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RescueReport {
    /// How it ended.
    pub end: RunEnd,
    /// The final state.
    pub progress: Progress,
    /// The final mapfile, as saved.
    #[serde(skip)]
    pub map: Mapfile,
}

/// Why a run failed. The mapfile was saved before returning, if possible.
#[derive(Debug)]
pub enum RescueError {
    /// Bad options or a mapfile that does not fit the source.
    Setup(String),
    /// A fatal (non-media) read error.
    Source {
        /// Position of the failed read.
        pos: u64,
        /// The error.
        error: io::Error,
    },
    /// Writing or syncing the destination failed.
    Sink(io::Error),
    /// Saving the mapfile failed.
    Mapfile(io::Error),
}

impl fmt::Display for RescueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RescueError::Setup(s) => write!(f, "{s}"),
            RescueError::Source { pos, error } => {
                write!(f, "fatal read error at byte {pos}: {error}")
            }
            RescueError::Sink(e) => write!(f, "cannot write the destination: {e}"),
            RescueError::Mapfile(e) => write!(f, "cannot save the mapfile: {e}"),
        }
    }
}

impl std::error::Error for RescueError {}

/// The parts a run works with.
pub struct Rescue<'a> {
    /// What is read.
    pub source: &'a mut dyn BlockSource,
    /// Where data goes.
    pub sink: &'a mut dyn Sink,
    /// Where the mapfile is saved.
    pub store: &'a mut dyn MapStore,
    /// Progress and events.
    pub observer: &'a mut dyn Observer,
    /// Time source.
    pub clock: &'a dyn Clock,
    /// Set to stop at the next read boundary (Ctrl-C).
    pub stop: &'a AtomicBool,
}

/// Run a rescue. `initial` is the existing mapfile to resume from, if any. A
/// source that goes away stops the run.
pub fn rescue(
    io: Rescue<'_>,
    initial: Option<&Mapfile>,
    opts: &RescueOptions,
) -> Result<RescueReport, RescueError> {
    rescue_with(io, None, initial, opts)
}

/// [`rescue`], with an optional handler that waits for a source that went away
/// (see the module docs).
pub fn rescue_with<'a>(
    io: Rescue<'a>,
    reconnect: Option<&'a mut dyn Reconnect>,
    initial: Option<&Mapfile>,
    opts: &RescueOptions,
) -> Result<RescueReport, RescueError> {
    let mut e = Engine::new(io, initial, opts)?;
    e.rc = reconnect;
    e.run(initial.map(|m| m.current))
}

/// What a [`Reconnect`] handler gets: the lost read, the stop flag and clock,
/// and a way to report progress as engine events.
pub struct ReconnectCtx<'a> {
    /// Position of the read during which the source went away.
    pub pos: u64,
    /// The error the source reported.
    pub error: &'a io::Error,
    /// The stop flag (Ctrl-C): check it while waiting.
    pub stop: &'a AtomicBool,
    /// The engine's clock: measure the wait with it.
    pub clock: &'a dyn Clock,
    /// Report a step (shown to the user and written to the case log).
    pub note: &'a mut dyn FnMut(EventKind, String),
}

/// How a [`Reconnect`] handler ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconnectOutcome {
    /// The source was reopened (through [`BlockSource::reopen`]); the text says
    /// where.
    Resumed(String),
    /// The stop flag was set while waiting.
    Interrupted,
    /// Gave up (time limit, too many reconnects) or refused the device that came
    /// back; the text says why. The run stops.
    Failed(String),
}

/// Waits for a source that went away and reopens it.
pub trait Reconnect {
    /// Called after the mapfile was saved. Must not return before the source is
    /// reopened, the stop flag is set, or it gives up.
    fn reconnect(
        &mut self,
        source: &mut dyn BlockSource,
        ctx: &mut ReconnectCtx<'_>,
    ) -> ReconnectOutcome;
}

enum Halt {
    Interrupted,
    Error(RescueError),
}

impl From<RescueError> for Halt {
    fn from(e: RescueError) -> Self {
        Halt::Error(e)
    }
}

struct ReadResult {
    good: u64,
    failed: bool,
    /// The read timed out, or the source went away during it: the area is
    /// suspect rather than known bad.
    suspect: bool,
    dt: Duration,
}

fn is(s: BlockStatus) -> impl Fn(BlockStatus) -> bool {
    move |x| x == s
}

struct Engine<'a> {
    src: &'a mut dyn BlockSource,
    sink: &'a mut dyn Sink,
    store: &'a mut dyn MapStore,
    obs: &'a mut dyn Observer,
    clock: &'a dyn Clock,
    stop: &'a AtomicBool,
    o: RescueOptions,
    map: RescueMap,
    dom: Domain,
    ss: u64,
    cluster: u64,
    skip_init: u64,
    skip_max: u64,
    base: Direction,
    buf: Vec<u8>,
    phase: Phase,
    pass: u32,
    dir: Direction,
    pos: u64,
    interrupted: bool,
    read_errors: u64,
    slow_reads: u64,
    timeouts: u64,
    reconnects: u32,
    rc: Option<&'a mut dyn Reconnect>,
    ok_bytes: u64,
    t_start: Duration,
    last_save: Duration,
    last_progress: Duration,
    last_good: Duration,
    ok_at_last_progress: u64,
    wall_start: SystemTime,
    sparse_end: u64,
    slow1: Vec<(u64, u64)>,
    slow2: Vec<(u64, u64)>,
}

/// What a sector that failed while trimming becomes: bad, or non-scraped when
/// the read timed out or the source went away (scraping reads it once more).
fn trim_fail(r: &ReadResult) -> BlockStatus {
    if r.suspect {
        BlockStatus::NonScraped
    } else {
        BlockStatus::BadSector
    }
}

fn round_up(x: u64, ss: u64) -> u64 {
    x.div_ceil(ss).saturating_mul(ss)
}

/// `YYYY-MM-DD HH:MM:SS` (UTC), the layout of ddrescue's heading times.
fn heading_time(t: SystemTime) -> String {
    let s = rfc3339_utc(t);
    format!("{} {}", &s[..10], &s[11..19])
}

impl<'a> Engine<'a> {
    fn new(
        io: Rescue<'a>,
        initial: Option<&Mapfile>,
        opts: &RescueOptions,
    ) -> Result<Self, RescueError> {
        let size = io.source.size();
        let ss = if opts.sector_size == 0 {
            io.source.sector_size()
        } else {
            opts.sector_size
        };
        if ss == 0 || !ss.is_power_of_two() {
            return Err(RescueError::Setup(format!(
                "sector size {ss} is not a power of two"
            )));
        }
        let ss = u64::from(ss);
        let cluster = if opts.cluster_sectors == 0 {
            (65536 / ss).max(1) * ss
        } else {
            u64::from(opts.cluster_sectors) * ss
        };
        let skip_init = match opts.skip_initial {
            None => round_up((size / 32768).max(65536), ss),
            Some(x) => round_up(x, ss),
        };
        let skip_max = match opts.skip_max {
            None => round_up(size / 100, ss),
            Some(x) => round_up(x, ss),
        }
        .max(skip_init);
        let buf_len = usize::try_from(cluster.max(ss))
            .map_err(|_| RescueError::Setup("cluster size too large".into()))?;
        let map = match initial {
            Some(m) => RescueMap::from_mapfile(m, size).map_err(RescueError::Setup)?,
            None => RescueMap::new(size),
        };
        let full = Domain::full(size);
        let dom = match &opts.domain {
            Some(d) => d.intersect(&full),
            None => full,
        };
        let base = if opts.reverse {
            Direction::Backwards
        } else {
            Direction::Forwards
        };
        let now = io.clock.now();
        Ok(Engine {
            src: io.source,
            sink: io.sink,
            store: io.store,
            obs: io.observer,
            clock: io.clock,
            stop: io.stop,
            o: opts.clone(),
            map,
            pos: dom.start(),
            dom,
            ss,
            cluster,
            skip_init,
            skip_max,
            base,
            buf: vec![0u8; buf_len],
            phase: Phase::Copying,
            pass: 1,
            dir: base,
            interrupted: false,
            read_errors: 0,
            slow_reads: 0,
            timeouts: 0,
            reconnects: 0,
            rc: None,
            ok_bytes: 0,
            t_start: now,
            last_save: now,
            last_progress: now,
            last_good: now,
            ok_at_last_progress: 0,
            wall_start: SystemTime::now(),
            sparse_end: 0,
            slow1: Vec::new(),
            slow2: Vec::new(),
        })
    }

    // ---- bookkeeping -------------------------------------------------------

    fn status_message(&self) -> String {
        if self.interrupted {
            return "Interrupted by user".into();
        }
        let d = self.dir.word();
        match self.phase {
            Phase::Copying => format!("Copying non-tried blocks... Pass {} ({d})", self.pass),
            Phase::Trimming => format!("Trimming failed blocks... ({d})"),
            Phase::Sweeping => format!("Sweeping skipped blocks... ({d})"),
            Phase::Scraping => format!("Scraping failed blocks... ({d})"),
            Phase::Retrying => format!("Retrying bad sectors... Retry {} ({d})", self.pass),
            _ => "Finished".into(),
        }
    }

    fn mapfile(&self) -> Mapfile {
        let comments = vec![
            format!(
                "# Mapfile. Created by drivesalvage version {}",
                env!("CARGO_PKG_VERSION")
            ),
            format!("# Command line: {}", self.o.command_line),
            format!("# Start time:   {}", heading_time(self.wall_start)),
            format!("# Current time: {}", heading_time(SystemTime::now())),
            format!("# {}", self.status_message()),
        ];
        self.map.to_mapfile(
            CurrentStatus {
                pos: self.pos,
                phase: self.phase,
                pass: Some(self.pass),
            },
            comments,
        )
    }

    fn save(&mut self) -> Result<Mapfile, RescueError> {
        if self.o.sparse {
            self.sink
                .extend_to(self.sparse_end)
                .map_err(RescueError::Sink)?;
        }
        self.sink.sync().map_err(RescueError::Sink)?;
        let m = self.mapfile();
        self.store.save(&m).map_err(RescueError::Mapfile)?;
        self.last_save = self.clock.now();
        Ok(m)
    }

    fn progress(&self) -> Progress {
        let t = self.map.totals(&self.dom);
        let now = self.clock.now();
        let run = now.saturating_sub(self.t_start).as_secs_f64();
        let since = now.saturating_sub(self.last_progress).as_secs_f64();
        let average_rate = if run > 0.0 {
            self.ok_bytes as f64 / run
        } else {
            0.0
        };
        let current_rate = if since > 0.0 {
            (self.ok_bytes - self.ok_at_last_progress) as f64 / since
        } else {
            0.0
        };
        let mut remaining = t.non_tried + t.non_trimmed + t.non_scraped;
        if self.phase == Phase::Retrying {
            remaining += t.bad_sector;
        }
        Progress {
            phase: self.phase,
            pass: self.pass,
            direction: self.dir,
            pos: self.pos,
            domain_size: t.domain,
            rescued: t.rescued,
            non_tried: t.non_tried,
            non_trimmed: t.non_trimmed,
            non_scraped: t.non_scraped,
            bad_sector: t.bad_sector,
            bad_areas: t.bad_areas,
            pct_rescued: if t.domain == 0 {
                100.0
            } else {
                t.rescued as f64 * 100.0 / t.domain as f64
            },
            read_errors: self.read_errors,
            timeouts: self.timeouts,
            reconnects: self.reconnects,
            slow_reads: self.slow_reads,
            current_rate,
            average_rate,
            run_time_s: run,
            remaining_s: (average_rate > 0.0).then_some(remaining as f64 / average_rate),
            since_last_good_s: now.saturating_sub(self.last_good).as_secs_f64(),
        }
    }

    /// Changes the map and tells the observer.
    fn set_map(&mut self, start: u64, end: u64, status: BlockStatus) {
        self.map.set(start, end, status);
        self.obs.map_change(start, end, status);
    }

    fn emit_progress(&mut self) {
        let p = self.progress();
        self.obs.progress(&p);
        self.last_progress = self.clock.now();
        self.ok_at_last_progress = self.ok_bytes;
    }

    fn event(&mut self, kind: EventKind, message: String) {
        let e = EngineEvent {
            kind,
            message,
            progress: self.progress(),
        };
        self.obs.event(&e);
    }

    /// After every read: report progress and save the mapfile when due.
    fn tick(&mut self) -> Result<(), Halt> {
        let now = self.clock.now();
        if now.saturating_sub(self.last_progress) >= self.o.progress_interval {
            self.emit_progress();
        }
        if now.saturating_sub(self.last_save) >= self.o.mapfile_interval {
            self.save()?;
        }
        Ok(())
    }

    fn begin_pass(
        &mut self,
        phase: Phase,
        pass: u32,
        dir: Direction,
        pos: u64,
    ) -> Result<(), Halt> {
        self.phase = phase;
        self.pass = pass;
        self.dir = dir;
        self.pos = pos;
        self.save()?;
        let msg = self.status_message();
        self.event(EventKind::PassStarted, msg);
        self.emit_progress();
        Ok(())
    }

    fn end_pass(&mut self) {
        let msg = self.status_message();
        self.event(EventKind::PassFinished, msg);
    }

    // ---- I/O -----------------------------------------------------------------

    fn align_down(&self, x: u64) -> u64 {
        x / self.ss * self.ss
    }

    fn write(&mut self, pos: u64, len: usize) -> Result<(), RescueError> {
        let data = &self.buf[..len];
        let end = pos + len as u64;
        if self.o.sparse && data.iter().all(|&b| b == 0) {
            self.sparse_end = self.sparse_end.max(end);
            return Ok(());
        }
        self.sink.write_at(pos, data).map_err(RescueError::Sink)
    }

    /// Read `[pos, pos + len)`. The good part is written and marked finished; the
    /// caller marks the failed part. Checks the stop flag first.
    fn read(&mut self, pos: u64, len: u64) -> Result<ReadResult, Halt> {
        if self.stop.load(Ordering::SeqCst) {
            return Err(Halt::Interrupted);
        }
        let n = len as usize;
        let t0 = self.clock.now();
        let r = self.src.read_at(pos, &mut self.buf[..n]);
        let dt = self.clock.now().saturating_sub(t0);
        // Only whole sectors of a failed read are trusted.
        let ss = self.ss;
        let trusted = |good: usize| {
            let g = (good as u64).min(len);
            ((pos + g) / ss * ss).saturating_sub(pos)
        };
        let mut timed_out = None;
        let mut gone = false;
        let (good, failed) = match r {
            Ok(()) => (len, false),
            Err(ReadError::Media { good, error }) => {
                if self.o.read_timeout.is_some_and(|t| dt >= t) {
                    timed_out = Some(error);
                }
                (trusted(good), true)
            }
            Err(ReadError::TimedOut { good, error }) => {
                timed_out = Some(error);
                (trusted(good), true)
            }
            Err(ReadError::Gone(error)) => {
                self.source_lost(pos, len, error)?;
                gone = true;
                (0, true)
            }
            Err(ReadError::Fatal(error)) => {
                return Err(Halt::Error(RescueError::Source { pos, error }))
            }
        };
        if failed && !gone {
            self.read_errors += 1;
        }
        if let Some(error) = &timed_out {
            self.timeouts += 1;
            let msg = format!(
                "read of {len} bytes at byte {pos} timed out after {:.1} s ({error}); the area \
                 is left for a later pass",
                dt.as_secs_f64()
            );
            self.event(EventKind::ReadTimedOut, msg);
        }
        if good > 0 {
            self.write(pos, good as usize)?;
            self.set_map(pos, pos + good, BlockStatus::Finished);
            self.ok_bytes += good;
            self.last_good = self.clock.now();
        }
        Ok(ReadResult {
            good,
            failed: failed && good < len,
            suspect: timed_out.is_some() || gone,
            dt,
        })
    }

    /// The source went away during the read of `[pos, pos + len)`: stop, or
    /// let the reconnect handler wait for it (see the module docs).
    fn source_lost(&mut self, pos: u64, len: u64, error: io::Error) -> Result<(), Halt> {
        let Some(rc) = self.rc.take() else {
            return Err(Halt::Error(RescueError::Source { pos, error }));
        };
        // Callers read inside one block of one status. Mark a non-tried read
        // suspect before saving, so a crash while waiting does not lose that.
        if self.map.status_at(pos) == Some(BlockStatus::NonTried) {
            self.set_map(pos, pos + len, BlockStatus::NonTrimmed);
        }
        if let Err(e) = self.save() {
            self.rc = Some(rc);
            return Err(Halt::Error(e));
        }
        self.event(
            EventKind::SourceLost,
            format!(
                "the source went away during the read of {len} bytes at byte {pos} ({error}); \
                 the mapfile was saved"
            ),
        );
        let snapshot = self.progress();
        let obs = &mut *self.obs;
        let mut note = |kind: EventKind, message: String| {
            obs.event(&EngineEvent {
                kind,
                message,
                progress: snapshot.clone(),
            });
        };
        let outcome = rc.reconnect(
            &mut *self.src,
            &mut ReconnectCtx {
                pos,
                error: &error,
                stop: self.stop,
                clock: self.clock,
                note: &mut note,
            },
        );
        self.rc = Some(rc);
        match outcome {
            ReconnectOutcome::Resumed(at) => {
                self.reconnects += 1;
                let msg = format!(
                    "resumed with {at} (reconnect {}); the read at byte {pos} ({len} bytes) \
                     counts as failed and is left for a later pass",
                    self.reconnects
                );
                self.event(EventKind::SourceResumed, msg);
                Ok(())
            }
            ReconnectOutcome::Interrupted => Err(Halt::Interrupted),
            ReconnectOutcome::Failed(why) => Err(Halt::Error(RescueError::Source {
                pos,
                error: io::Error::new(error.kind(), format!("{error}; {why}")),
            })),
        }
    }

    fn is_slow(&self, len: u64, dt: Duration) -> bool {
        let Some(min) = self.o.min_read_rate else {
            return false;
        };
        if self.phase != Phase::Copying || self.pass > 2 {
            return false;
        }
        let now = self.clock.now();
        if now.saturating_sub(self.t_start) < self.o.slow_delay {
            return false;
        }
        let secs = dt.as_secs_f64();
        if secs <= 0.0 {
            return false;
        }
        let threshold = if min == 0 {
            let run = now.saturating_sub(self.t_start).as_secs_f64();
            if run <= 0.0 {
                return false;
            }
            self.ok_bytes as f64 / run / 10.0
        } else {
            min as f64
        };
        (len as f64 / secs) < threshold
    }

    fn next(
        &self,
        dir: Direction,
        want: impl Fn(BlockStatus) -> bool,
        pos: u64,
        dom: &Domain,
    ) -> Option<(u64, u64)> {
        if dir.fwd() {
            self.map.next_fwd(want, pos, dom)
        } else {
            self.map.next_bwd(want, pos, dom)
        }
    }

    fn any(&self, want: impl Fn(BlockStatus) -> bool, dom: &Domain) -> bool {
        self.map.next_fwd(want, 0, dom).is_some()
    }

    fn start_of(&self, dir: Direction, dom: &Domain) -> u64 {
        if dir.fwd() {
            dom.start()
        } else {
            dom.end()
        }
    }

    // ---- phases ------------------------------------------------------------

    fn run(&mut self, resume: Option<CurrentStatus>) -> Result<RescueReport, RescueError> {
        let msg = format!(
            "Rescue started: domain {} bytes, sector {} bytes, cluster {} bytes",
            self.dom.size(),
            self.ss,
            self.cluster
        );
        self.event(EventKind::RunStarted, msg);
        for b in self.map.blocks().to_vec() {
            self.obs.map_change(b.pos, b.pos + b.size, b.status);
        }
        match self.phases(resume) {
            Ok(()) => {
                self.phase = Phase::Finished;
                self.pass = 1;
                let map = self.save()?;
                self.emit_progress();
                self.event(EventKind::RunFinished, "Finished".into());
                Ok(RescueReport {
                    end: RunEnd::Finished,
                    progress: self.progress(),
                    map,
                })
            }
            Err(Halt::Interrupted) => {
                self.interrupted = true;
                let map = self.save()?;
                self.emit_progress();
                self.event(EventKind::Interrupted, "Interrupted by user".into());
                Ok(RescueReport {
                    end: RunEnd::Interrupted,
                    progress: self.progress(),
                    map,
                })
            }
            Err(Halt::Error(e)) => {
                let saved = match self.save() {
                    Ok(_) => "the mapfile was saved".to_string(),
                    Err(se) => format!("the mapfile could not be saved: {se}"),
                };
                self.event(EventKind::Failed, format!("{e}; {saved}"));
                Err(e)
            }
        }
    }

    fn phases(&mut self, resume: Option<CurrentStatus>) -> Result<(), Halt> {
        let resume = resume.filter(|c| {
            matches!(
                c.phase,
                Phase::Copying
                    | Phase::Trimming
                    | Phase::Sweeping
                    | Phase::Scraping
                    | Phase::Retrying
            )
        });
        let at = |p: Phase| {
            resume
                .filter(|c| c.phase == p)
                .map(|c| (c.pass.unwrap_or(1).max(1), c.pos))
        };
        if resume.is_none() || at(Phase::Copying).is_some() {
            self.copying(at(Phase::Copying))?;
        }
        if !self.o.no_trim {
            self.trimming()?;
        }
        if !self.o.no_sweep {
            self.sweeping()?;
        }
        if !self.o.no_scrape {
            self.scraping()?;
        }
        self.retrying(at(Phase::Retrying))
    }

    fn copying(&mut self, resume: Option<(u32, u64)>) -> Result<(), Halt> {
        let d1 = self.base;
        let d2 = if self.o.unidirectional {
            d1
        } else {
            d1.reversed()
        };
        let (first, rpos) = match resume {
            Some((p, pos)) => (p, Some(pos)),
            None => (1, None),
        };
        let pos_for = |p: u32| if p == first { rpos } else { None };
        if first <= 1 {
            self.copy_pass1(d1, pos_for(1))?;
        }
        if first <= 2 {
            let dom2 = self.dom.subtract(&Domain::from_ranges(self.slow1.clone()));
            self.copy_blocks(2, d2, &dom2, true, pos_for(2))?;
        }
        if first <= 3 {
            let dom3 = self.dom.intersect(&Domain::from_ranges(self.slow1.clone()));
            self.copy_blocks(3, d1, &dom3, false, pos_for(3))?;
        }
        let dom4 = self.dom.intersect(&Domain::from_ranges(self.slow2.clone()));
        self.copy_blocks(4, d2, &dom4, false, pos_for(4))
    }

    /// Copying pass 1: clusters, skipping after errors and slow reads.
    fn copy_pass1(&mut self, dir: Direction, start: Option<u64>) -> Result<(), Halt> {
        let dom = self.dom.clone();
        if !self.any(is(BlockStatus::NonTried), &dom) {
            return Ok(());
        }
        let mut pos = start.unwrap_or_else(|| self.start_of(dir, &dom));
        self.begin_pass(Phase::Copying, 1, dir, pos)?;
        let mut skip = self.skip_init;
        while let Some((b0, b1)) = self.next(dir, is(BlockStatus::NonTried), pos, &dom) {
            let n = self.cluster.min(b1 - b0);
            let (rs, re) = if dir.fwd() {
                (b0, b0 + n)
            } else {
                (b1 - n, b1)
            };
            self.pos = if dir.fwd() { rs } else { re };
            let r = self.read(rs, n)?;
            let mut jump = 0;
            if r.failed {
                self.set_map(rs + r.good, re, BlockStatus::NonTrimmed);
                jump = skip;
                skip = (skip * 2).min(self.skip_max);
            } else if self.is_slow(n, r.dt) {
                self.slow_reads += 1;
                jump = skip;
                if skip > 0 {
                    let range = if dir.fwd() {
                        (re, re.saturating_add(skip))
                    } else {
                        (rs.saturating_sub(skip), rs)
                    };
                    self.slow1.push(range);
                }
                skip = (skip * 2).min(self.skip_max);
            } else {
                skip = self.skip_init;
            }
            pos = if dir.fwd() {
                re.saturating_add(jump)
            } else {
                rs.saturating_sub(jump)
            };
            self.tick()?;
        }
        self.end_pass();
        Ok(())
    }

    /// Copying passes 2 to 4: each non-tried block in `dom`, in clusters, up to
    /// its first error; with `slow_skip`, also skipping beyond slow reads.
    fn copy_blocks(
        &mut self,
        pass: u32,
        dir: Direction,
        dom: &Domain,
        slow_skip: bool,
        start: Option<u64>,
    ) -> Result<(), Halt> {
        if !self.any(is(BlockStatus::NonTried), dom) {
            return Ok(());
        }
        let mut pos = start.unwrap_or_else(|| self.start_of(dir, dom));
        self.begin_pass(Phase::Copying, pass, dir, pos)?;
        while let Some((b0, b1)) = self.next(dir, is(BlockStatus::NonTried), pos, dom) {
            let (mut lo, mut hi) = (b0, b1);
            let mut skip = self.skip_init;
            while lo < hi {
                let n = self.cluster.min(hi - lo);
                let (rs, re) = if dir.fwd() {
                    (lo, lo + n)
                } else {
                    (hi - n, hi)
                };
                self.pos = if dir.fwd() { rs } else { re };
                let r = self.read(rs, n)?;
                if r.failed {
                    self.set_map(rs + r.good, re, BlockStatus::NonTrimmed);
                    self.tick()?;
                    break;
                }
                if dir.fwd() {
                    lo = re;
                } else {
                    hi = rs;
                }
                if slow_skip && self.is_slow(n, r.dt) {
                    self.slow_reads += 1;
                    if skip > 0 && lo < hi {
                        let range = if dir.fwd() {
                            (lo, lo.saturating_add(skip).min(hi))
                        } else {
                            (hi.saturating_sub(skip).max(lo), hi)
                        };
                        self.slow2.push(range);
                        if dir.fwd() {
                            lo = range.1;
                        } else {
                            hi = range.0;
                        }
                    }
                    skip = (skip * 2).min(self.skip_max);
                } else {
                    skip = self.skip_init;
                }
                self.tick()?;
            }
            pos = if dir.fwd() { b1 } else { b0 };
        }
        self.end_pass();
        Ok(())
    }

    /// Trim one non-trimmed block `[b0, b1)` (see the module docs).
    fn trim_block(&mut self, b0: u64, b1: u64) -> Result<(), Halt> {
        let (mut lo, mut hi) = (b0, b1);
        if lo > 0 && self.map.status_at(lo - 1) == Some(BlockStatus::Finished) {
            while lo < hi {
                let s1 = (self.align_down(lo) + self.ss).min(hi);
                self.pos = lo;
                let r = self.read(lo, s1 - lo)?;
                if r.failed {
                    self.set_map(lo + r.good, s1, trim_fail(&r));
                }
                lo = s1;
                self.tick()?;
                if r.failed {
                    break;
                }
            }
        }
        if lo < hi && self.map.status_at(hi) == Some(BlockStatus::Finished) {
            while hi > lo {
                let s0 = self.align_down(hi - 1).max(lo);
                self.pos = hi;
                let r = self.read(s0, hi - s0)?;
                if r.failed {
                    self.set_map(s0 + r.good, hi, trim_fail(&r));
                }
                hi = s0;
                self.tick()?;
                if r.failed {
                    break;
                }
            }
        }
        if lo < hi {
            let untried = |p: u64| {
                self.map.status_at(p) == Some(BlockStatus::NonTried) && self.dom.contains(p)
            };
            if !((lo > 0 && untried(lo - 1)) || untried(hi)) {
                self.set_map(lo, hi, BlockStatus::NonScraped);
            }
        }
        Ok(())
    }

    fn trim_all(&mut self, dir: Direction) -> Result<(), Halt> {
        let dom = self.dom.clone();
        let mut pos = self.start_of(dir, &dom);
        while let Some((b0, b1)) = self.next(dir, is(BlockStatus::NonTrimmed), pos, &dom) {
            self.trim_block(b0, b1)?;
            pos = if dir.fwd() { b1 } else { b0 };
        }
        Ok(())
    }

    fn trimming(&mut self) -> Result<(), Halt> {
        let dom = self.dom.clone();
        if !self.any(is(BlockStatus::NonTrimmed), &dom) {
            return Ok(());
        }
        let dir = self.base;
        let start = self.start_of(dir, &dom);
        self.begin_pass(Phase::Trimming, 1, dir, start)?;
        self.trim_all(dir)?;
        self.end_pass();
        Ok(())
    }

    fn sweeping(&mut self) -> Result<(), Halt> {
        let dom = self.dom.clone();
        if !self.any(is(BlockStatus::NonTried), &dom) {
            return Ok(());
        }
        let dir = self.base;
        let mut pos = self.start_of(dir, &dom);
        self.begin_pass(Phase::Sweeping, 1, dir, pos)?;
        while let Some((b0, b1)) = self.next(dir, is(BlockStatus::NonTried), pos, &dom) {
            let (mut lo, mut hi) = (b0, b1);
            while lo < hi {
                let n = self.cluster.min(hi - lo);
                let (rs, re) = if dir.fwd() {
                    (lo, lo + n)
                } else {
                    (hi - n, hi)
                };
                self.pos = if dir.fwd() { rs } else { re };
                let r = self.read(rs, n)?;
                if r.failed {
                    self.set_map(rs + r.good, re, BlockStatus::NonTrimmed);
                }
                if dir.fwd() {
                    lo = re;
                } else {
                    hi = rs;
                }
                self.tick()?;
            }
            pos = if dir.fwd() { b1 } else { b0 };
        }
        if !self.o.no_trim {
            self.trim_all(dir)?;
        }
        self.end_pass();
        Ok(())
    }

    /// Read `[b0, b1)` one sector at a time in `dir`; failed sectors get `fail`
    /// (or keep their status when `None`).
    fn sectors(
        &mut self,
        dir: Direction,
        b0: u64,
        b1: u64,
        fail: Option<BlockStatus>,
    ) -> Result<(), Halt> {
        let (mut lo, mut hi) = (b0, b1);
        while lo < hi {
            let (s0, s1) = if dir.fwd() {
                (lo, (self.align_down(lo) + self.ss).min(hi))
            } else {
                (self.align_down(hi - 1).max(lo), hi)
            };
            self.pos = if dir.fwd() { s0 } else { s1 };
            let r = self.read(s0, s1 - s0)?;
            if r.failed {
                if let Some(st) = fail {
                    self.set_map(s0 + r.good, s1, st);
                }
            }
            if dir.fwd() {
                lo = s1;
            } else {
                hi = s0;
            }
            self.tick()?;
        }
        Ok(())
    }

    fn scraping(&mut self) -> Result<(), Halt> {
        let no_trim = self.o.no_trim;
        let want = move |s: BlockStatus| {
            s == BlockStatus::NonScraped || (no_trim && s == BlockStatus::NonTrimmed)
        };
        let dom = self.dom.clone();
        if !self.any(want, &dom) {
            return Ok(());
        }
        let dir = self.base;
        let mut pos = self.start_of(dir, &dom);
        self.begin_pass(Phase::Scraping, 1, dir, pos)?;
        while let Some((b0, b1)) = self.next(dir, want, pos, &dom) {
            self.sectors(dir, b0, b1, Some(BlockStatus::BadSector))?;
            pos = if dir.fwd() { b1 } else { b0 };
        }
        self.end_pass();
        Ok(())
    }

    fn retrying(&mut self, resume: Option<(u32, u64)>) -> Result<(), Halt> {
        let dom = self.dom.clone();
        let (first, rpos) = match resume {
            Some((p, pos)) => (p, Some(pos)),
            None => (1, None),
        };
        let mut k = first;
        while k <= self.o.retry_passes && self.any(is(BlockStatus::BadSector), &dom) {
            let dir = if self.o.unidirectional || k % 2 == 0 {
                self.base
            } else {
                self.base.reversed()
            };
            let mut pos = match rpos {
                Some(p) if k == first => p,
                _ => self.start_of(dir, &dom),
            };
            self.begin_pass(Phase::Retrying, k, dir, pos)?;
            while let Some((b0, b1)) = self.next(dir, is(BlockStatus::BadSector), pos, &dom) {
                self.sectors(dir, b0, b1, None)?;
                pos = if dir.fwd() { b1 } else { b0 };
            }
            self.end_pass();
            if k == u32::MAX {
                break;
            }
            k += 1;
        }
        Ok(())
    }
}
