// SPDX-License-Identifier: GPL-3.0-or-later
//! `optical read`: multi-pass reading of an optical disc into a sample store.
//!
//! - **Forward pass** over LBAs never read: chunks of `chunk` sectors, aligned to
//!   multiples of the chunk size (a multiple of 16 keeps DVD ECC blocks whole).
//!   With skipping (the default, see below) a chunk that fails is left untried
//!   and the read jumps ahead; without it, a chunk that fails is re-read one
//!   sector at a time, so every LBA ends with a sample: data (with C2 pointers
//!   for raw CD reads) or a failure with its sense data.
//! - **Retry passes** read only the LBAs that [`plan_retries`] still wants (not
//!   recovered, optionally under a sample limit), forwards or in reverse. Each
//!   LBA is read at most once per pass, so a pass is always bounded.
//! - Every pass has its own pass number (the store's next free one), so a later
//!   run appends new passes to the same store: that is the resume. LBAs a stopped
//!   run never reached are still untried and get the forward treatment.
//! - The store is synced every `sync_every` samples and before returning,
//!   including when interrupted.
//!
//! Whether an LBA is recovered is decided by the merge engine on all its samples
//! ([`CdCheck`] for raw CD: EDC/ECC and header address; [`CookedCheck`] for
//! cooked reads: the drive's own ECC; [`DvdRawCheck`] for raw DVD sectors),
//! with cross-source voting ([`merge_config`]).
//!
//! # Skipping and gap filling (ddrescue-style, on by default)
//!
//! A sector the drive cannot correct costs it seconds of internal retries
//! (about 20 s per L-EC-uncorrectable sector on an ASUS BW-16D1HT), so reading
//! a scratched or sanded area sector by sector in the first pass can take
//! hours before the rest of the disc has been read once. With `skip`:
//!
//! - **Sweep** (the first pass of a run): a failed chunk is not split. It stays
//!   untried, and the next read is half the size (down to 4 sectors), so
//!   periodic damage (a sanded ring: 2 bad sectors every 20 on a real CD-R,
//!   2026-12-22) does not fail every chunk and leave the area unread; after
//!   two chunks' worth of good sectors in a row the size doubles again, up to
//!   the chunk size. Only
//!   when 3 reads in a row have failed (the last at the smallest size) does
//!   the read jump ahead: the jump starts at the chunk size, doubles after
//!   each further failed read up to `skip_max` (default: 1/128 of the range,
//!   at least the chunk size, at most 65536) and halves after each read that
//!   succeeds. So a solid bad area costs 3 failed reads before the jumps
//!   start. The failed and jumped-over sectors stay untried.
//! - **Fill** (later passes, or the same pass when the run has one pass): every
//!   untried gap is read inwards from both edges: from the left edge forwards and
//!   from the right edge backwards, in reads that double after a success (up to
//!   the chunk size) and drop to single sectors after a failure. A failed single
//!   sector is recorded; after 3 of them in a row (a solid bad area) the fill
//!   switches to the other edge, so good sectors on both sides come first and
//!   the bad ones are met once each. Isolated bad sectors (spread damage) do
//!   not switch edges: on a real drive each switch is a seek across the gap. Untried gaps
//!   are read before failed sectors are retried (the retry part of the pass
//!   comes after).
//! - `gap_time`: at most this long per gap per pass; the rest of the gap stays
//!   untried for the next pass, so one bad area cannot hold up the others.
//!
//! Failed reads that took longer than [`SLOW_FAILURE`] are counted
//! (`slow_failures`): the drive's own retries are slow, and lowering them
//! (`--allow-drive-state --drive-retries N`) makes each bad sector fail fast;
//! `--sweep-drive-retries N` lowers them for the sweep and fill reads only,
//! through the phase hook, and keeps the retry reads at `--drive-retries` or
//! the drive's own count.
//!
//! # Wrong read mode (ILLEGAL REQUEST)
//!
//! A read the drive refuses at once with ILLEGAL REQUEST (sense key 5) is not
//! damage: the sector cannot be read this way. The common cases are a cooked
//! READ (10) of a Mode 2 Form 2 sector (Video CD, Picture CD: 05/64/00 ILLEGAL
//! MODE FOR THIS TRACK; about 0.7 s per refusal on an ASUS BW-16D1HT, so a
//! Video CD read cooked one sector at a time would take some 10 hours) and the
//! unrecorded gap between the sessions of a multi-session CD (05/64/00 on the
//! same drive). Such sectors are recorded as failed with their sense, counted
//! as *wrong mode* (not as damage) and **never retried**:
//!
//! - **Raw fallback** (cooked reads of a CD, on by default when the drive has
//!   the CD Read feature): the refused chunk is read once more with READ CD
//!   (raw 2352 bytes, no C2). Mode 1 and Mode 2 Form 1 sectors whose header
//!   address and EDC check give their 2048 bytes of user data as a sample
//!   (method `read-cd-raw-user`); Form 2, formless Mode 2 and Mode 0 sectors are
//!   recorded as wrong mode (05/64/00, method `read-cd-raw-user`), as are
//!   sectors without a sync pattern (audio); anything
//!   else is read cooked, one sector at a time, so the drive decides. After a
//!   chunk with wrong-mode sectors the following chunks are read raw directly
//!   until one holds none (a Form 2 track costs one READ CD per chunk, not a
//!   refusal per sector).
//! - **Runs of refusals**: when the chunk before was refused entirely, a
//!   refused chunk is not split into single sectors; only its last sector is
//!   tried alone. If that is refused too, the whole chunk counts as refused
//!   (the session gap: one or two commands per chunk). Otherwise it is read
//!   one sector at a time, so the first readable sectors after a gap are found.
//!
//! # Retry strategy (M8.2, opt-in)
//!
//! - `fua`: cooked retry reads use READ (12) with FUA = 1 (MMC-6 6.15), and
//!   OmniDrive retry reads set READ DISC RAW's FUA bit, so a retry reads the
//!   medium and not the drive's cache. Samples carry the method `read12-fua`.
//! - `vary`: retry pass *k* of this run reads each bad LBA within a window of
//!   1, 2, 4, 8 or 16 sectors (cycling with *k*, at most the chunk size),
//!   approaching from below (window ending at the LBA, ascending order) on
//!   even passes and from above (window starting at the LBA, descending order)
//!   on odd ones, so the drive's servo and read-ahead meet the sector
//!   differently each time. A window that reads gives samples for all its
//!   sectors; one that fails is recorded against the target LBA only.
//! - `budget`: at most this many retry reads per bad range (a run of
//!   neighbouring unrecovered LBAs) in this run; the rest of the range is left
//!   for another drive or a later run, and listed in the report.
//!
//! With the opt-in drive-state control (`--allow-drive-state`), a
//! [`PhaseHook`] runs before the first read of each phase: forward reads (the
//! chunks and their single-sector fallback) and retry reads (re-reads of LBAs
//! not yet recovered). It sets the read speed for the phase; the speed is
//! recorded in each sample's source and in the pass report.
//!
//! A [`MapObserver`] sees every LBA whose state changed (recovered, bad, wrong
//! mode), for a live sector map.
//!
//! Stops the run (after syncing) on NOT READY, a medium change (UNIT ATTENTION
//! 28h) or medium removal (3Ah), and after 8 consecutive transport failures that
//! are not medium errors. A UNIT ATTENTION for a reset is retried once.
//!
//! A short transfer (fewer bytes than asked, without sense data) fails the
//! sectors of that command like a medium error, and its partial data is
//! dropped. Some USB bridges answer an unreadable sector this way: a Panasonic
//! UJ272 behind a USB 2.0 bridge (Buffalo BRXL-PT6U2V) returned 598 of 2646
//! bytes with GOOD status for sectors of a sanded CD-R (2026-12-22). Short
//! transfers do not count towards the 8 transport failures; only a long run of
//! them ([`MAX_CONSECUTIVE_SHORT_TRANSFERS`]) stops the run.
//!
//! The same bridge cut **every** one-sector READ CD with C2 error flags (2646
//! bytes) short, also of good sectors, while two sectors, no C2, or C2 with
//! the block error byte (2648 bytes) read fine. So when a one-sector raw read
//! with C2 flags comes back short, it is sent again with the C2 and block
//! error layout (MMC-6 Table 355); when that reads, the run keeps that layout
//! (`c2_block_fallback` in the report). After [`C2_BLOCK_TRIES`] such tries
//! that did not help, it stops trying.
//!
//! Provenance: original code; MMC-6 READ CD / READ (10) / READ (12) as in
//! `drivesalvage-transport::mmc`, C2 layout MMC-6 Table 355, sector layouts
//! ECMA-130 (through `drivesalvage-cdsector`); OmniDrive READ DISC RAW as in
//! `drivesalvage-transport::allow_ext` (public wiki).

use std::ops::Range;
use std::time::{Duration, Instant};

use serde::Serialize;

use drivesalvage_cdsector::{analyze, BitOrder, C2Map, Mode as CdMode, Msf, SyncStatus};
use drivesalvage_merge::{
    plan_retries, retry_lbas, CdCheck, Class, CookedCheck, DvdRawCheck, MergeConfig, Merger,
    NoCheck, ReadOutcome, ReadSample, RetryOptions, SampleStore, SectorStatus, SectorSummary,
    SourceId,
};
use drivesalvage_transport::allow_ext::{
    read12_fua, OmniDisc, OmniRead, VendorCommandSet, OMNI_C2_LEN,
};
use drivesalvage_transport::mmc::{
    C2Field, ReadCdRequest, CD_RAW, KEY_ILLEGAL_REQUEST, KEY_NOT_READY, KEY_UNIT_ATTENTION,
    MMC_BLOCK,
};
use drivesalvage_transport::{MmcCommand, Transport, TransportError};

/// Consecutive non-medium transport failures that stop a run.
const MAX_CONSECUTIVE_HOST_ERRORS: u32 = 8;
/// Consecutive short transfers (see the module notes) that stop a run: a
/// damaged area gives runs of a few dozen, a broken link gives nothing else.
const MAX_CONSECUTIVE_SHORT_TRANSFERS: u32 = 512;
/// Short one-sector C2 reads re-sent with the block error layout before the
/// fallback is given up (see the module notes).
const C2_BLOCK_TRIES: u32 = 8;
/// The sense recorded for a sector a raw read identified as not readable
/// cooked: ILLEGAL REQUEST, ILLEGAL MODE FOR THIS TRACK.
pub const WRONG_MODE_SENSE: (u8, u8, u8) = (KEY_ILLEGAL_REQUEST, 0x64, 0x00);
/// A failed read that took longer than this counts as slow (drive-internal
/// retries).
pub const SLOW_FAILURE: Duration = Duration::from_secs(5);
/// Window sizes of varied retry reads.
const RETRY_WINDOWS: [u32; 5] = [1, 2, 4, 8, 16];

/// How sectors are read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// READ CD, 2352-byte raw sectors, CD only.
    Raw,
    /// READ (10) or READ (12), 2048-byte sectors.
    Cooked,
    /// OmniDrive READ DISC RAW (C0h): CD 2352, DVD 2064, BD 2070 bytes.
    OmniRaw,
}

/// The opt-in retry strategy (M8.2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct RetryStrategy {
    /// Retry reads bypass the drive's cache (READ (12) FUA, or READ DISC RAW FUA).
    pub fua: bool,
    /// Vary the transfer size and the approach direction per retry pass.
    pub vary: bool,
    /// Most retry reads per bad range in this run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<u32>,
}

/// Reader settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReaderConfig {
    pub mode: Mode,
    pub range: Range<i64>,
    /// Passes in this run (the first one that finds untried LBAs is the forward
    /// pass). At least 1.
    pub passes: u32,
    pub reverse_retries: bool,
    /// Sectors per forward read.
    pub chunk: u32,
    /// Raw mode: the C2 field to request.
    pub c2: C2Field,
    pub c2_order: BitOrder,
    pub c2_shift: isize,
    /// Cooked mode: READ (12) instead of READ (10).
    pub read12: bool,
    /// Skip LBAs that already have this many samples.
    pub max_samples: Option<u32>,
    /// Drive identity for the sample source.
    pub drive: String,
    /// Sync the store after this many samples.
    pub sync_every: u32,
    /// Lowest pass number to use (0 = the store's next). A recovery project sets
    /// it so pass numbers stay unique across the whole project.
    pub first_pass: u32,
    /// Cooked mode on a CD: read chunks refused with ILLEGAL REQUEST again with
    /// READ CD (see the module docs).
    pub raw_fallback: bool,
    /// Retry strategy.
    pub retry: RetryStrategy,
    /// [`Mode::OmniRaw`]: the READ DISC RAW request (its FUA bit is set per
    /// read). The caller has identified the drive as OmniDrive.
    pub omni: Option<OmniRead>,
    /// Read only LBAs in these ranges (`optical recover`: the bad ranges left
    /// by the drives before); `None` = the whole range.
    pub only: Option<Vec<Range<i64>>>,
    /// Identical reads without C2 errors that confirm an audio sector
    /// (`--agree N`; 0 off).
    pub agree: u32,
    /// Skip failed chunks in the first pass and fill the gaps later (see the
    /// module docs); off: a failed chunk is read sector by sector at once.
    pub skip: bool,
    /// Largest jump while skipping; `None`: 1/128 of the range (at least the
    /// chunk size, at most 65536).
    pub skip_max: Option<u32>,
    /// Most time per gap per pass while filling gaps.
    pub gap_time: Option<Duration>,
    /// A failed read slower than this counts as slow ([`SLOW_FAILURE`]).
    pub slow_failure: Duration,
}

impl ReaderConfig {
    /// A configuration with every option at its default.
    pub fn new(mode: Mode, range: Range<i64>, drive: impl Into<String>) -> ReaderConfig {
        ReaderConfig {
            mode,
            range,
            passes: 1,
            reverse_retries: false,
            chunk: 32,
            c2: C2Field::None,
            c2_order: BitOrder::MsbFirst,
            c2_shift: 0,
            read12: false,
            max_samples: None,
            drive: drive.into(),
            sync_every: 64,
            first_pass: 0,
            raw_fallback: false,
            retry: RetryStrategy::default(),
            omni: None,
            only: None,
            agree: drivesalvage_merge::DEFAULT_AGREE_READS,
            skip: true,
            skip_max: None,
            gap_time: None,
            slow_failure: SLOW_FAILURE,
        }
    }

    /// The largest jump while skipping.
    fn skip_limit(&self) -> i64 {
        let len = self.range.end - self.range.start;
        let auto = (len / 128).clamp(i64::from(self.chunk), 65536.max(i64::from(self.chunk)));
        self.skip_max.map_or(auto, |m| i64::from(m.max(self.chunk)))
    }

    /// Whether `lba` may be read in this run.
    fn wanted(&self, lba: i64) -> bool {
        self.only
            .as_ref()
            .is_none_or(|v| v.iter().any(|r| r.contains(&lba)))
    }

    /// Bytes per sector stored in the sample store.
    pub fn sector_size(&self) -> usize {
        match self.mode {
            Mode::Raw => CD_RAW,
            Mode::Cooked => MMC_BLOCK,
            Mode::OmniRaw => self.omni.map_or(CD_RAW, |o| o.main_len()),
        }
    }

    /// Bytes per sector on the wire.
    fn wire_size(&self) -> usize {
        match self.mode {
            Mode::Raw => CD_RAW + self.c2.len(),
            Mode::Cooked => MMC_BLOCK,
            Mode::OmniRaw => self.omni.map_or(CD_RAW, |o| o.wire_len()),
        }
    }

    /// The read method recorded in each sample's source.
    pub fn method(&self) -> String {
        match self.mode {
            Mode::Cooked if self.read12 => "read12".into(),
            Mode::Cooked => "read10".into(),
            Mode::OmniRaw => match self.omni {
                Some(o) => {
                    let d = match o.disc {
                        OmniDisc::Cd => "cd",
                        OmniDisc::Dvd => "dvd",
                        OmniDisc::Bd => "bd",
                    };
                    let c2 = if o.c2 { "-c2" } else { "" };
                    format!("omnidrive-raw-{d}{c2}")
                }
                None => "omnidrive-raw".into(),
            },
            Mode::Raw => {
                let base = match self.c2 {
                    C2Field::None => "read-cd-raw",
                    C2Field::Flags => "read-cd-raw-c2",
                    C2Field::FlagsAndBlockError => "read-cd-raw-c2b",
                };
                if self.c2 != C2Field::None
                    && (self.c2_order != BitOrder::MsbFirst || self.c2_shift != 0)
                {
                    let o = match self.c2_order {
                        BitOrder::MsbFirst => "msb",
                        BitOrder::LsbFirst => "lsb",
                    };
                    format!("{base}({o},{:+})", self.c2_shift)
                } else {
                    base.into()
                }
            }
        }
    }
}

/// Which part of a pass a read belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadPhase {
    /// Chunked reads of LBAs never read, with their single-sector fallback.
    Forward,
    /// Single-sector re-reads of LBAs not yet recovered.
    Retry,
}

/// The read speed in effect for a phase (opt-in speed control).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SpeedUsed {
    /// Requested kB/s; 0 = the drive's default (maximum).
    pub requested_kbps: u32,
    /// What the drive reported after the change (GET PERFORMANCE), if it did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accepted_kbps: Option<u32>,
}

/// Runs before the first read of each phase, whenever the phase changes. It
/// may change drive settings (the opt-in speed control) and returns the speed
/// in effect, or `None` when the speed is not controlled. An `Err` stops the
/// run.
pub trait PhaseHook<T: ?Sized> {
    fn enter(&mut self, dev: &mut T, phase: ReadPhase) -> Result<Option<SpeedUsed>, String>;
}

/// No drive-state control: the drive chooses its speed.
pub struct NoHook;

impl<T: ?Sized> PhaseHook<T> for NoHook {
    fn enter(&mut self, _: &mut T, _: ReadPhase) -> Result<Option<SpeedUsed>, String> {
        Ok(None)
    }
}

/// The state of one LBA for a sector map.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SectorMark {
    /// Never read.
    Untried,
    /// Recovered (the merge engine accepts it).
    Recovered,
    /// Read, not recovered.
    Bad,
    /// Not readable in this read mode (ILLEGAL REQUEST); not retried.
    WrongMode,
}

impl SectorMark {
    /// The character of the progress map feed (docs/PROGRESS.md).
    pub fn as_char(self) -> char {
        match self {
            SectorMark::Untried => '?',
            SectorMark::Recovered => '+',
            SectorMark::Bad => '-',
            SectorMark::WrongMode => 'M',
        }
    }
}

/// Receives the state of LBAs as it changes: once for the whole range at the
/// start, then for each LBA a read touched.
pub trait MapObserver {
    /// The range and sector size of the run, before the first `marks`.
    fn range(&mut self, _first: i64, _end: i64, _sector_size: usize) {}
    fn marks(&mut self, first: i64, marks: &[SectorMark]);
}

/// No live map.
pub struct NoMap;

impl MapObserver for NoMap {
    fn marks(&mut self, _: i64, _: &[SectorMark]) {}
}

/// Statistics of one pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PassReport {
    pub pass: u32,
    /// LBAs read by the forward (chunked) part.
    pub forward_sectors: u64,
    /// LBAs re-read one at a time.
    pub retry_sectors: u64,
    pub commands: u64,
    pub data_samples: u64,
    pub failed_samples: u64,
    /// Reads that completed with RECOVERED ERROR.
    pub recovered_errors: u64,
    /// Recovered LBAs in the range after this pass.
    pub recovered_after: u64,
    /// Read speed of the forward reads (opt-in speed control only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forward_speed: Option<SpeedUsed>,
    /// Read speed of the retry reads (opt-in speed control only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_speed: Option<SpeedUsed>,
    /// Sectors recorded as not readable in this mode (ILLEGAL REQUEST); they
    /// are also in `failed_samples`.
    #[serde(skip_serializing_if = "is_zero")]
    pub wrong_mode_samples: u64,
    /// Cooked reads: sectors whose user data came from the raw fallback.
    #[serde(skip_serializing_if = "is_zero")]
    pub raw_fallback_sectors: u64,
    /// Retry reads sent with FUA.
    #[serde(skip_serializing_if = "is_zero")]
    pub fua_reads: u64,
    /// Retry LBAs skipped because their range's retry budget was spent.
    #[serde(skip_serializing_if = "is_zero")]
    pub budget_skipped: u64,
    /// Sweep: sectors of failed chunks and jumped over, left untried for the
    /// gap filling.
    #[serde(skip_serializing_if = "is_zero")]
    pub skipped_sectors: u64,
    /// Fill: sectors of gaps left untried when their `gap_time` ran out.
    #[serde(skip_serializing_if = "is_zero")]
    pub deferred_sectors: u64,
    /// Sweep: reads made smaller than the chunk size after a failed chunk
    /// (periodic damage).
    #[serde(skip_serializing_if = "is_zero")]
    pub smaller_reads: u64,
    /// Failed reads that took longer than [`SLOW_FAILURE`].
    #[serde(skip_serializing_if = "is_zero")]
    pub slow_failures: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Result of a read run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReadReport {
    pub mode: Mode,
    pub method: String,
    pub drive: String,
    pub sector_size: usize,
    /// `[first, end)`.
    pub range: [i64; 2],
    pub sectors: u64,
    /// Recovered LBAs before this run (from the store).
    pub recovered_before: u64,
    pub passes: Vec<PassReport>,
    pub recovered: u64,
    /// Read at least once, not recovered (wrong-mode sectors excluded).
    pub unrecovered: u64,
    pub untried: u64,
    /// `[first, end)` runs of LBAs read but not recovered (wrong mode excluded).
    pub unrecovered_ranges: Vec<[i64; 2]>,
    /// Sectors not readable in this mode (ILLEGAL REQUEST): Form 2 sectors in
    /// a cooked read, gaps between sessions. Not damage, never retried.
    pub wrong_mode: u64,
    /// `[first, end)` runs of wrong-mode LBAs.
    pub wrong_mode_ranges: Vec<[i64; 2]>,
    /// The retry strategy in effect.
    pub retry: RetryStrategy,
    /// Bad ranges whose retry budget was spent in this run.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub budget_exhausted: Vec<[i64; 2]>,
    pub interrupted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
    /// What the opt-in drive-state control set and restored.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drive_state: Option<super::drivestate::DriveStateReport>,
    /// Failed reads that took longer than [`SLOW_FAILURE`] (all passes).
    #[serde(skip_serializing_if = "is_zero")]
    pub slow_failures: u64,
    /// The longest failed read, in milliseconds.
    #[serde(skip_serializing_if = "is_zero")]
    pub slowest_failure_ms: u64,
    /// One-sector C2 reads came back short and the run switched to the C2
    /// and block error layout, which read (a USB bridge quirk).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub c2_block_fallback: bool,
    /// Commands the drive did not answer within their timeout plus the
    /// stall grace ([`crate::stall`]); filled in by the caller that owns the
    /// transport.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stalls: Vec<crate::stall::StallEntry>,
}

/// Progress events for the caller to display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    PassStart {
        pass: u32,
        forward: u64,
        retries: u64,
    },
    Progress {
        pass: u32,
        lba: i64,
        done: u64,
        total: u64,
        failed: u64,
    },
    /// One single-sector read failed (not sent for wrong-mode sectors, which
    /// the pass report counts).
    Failed {
        pass: u32,
        lba: i64,
        sense: Option<(u8, u8, u8)>,
    },
    PassEnd(PassReport),
}

/// Merges all samples of one LBA and returns its class.
trait Judge {
    fn class(&self, lba: i64, samples: &[ReadSample]) -> Class;
}

impl<C: drivesalvage_merge::SectorCheck> Judge for Merger<C> {
    fn class(&self, lba: i64, samples: &[ReadSample]) -> Class {
        self.merge_sector(lba, samples).status.class()
    }
}

/// The merge configuration of reads: cross-source voting on (several drives,
/// speeds and methods feed one project).
pub fn merge_config() -> MergeConfig {
    merge_config_agree(drivesalvage_merge::DEFAULT_AGREE_READS)
}

/// [`merge_config`] with `agree` identical clean reads confirming an
/// uncheckable (audio) sector; 0 turns that off.
pub fn merge_config_agree(agree: u32) -> MergeConfig {
    MergeConfig {
        balance_sources: true,
        agree_reads: agree,
        ..MergeConfig::default()
    }
}

fn judge(cfg: &ReaderConfig) -> Box<dyn Judge> {
    let ss = cfg.sector_size();
    match (cfg.mode, ss) {
        (Mode::Cooked, _) => Box::new(Merger::new(MMC_BLOCK, CookedCheck, merge_config())),
        (_, CD_RAW) => Box::new(Merger::new(
            CD_RAW,
            CdCheck::new(),
            merge_config_agree(cfg.agree),
        )),
        (_, drivesalvage_merge::DVD_RAW_SECTOR) => {
            Box::new(Merger::new(ss, DvdRawCheck::default(), merge_config()))
        }
        _ => Box::new(Merger::new(ss, NoCheck, merge_config_agree(cfg.agree))),
    }
}

fn recovered(c: Option<Class>) -> bool {
    matches!(
        c,
        Some(Class::Verified | Class::Repaired | Class::Searched | Class::Agreed)
    )
}

/// Whether the samples say "not readable this way": no data, and a failure
/// with ILLEGAL REQUEST.
pub fn is_wrong_mode(samples: &[ReadSample]) -> bool {
    samples.iter().all(|s| s.bytes().is_none())
        && samples.iter().any(|s| {
            matches!(s.outcome, ReadOutcome::Failed { sense: Some((k, _, _)) } if k == KEY_ILLEGAL_REQUEST)
        })
}

/// Per-LBA knowledge during a run.
struct State {
    first: i64,
    /// `None` = never read.
    class: Vec<Option<Class>>,
    samples: Vec<u32>,
    data: Vec<u32>,
    wrong_mode: Vec<bool>,
}

impl State {
    fn idx(&self, lba: i64) -> usize {
        (lba - self.first) as usize
    }

    fn recovered_count(&self) -> u64 {
        self.class.iter().filter(|c| recovered(**c)).count() as u64
    }

    fn mark(&self, i: usize) -> SectorMark {
        match self.class[i] {
            None => SectorMark::Untried,
            c if recovered(c) => SectorMark::Recovered,
            _ if self.wrong_mode[i] => SectorMark::WrongMode,
            _ => SectorMark::Bad,
        }
    }
}

/// How one command reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flavor {
    /// The configured method.
    Normal,
    /// With FUA (cooked: READ (12) FUA; OmniDrive: the FUA bit).
    Fua,
    /// Cooked mode's raw fallback: READ CD, 2352 bytes, no C2.
    RawProbe,
}

/// What one read command gave.
enum Attempt {
    /// One outcome per sector (wire bytes split), and RECOVERED ERROR.
    Ok(Vec<ReadOutcome>, bool),
    /// A medium or command error for the whole command, with its sense data.
    Failed(Option<(u8, u8, u8)>),
    /// ILLEGAL REQUEST: the sectors cannot be read this way.
    Illegal((u8, u8, u8)),
    /// Stop the run.
    Abort(String),
}

/// What the raw fallback made of one sector.
enum Probe {
    /// 2048 bytes of checked user data.
    User(Vec<u8>),
    /// Form 2, formless Mode 2 or Mode 0 at the right address.
    WrongMode,
    /// Not decided: read it cooked.
    Unclear,
}

fn probe_sector(lba: i64, raw: &[u8]) -> Probe {
    let Ok(raw) = <&[u8; CD_RAW]>::try_from(raw) else {
        return Probe::Unclear;
    };
    let info = analyze(raw);
    // No sync pattern at all (at most 2 of 12 bytes match): an audio sector,
    // which a cooked read refuses too.
    if matches!(info.sync, SyncStatus::Damaged(n) if n >= 10) {
        return Probe::WrongMode;
    }
    let at = i32::try_from(lba).ok().and_then(Msf::from_lba);
    if info.sync != SyncStatus::Exact || info.msf.is_none() || info.msf != at {
        return Probe::Unclear;
    }
    match info.mode {
        Some(m @ (CdMode::Mode1 | CdMode::Mode2Form1)) if info.edc_ok() => {
            Probe::User(raw[m.user_range()].to_vec())
        }
        Some(CdMode::Mode2Form2 | CdMode::Mode2Formless | CdMode::Mode0) => Probe::WrongMode,
        _ => Probe::Unclear,
    }
}

/// What the raw fallback found for a range.
enum ProbeOutcome {
    /// Every sector decided; `wrong` of them are wrong mode.
    Done { wrong: u64 },
    /// These LBAs need a cooked read.
    Unclear(Vec<i64>),
    /// READ CD was refused too.
    Refused((u8, u8, u8)),
    /// READ CD failed (medium error or transport).
    Failed,
}

struct Run<'a, T: Transport + ?Sized> {
    dev: &'a mut T,
    hook: &'a mut dyn PhaseHook<T>,
    map: &'a mut dyn MapObserver,
    phase: Option<ReadPhase>,
    speed: Option<SpeedUsed>,
    store: &'a mut SampleStore,
    cfg: &'a ReaderConfig,
    source: SourceId,
    judge: Box<dyn Judge>,
    state: State,
    buf: Vec<u8>,
    since_sync: u32,
    host_errors: u32,
    /// Consecutive short transfers.
    short_transfers: u32,
    /// The C2 layout of raw reads now (it can switch, see the module notes).
    c2: C2Field,
    /// The read method recorded in samples now (follows `c2`).
    method_now: String,
    /// Block-error-layout retries of short one-sector reads that did not help.
    c2_block_tries: u32,
    /// The switch to the block error layout happened.
    c2_block_fallback: bool,
    /// The last chunk was refused entirely (ILLEGAL REQUEST).
    in_refused_run: bool,
    /// Cooked raw fallback: read forward chunks raw (a Form 2 stretch).
    sticky_raw: bool,
    /// Failed reads slower than [`SLOW_FAILURE`], and the slowest (ms).
    slow_failures: u64,
    slowest_failure_ms: u64,
}

fn store_err(e: drivesalvage_merge::StoreError) -> String {
    format!("sample store: {e}")
}

enum Route {
    Plain(MmcCommand),
    Fua(MmcCommand),
    Vendor(MmcCommand),
}

impl<T: Transport + ?Sized> Run<'_, T> {
    /// Enters `phase` (running the hook when the phase changes) and records the
    /// speed in effect in the pass report.
    fn enter(&mut self, phase: ReadPhase, rep: &mut PassReport) -> Result<(), String> {
        if self.phase != Some(phase) {
            let s = self.hook.enter(&mut *self.dev, phase)?;
            self.phase = Some(phase);
            self.speed = s;
            self.source.speed_kbps = s.map_or(0, |s| s.requested_kbps);
        }
        match phase {
            ReadPhase::Forward => rep.forward_speed = self.speed,
            ReadPhase::Retry => rep.retry_speed = self.speed,
        }
        Ok(())
    }

    fn method(&self, flavor: Flavor) -> String {
        match (flavor, self.cfg.mode) {
            (Flavor::RawProbe, _) => "read-cd-raw-user".into(),
            (Flavor::Fua, Mode::Cooked) => "read12-fua".into(),
            (Flavor::Fua, _) => format!("{}-fua", self.method_now),
            (Flavor::Normal, _) => self.method_now.clone(),
        }
    }

    fn wire(&self, flavor: Flavor) -> usize {
        match (flavor, self.cfg.mode) {
            (Flavor::RawProbe, _) => CD_RAW,
            (_, Mode::Raw) => CD_RAW + self.c2.len(),
            _ => self.cfg.wire_size(),
        }
    }

    /// Switches raw reads to the C2 layout `c2`.
    fn set_c2(&mut self, c2: C2Field) {
        self.c2 = c2;
        let mut cfg = self.cfg.clone();
        cfg.c2 = c2;
        self.method_now = cfg.method();
    }

    fn route(&self, lba: i64, n: u32, flavor: Flavor) -> Result<Route, String> {
        let bad = || format!("LBA {lba} (+{n}) cannot be addressed in this mode");
        Ok(match (self.cfg.mode, flavor) {
            (_, Flavor::RawProbe) => Route::Plain(MmcCommand::read_cd(
                i32::try_from(lba).map_err(|_| bad())?,
                n,
                ReadCdRequest::raw(C2Field::None),
            )),
            (Mode::Cooked, Flavor::Fua) => {
                Route::Fua(read12_fua(u32::try_from(lba).map_err(|_| bad())?, n))
            }
            (Mode::Cooked, Flavor::Normal) => {
                let l = u32::try_from(lba).map_err(|_| bad())?;
                Route::Plain(if self.cfg.read12 {
                    MmcCommand::read12(l, n)
                } else {
                    MmcCommand::read10(l, u16::try_from(n).map_err(|_| bad())?)
                })
            }
            (Mode::Raw, _) => Route::Plain(MmcCommand::read_cd(
                i32::try_from(lba).map_err(|_| bad())?,
                n,
                ReadCdRequest::raw(self.c2),
            )),
            (Mode::OmniRaw, f) => {
                let mut o = self
                    .cfg
                    .omni
                    .ok_or("OmniDrive reads need the READ DISC RAW settings")?;
                o.fua = f == Flavor::Fua;
                Route::Vendor(o.command(u32::try_from(lba).map_err(|_| bad())?, n))
            }
        })
    }

    fn send(&mut self, route: &Route, len: usize) -> Result<bool, TransportError> {
        self.buf.resize(len, 0);
        let once = |dev: &mut T, buf: &mut [u8]| match route {
            Route::Plain(c) => dev.mmc_in(c, buf),
            Route::Fua(c) => dev.mmc_read_fua(c, buf),
            Route::Vendor(c) => dev.mmc_vendor_in(VendorCommandSet::OmniDrive, c, buf),
        };
        let r = match once(&mut *self.dev, &mut self.buf) {
            // A reset (not a medium change or removal) is reported once as UNIT
            // ATTENTION; the command was not executed. Send it again once.
            Err(TransportError::Sense {
                key: KEY_UNIT_ATTENTION,
                asc,
                ..
            }) if asc != 0x28 && asc != 0x3a => once(&mut *self.dev, &mut self.buf),
            r => r,
        };
        r.map(|o| o.recovered.is_some_and(|(k, _, _)| k != 0))
    }

    /// Reads `n` sectors at `lba`.
    fn attempt(&mut self, lba: i64, n: u32, flavor: Flavor) -> Attempt {
        let t0 = Instant::now();
        let a = self.attempt_untimed(lba, n, flavor);
        if let Attempt::Failed(_) = a {
            let took = t0.elapsed();
            self.slowest_failure_ms = self.slowest_failure_ms.max(took.as_millis() as u64);
            if took > self.cfg.slow_failure {
                self.slow_failures += 1;
            }
        }
        a
    }

    fn attempt_untimed(&mut self, lba: i64, n: u32, flavor: Flavor) -> Attempt {
        let wire = self.wire(flavor);
        let route = match self.route(lba, n, flavor) {
            Ok(r) => r,
            Err(e) => return Attempt::Abort(e),
        };
        match self.send(&route, wire * n as usize) {
            Ok(rec) => {
                self.host_errors = 0;
                self.short_transfers = 0;
                let out = self
                    .buf
                    .chunks_exact(wire)
                    .map(|s| self.outcome(s, flavor))
                    .collect();
                Attempt::Ok(out, rec)
            }
            Err(TransportError::Sense { key, asc, ascq }) => {
                self.host_errors = 0;
                self.short_transfers = 0;
                let removed = asc == 0x3a || (key == KEY_UNIT_ATTENTION && asc == 0x28);
                if key == KEY_NOT_READY || removed {
                    return Attempt::Abort(format!(
                        "drive not ready or medium changed: {}",
                        super::probe::describe(&TransportError::Sense { key, asc, ascq })
                    ));
                }
                if key == KEY_ILLEGAL_REQUEST {
                    return Attempt::Illegal((key, asc, ascq));
                }
                Attempt::Failed(Some((key, asc, ascq)))
            }
            Err(TransportError::ShortTransfer { .. })
                if n == 1
                    && flavor == Flavor::Normal
                    && self.cfg.mode == Mode::Raw
                    && self.c2 == C2Field::Flags
                    && self.c2_block_tries < C2_BLOCK_TRIES =>
            {
                // A bridge that cuts one-sector C2 reads short: try the
                // block error layout (see the module notes).
                self.set_c2(C2Field::FlagsAndBlockError);
                let again = self.attempt_untimed(lba, n, flavor);
                if matches!(again, Attempt::Ok(..)) {
                    self.c2_block_fallback = true;
                } else {
                    self.c2_block_tries += 1;
                    self.set_c2(C2Field::Flags);
                }
                again
            }
            Err(e @ TransportError::ShortTransfer { .. }) => {
                self.host_errors = 0;
                self.short_transfers += 1;
                if self.short_transfers >= MAX_CONSECUTIVE_SHORT_TRANSFERS {
                    return Attempt::Abort(format!(
                        "{MAX_CONSECUTIVE_SHORT_TRANSFERS} consecutive short transfers, last: {e}"
                    ));
                }
                Attempt::Failed(None)
            }
            Err(e @ TransportError::Host { .. }) => {
                self.short_transfers = 0;
                self.host_errors += 1;
                if self.host_errors >= MAX_CONSECUTIVE_HOST_ERRORS {
                    return Attempt::Abort(format!(
                        "{MAX_CONSECUTIVE_HOST_ERRORS} consecutive transport failures, last: {e}"
                    ));
                }
                Attempt::Failed(None)
            }
            Err(e) => Attempt::Abort(super::probe::describe(&e)),
        }
    }

    /// The sample outcome of one sector's wire bytes.
    fn outcome(&self, s: &[u8], flavor: Flavor) -> ReadOutcome {
        let raw_c2 = |data: &[u8], flags: Option<&[u8]>| ReadOutcome::Data {
            bytes: data.to_vec(),
            c2: flags.map(|f| {
                C2Map::from_bytes_with(f, self.cfg.c2_order, self.cfg.c2_shift)
                    .map(|m| m.to_mmc().to_vec())
                    .unwrap_or_else(|_| vec![0u8; 294])
            }),
        };
        match (self.cfg.mode, flavor) {
            (_, Flavor::RawProbe) | (Mode::Cooked, _) => ReadOutcome::Data {
                bytes: s.to_vec(),
                c2: None,
            },
            (Mode::Raw, _) => {
                let (data, c2raw) = s.split_at(CD_RAW);
                // C2 and block error: block error byte and a pad byte come first
                // (MMC-6 Table 355, transfer order 6.19.2.8).
                let flags = match self.c2 {
                    C2Field::None => None,
                    C2Field::Flags => Some(c2raw),
                    C2Field::FlagsAndBlockError => Some(&c2raw[2..]),
                };
                raw_c2(data, flags)
            }
            (Mode::OmniRaw, _) => {
                let o = self.cfg.omni;
                let main = o.map_or(s.len(), |o| o.main_len()).min(s.len());
                let (data, rest) = s.split_at(main);
                // Assumed order: main channel, C2 (294 bytes), sub-channel.
                let flags = o.filter(|o| o.c2).and_then(|_| rest.get(..OMNI_C2_LEN));
                raw_c2(data, flags)
            }
        }
    }

    fn record(&mut self, samples: Vec<ReadSample>) -> Result<(), String> {
        self.store.append_batch(&samples).map_err(store_err)?;
        let mut touched: Vec<i64> = samples.iter().map(|s| s.lba).collect();
        touched.sort_unstable();
        touched.dedup();
        for &lba in &touched {
            let all = self.store.samples(lba).map_err(store_err)?;
            let i = self.state.idx(lba);
            self.state.class[i] = Some(self.judge.class(lba, &all));
            self.state.samples[i] = all.len() as u32;
            self.state.data[i] = all.iter().filter(|s| s.bytes().is_some()).count() as u32;
            self.state.wrong_mode[i] = is_wrong_mode(&all);
        }
        for r in runs(touched.iter().copied()) {
            let a = self.state.idx(r.start);
            let marks: Vec<SectorMark> = (a..a + (r.end - r.start) as usize)
                .map(|i| self.state.mark(i))
                .collect();
            self.map.marks(r.start, &marks);
        }
        self.since_sync += samples.len() as u32;
        if self.since_sync >= self.cfg.sync_every {
            self.store.sync().map_err(store_err)?;
            self.since_sync = 0;
        }
        Ok(())
    }

    fn sample(&self, lba: i64, pass: u32, outcome: ReadOutcome, flavor: Flavor) -> ReadSample {
        let mut source = self.source.clone();
        if flavor != Flavor::Normal {
            source.method = self.method(flavor);
        }
        ReadSample {
            lba,
            pass,
            source,
            outcome,
        }
    }

    /// Records a failure of `lba` (counted as wrong mode for ILLEGAL REQUEST).
    fn record_failure(
        &mut self,
        lba: i64,
        pass: u32,
        sense: Option<(u8, u8, u8)>,
        flavor: Flavor,
        rep: &mut PassReport,
        events: &mut dyn FnMut(Event),
    ) -> Result<(), String> {
        rep.failed_samples += 1;
        if sense.is_some_and(|(k, _, _)| k == KEY_ILLEGAL_REQUEST) {
            rep.wrong_mode_samples += 1;
        } else {
            events(Event::Failed { pass, lba, sense });
        }
        let s = self.sample(lba, pass, ReadOutcome::Failed { sense }, flavor);
        self.record(vec![s])
    }

    fn fallback_applies(&self, flavor: Flavor) -> bool {
        self.cfg.mode == Mode::Cooked && self.cfg.raw_fallback && flavor != Flavor::RawProbe
    }

    /// Reads one sector with `flavor` and records the sample. An ILLEGAL
    /// REQUEST in cooked mode with the raw fallback is probed raw. Returns
    /// whether the sector was refused (ILLEGAL REQUEST). `Err` stops the run.
    fn single(
        &mut self,
        lba: i64,
        pass: u32,
        flavor: Flavor,
        rep: &mut PassReport,
        events: &mut dyn FnMut(Event),
    ) -> Result<bool, String> {
        rep.commands += 1;
        rep.fua_reads += u64::from(flavor == Flavor::Fua);
        match self.attempt(lba, 1, flavor) {
            Attempt::Ok(mut out, rec) => {
                rep.recovered_errors += u64::from(rec);
                rep.data_samples += 1;
                let o = out.pop().expect("one sector");
                let s = self.sample(lba, pass, o, flavor);
                self.record(vec![s])?;
                Ok(false)
            }
            Attempt::Illegal(sense) if self.fallback_applies(flavor) => {
                match self.probe(lba, lba + 1, pass, rep)? {
                    ProbeOutcome::Done { .. } => Ok(false),
                    ProbeOutcome::Refused(s2) => {
                        self.record_failure(lba, pass, Some(s2), Flavor::RawProbe, rep, events)?;
                        Ok(true)
                    }
                    // The raw read could not tell either: the refusal stands.
                    ProbeOutcome::Unclear(_) | ProbeOutcome::Failed => {
                        self.record_failure(lba, pass, Some(sense), flavor, rep, events)?;
                        Ok(true)
                    }
                }
            }
            Attempt::Illegal(sense) => {
                self.record_failure(lba, pass, Some(sense), flavor, rep, events)?;
                Ok(true)
            }
            Attempt::Failed(sense) => {
                self.record_failure(lba, pass, sense, flavor, rep, events)?;
                Ok(false)
            }
            Attempt::Abort(e) => Err(e),
        }
    }

    /// The raw fallback over `[lba, end)`: one READ CD, then per sector user
    /// data, wrong mode, or left unclear (not recorded).
    fn probe(
        &mut self,
        lba: i64,
        end: i64,
        pass: u32,
        rep: &mut PassReport,
    ) -> Result<ProbeOutcome, String> {
        let n = (end - lba) as u32;
        rep.commands += 1;
        match self.attempt(lba, n, Flavor::RawProbe) {
            Attempt::Ok(out, _) => {
                let mut samples = Vec::new();
                let mut unclear = Vec::new();
                let mut wrong = 0u64;
                for (k, o) in out.into_iter().enumerate() {
                    let l = lba + k as i64;
                    let ReadOutcome::Data { bytes, .. } = o else {
                        unclear.push(l);
                        continue;
                    };
                    let outcome = match probe_sector(l, &bytes) {
                        Probe::User(user) => {
                            rep.raw_fallback_sectors += 1;
                            rep.data_samples += 1;
                            ReadOutcome::Data {
                                bytes: user,
                                c2: None,
                            }
                        }
                        Probe::WrongMode => {
                            wrong += 1;
                            rep.failed_samples += 1;
                            rep.wrong_mode_samples += 1;
                            ReadOutcome::Failed {
                                sense: Some(WRONG_MODE_SENSE),
                            }
                        }
                        Probe::Unclear => {
                            unclear.push(l);
                            continue;
                        }
                    };
                    samples.push(self.sample(l, pass, outcome, Flavor::RawProbe));
                }
                if !samples.is_empty() {
                    self.record(samples)?;
                }
                Ok(if unclear.is_empty() {
                    ProbeOutcome::Done { wrong }
                } else {
                    ProbeOutcome::Unclear(unclear)
                })
            }
            Attempt::Illegal(s) => Ok(ProbeOutcome::Refused(s)),
            Attempt::Failed(_) => Ok(ProbeOutcome::Failed),
            Attempt::Abort(e) => Err(e),
        }
    }

    /// Cooked single reads of the LBAs the raw fallback left open. `Ok(false)`
    /// when stopped.
    fn singles(
        &mut self,
        lbas: impl IntoIterator<Item = i64>,
        pass: u32,
        flavor: Flavor,
        rep: &mut PassReport,
        events: &mut dyn FnMut(Event),
        stop: &dyn Fn() -> bool,
    ) -> Result<Option<bool>, String> {
        let mut last = None;
        for l in lbas {
            if stop() {
                return Ok(None);
            }
            last = Some(self.single(l, pass, flavor, rep, events)?);
        }
        Ok(Some(last.unwrap_or(false)))
    }

    /// A forward chunk `[lba, end)` refused with ILLEGAL REQUEST. `Ok(false)`
    /// when stopped.
    #[allow(clippy::too_many_arguments)]
    fn refused_chunk(
        &mut self,
        lba: i64,
        end: i64,
        pass: u32,
        sense: (u8, u8, u8),
        rep: &mut PassReport,
        events: &mut dyn FnMut(Event),
        stop: &dyn Fn() -> bool,
    ) -> Result<bool, String> {
        let mut sense = sense;
        let mut flavor = Flavor::Normal;
        if self.fallback_applies(Flavor::Normal) {
            match self.probe(lba, end, pass, rep)? {
                ProbeOutcome::Done { wrong } => {
                    self.sticky_raw = wrong > 0;
                    self.in_refused_run = false;
                    return Ok(true);
                }
                ProbeOutcome::Unclear(lbas) => {
                    self.sticky_raw = true;
                    self.in_refused_run = false;
                    let r = self.singles(lbas, pass, Flavor::Normal, rep, events, stop)?;
                    return Ok(r.is_some());
                }
                ProbeOutcome::Refused(s2) => {
                    // Not readable raw either (a gap): reason about runs below,
                    // with raw probes as the single reads.
                    sense = s2;
                    flavor = Flavor::RawProbe;
                }
                ProbeOutcome::Failed => {}
            }
        }
        if self.in_refused_run && end - lba > 1 {
            if stop() {
                return Ok(false);
            }
            if self.refused_single(end - 1, pass, flavor, rep, events)? {
                for l in lba..end - 1 {
                    self.record_failure(l, pass, Some(sense), flavor, rep, events)?;
                }
                return Ok(true);
            }
            self.in_refused_run = false;
            let r = self.refused_singles(lba..end - 1, pass, flavor, rep, events, stop)?;
            return Ok(r.is_some());
        }
        match self.refused_singles(lba..end, pass, flavor, rep, events, stop)? {
            Some(last) => {
                self.in_refused_run = last;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// A single read inside a refused chunk: cooked (with the raw fallback),
    /// or a raw probe when READ CD was refused too. Returns whether it was
    /// refused.
    fn refused_single(
        &mut self,
        lba: i64,
        pass: u32,
        flavor: Flavor,
        rep: &mut PassReport,
        events: &mut dyn FnMut(Event),
    ) -> Result<bool, String> {
        if flavor != Flavor::RawProbe {
            return self.single(lba, pass, flavor, rep, events);
        }
        match self.probe(lba, lba + 1, pass, rep)? {
            ProbeOutcome::Done { .. } => Ok(false),
            ProbeOutcome::Refused(s) => {
                self.record_failure(lba, pass, Some(s), Flavor::RawProbe, rep, events)?;
                Ok(true)
            }
            ProbeOutcome::Unclear(_) | ProbeOutcome::Failed => {
                self.single(lba, pass, Flavor::Normal, rep, events)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn refused_singles(
        &mut self,
        lbas: Range<i64>,
        pass: u32,
        flavor: Flavor,
        rep: &mut PassReport,
        events: &mut dyn FnMut(Event),
        stop: &dyn Fn() -> bool,
    ) -> Result<Option<bool>, String> {
        let mut last = false;
        for l in lbas {
            if stop() {
                return Ok(None);
            }
            last = self.refused_single(l, pass, flavor, rep, events)?;
        }
        Ok(Some(last))
    }
}

/// Runs of consecutive LBAs in `lbas` (ascending), as `[first, end)`.
pub(crate) fn runs(lbas: impl IntoIterator<Item = i64>) -> Vec<Range<i64>> {
    let mut out: Vec<Range<i64>> = Vec::new();
    for l in lbas {
        match out.last_mut() {
            Some(r) if r.end == l => r.end += 1,
            _ => out.push(l..l + 1),
        }
    }
    out
}

/// Reads `cfg.range` into `store`, which must have `cfg.sector_size()`. `stop` is
/// polled before every command; when it returns true the run ends cleanly.
/// `hook` runs before the forward and the retry reads (the opt-in speed
/// control, or [`NoHook`]); `map` sees the state of every LBA as it changes
/// (or [`NoMap`]).
pub fn read_observed<T: Transport + ?Sized>(
    dev: &mut T,
    store: &mut SampleStore,
    cfg: &ReaderConfig,
    stop: &dyn Fn() -> bool,
    events: &mut dyn FnMut(Event),
    hook: &mut dyn PhaseHook<T>,
    map: &mut dyn MapObserver,
) -> Result<ReadReport, String> {
    if store.sector_size() != cfg.sector_size() {
        return Err(format!(
            "the store holds {}-byte sectors; {} reads need {}",
            store.sector_size(),
            cfg.method(),
            cfg.sector_size()
        ));
    }
    if cfg.range.is_empty() {
        return Err("empty LBA range".into());
    }
    if cfg.chunk == 0 || cfg.passes == 0 {
        return Err("chunk and passes must be at least 1".into());
    }
    if cfg.mode == Mode::OmniRaw && cfg.omni.is_none() {
        return Err("OmniDrive reads need the READ DISC RAW settings".into());
    }
    if cfg.retry.fua && cfg.mode == Mode::Raw {
        return Err(
            "READ CD has no FUA bit (MMC-6 6.19): FUA retries need cooked reads or an \
             OmniDrive drive"
                .into(),
        );
    }
    let len = (cfg.range.end - cfg.range.start) as usize;
    let judge = judge(cfg);
    let mut state = State {
        first: cfg.range.start,
        class: vec![None; len],
        samples: vec![0; len],
        data: vec![0; len],
        wrong_mode: vec![false; len],
    };
    // Resume: what the store already knows about the range.
    for lba in store.lbas() {
        if !cfg.range.contains(&lba) {
            continue;
        }
        let all = store.samples(lba).map_err(store_err)?;
        let i = (lba - cfg.range.start) as usize;
        state.class[i] = Some(judge.class(lba, &all));
        state.samples[i] = all.len() as u32;
        state.data[i] = all.iter().filter(|s| s.bytes().is_some()).count() as u32;
        state.wrong_mode[i] = is_wrong_mode(&all);
    }
    let marks: Vec<SectorMark> = (0..len).map(|i| state.mark(i)).collect();
    map.range(cfg.range.start, cfg.range.end, cfg.sector_size());
    map.marks(cfg.range.start, &marks);
    let recovered_before = state.recovered_count();
    let mut run = Run {
        dev,
        hook,
        map,
        phase: None,
        speed: None,
        store,
        cfg,
        source: SourceId::new(cfg.drive.clone(), 0, cfg.method()),
        judge,
        state,
        buf: Vec::new(),
        since_sync: 0,
        host_errors: 0,
        short_transfers: 0,
        c2: cfg.c2,
        method_now: cfg.method(),
        c2_block_tries: 0,
        c2_block_fallback: false,
        in_refused_run: false,
        sticky_raw: false,
        slow_failures: 0,
        slowest_failure_ms: 0,
    };
    let mut report = ReadReport {
        mode: cfg.mode,
        method: cfg.method(),
        drive: cfg.drive.clone(),
        sector_size: cfg.sector_size(),
        range: [cfg.range.start, cfg.range.end],
        sectors: len as u64,
        recovered_before,
        passes: Vec::new(),
        recovered: 0,
        unrecovered: 0,
        untried: 0,
        unrecovered_ranges: Vec::new(),
        wrong_mode: 0,
        wrong_mode_ranges: Vec::new(),
        retry: cfg.retry,
        budget_exhausted: Vec::new(),
        interrupted: false,
        stopped: None,
        drive_state: None,
        slow_failures: 0,
        slowest_failure_ms: 0,
        c2_block_fallback: false,
        stalls: Vec::new(),
    };
    let mut budget = Budget::default();
    let outcome = passes(&mut run, &mut report, &mut budget, stop, events);
    // Whatever happened, make what was read durable.
    let synced = run.store.sync().map_err(store_err);
    if let Err(e) = outcome {
        report.stopped = Some(e);
    }
    synced?;
    let st = &run.state;
    let as_pairs = |v: Vec<Range<i64>>| v.into_iter().map(|r| [r.start, r.end]).collect();
    report.recovered = st.recovered_count();
    report.slow_failures = run.slow_failures;
    report.slowest_failure_ms = run.slowest_failure_ms;
    report.c2_block_fallback = run.c2_block_fallback;
    report.untried = st.class.iter().filter(|c| c.is_none()).count() as u64;
    let unrecovered: Vec<usize> = (0..st.class.len())
        .filter(|&i| st.class[i].is_some() && !recovered(st.class[i]))
        .collect();
    report.wrong_mode = unrecovered.iter().filter(|&&i| st.wrong_mode[i]).count() as u64;
    report.unrecovered = unrecovered.len() as u64 - report.wrong_mode;
    report.unrecovered_ranges = as_pairs(runs(
        unrecovered
            .iter()
            .filter(|&&i| !st.wrong_mode[i])
            .map(|&i| st.first + i as i64),
    ));
    report.wrong_mode_ranges = as_pairs(runs(
        unrecovered
            .iter()
            .filter(|&&i| st.wrong_mode[i])
            .map(|&i| st.first + i as i64),
    ));
    report.budget_exhausted = budget.exhausted();
    Ok(report)
}

/// Retry reads per bad range (the `budget` option).
#[derive(Default)]
struct Budget {
    /// `(range, reads)`, ranges disjoint.
    ranges: Vec<(Range<i64>, u32)>,
    limit: Option<u32>,
}

impl Budget {
    /// Adds the bad ranges of a new retry list (LBAs not yet in a range).
    fn plan(&mut self, lbas: &[i64], limit: Option<u32>) {
        self.limit = limit;
        if limit.is_none() {
            return;
        }
        let mut sorted = lbas.to_vec();
        sorted.sort_unstable();
        for r in runs(sorted) {
            if !self
                .ranges
                .iter()
                .any(|(q, _)| q.start < r.end && r.start < q.end)
            {
                self.ranges.push((r, 0));
            }
        }
    }

    /// Whether `lba` may be read once more.
    fn available(&self, lba: i64) -> bool {
        let Some(limit) = self.limit else {
            return true;
        };
        self.ranges
            .iter()
            .find(|(r, _)| r.contains(&lba))
            .is_none_or(|(_, n)| *n < limit)
    }

    /// Whether `lba` may be read once more; counts the read.
    fn take(&mut self, lba: i64) -> bool {
        let Some(limit) = self.limit else {
            return true;
        };
        match self.ranges.iter_mut().find(|(r, _)| r.contains(&lba)) {
            Some(s) if s.1 >= limit => false,
            Some(s) => {
                s.1 += 1;
                true
            }
            None => true,
        }
    }

    fn exhausted(&self) -> Vec<[i64; 2]> {
        let Some(limit) = self.limit else {
            return Vec::new();
        };
        let mut v: Vec<[i64; 2]> = self
            .ranges
            .iter()
            .filter(|(_, n)| *n >= limit)
            .map(|(r, _)| [r.start, r.end])
            .collect();
        v.sort_unstable();
        v
    }
}

fn passes<T: Transport + ?Sized>(
    run: &mut Run<'_, T>,
    report: &mut ReadReport,
    budget: &mut Budget,
    stop: &dyn Fn() -> bool,
    events: &mut dyn FnMut(Event),
) -> Result<(), String> {
    let mut pass = run.store.next_pass().max(run.cfg.first_pass);
    let mut retry_pass = 0u32;
    for k in 0..run.cfg.passes {
        let untried = untried_runs(run);
        let st = &run.state;
        let cfg = run.cfg;
        let summaries: Vec<SectorSummary> = (0..st.class.len())
            .filter(|&i| {
                st.class[i].is_some()
                    && !matches!(st.class[i], Some(Class::Verified | Class::Agreed))
                    && !st.wrong_mode[i]
                    && cfg.wanted(st.first + i as i64)
            })
            .map(|i| SectorSummary {
                lba: st.first + i as i64,
                status: match st.class[i] {
                    Some(Class::Repaired | Class::Searched) => SectorStatus::Repaired {
                        method: drivesalvage_merge::RepairMethod::Vote,
                    },
                    Some(Class::BestGuess) => SectorStatus::BestGuess {
                        low_confidence_bytes: 0,
                    },
                    _ => SectorStatus::NoData,
                },
                samples: st.samples[i],
                data_samples: st.data[i],
                contributors: Vec::new(),
                rescued_by_pass: None,
                candidates_tried: 0,
            })
            .collect();
        let plan = plan_retries(
            &summaries,
            &RetryOptions {
                skip_recovered: true,
                max_samples: run.cfg.max_samples,
                join_gap: 0,
            },
        );
        let mut retries: Vec<i64> = retry_lbas(&plan).collect();
        budget.plan(&retries, run.cfg.retry.budget);
        // Even retry passes approach from below, odd ones from above (vary).
        let from_above = run.cfg.retry.vary && retry_pass % 2 == 1;
        if run.cfg.reverse_retries != from_above {
            retries.reverse();
        }
        let forward: u64 = untried.iter().map(|r| (r.end - r.start) as u64).sum();
        if forward == 0 && retries.iter().all(|&l| !budget.available(l)) {
            // Nothing to read, or every retry budget spent.
            break;
        }
        if stop() {
            report.interrupted = true;
            break;
        }
        events(Event::PassStart {
            pass,
            forward,
            retries: retries.len() as u64,
        });
        let total = forward + retries.len() as u64;
        let mut rep = PassReport {
            pass,
            ..PassReport::default()
        };
        let mut done = 0u64;
        let window = if run.cfg.retry.vary {
            RETRY_WINDOWS[retry_pass as usize % RETRY_WINDOWS.len()].min(run.cfg.chunk)
        } else {
            1
        };
        let plan = PassPlan {
            pass,
            untried: &untried,
            retries: &retries,
            window,
            from_above,
            total,
            sweep: run.cfg.skip && k == 0,
            fill: run.cfg.skip && (k > 0 || run.cfg.passes == 1),
        };
        let slow_before = run.slow_failures;
        let r = one_pass(run, &plan, budget, &mut rep, &mut done, stop, events);
        rep.slow_failures = run.slow_failures - slow_before;
        if !retries.is_empty() {
            retry_pass += 1;
        }
        rep.recovered_after = run.state.recovered_count();
        events(Event::PassEnd(rep.clone()));
        report.passes.push(rep);
        match r {
            Ok(true) => {}
            Ok(false) => {
                report.interrupted = true;
                break;
            }
            Err(e) => return Err(e),
        }
        pass = pass.saturating_add(1);
    }
    Ok(())
}

/// What one pass reads.
struct PassPlan<'a> {
    pass: u32,
    untried: &'a [Range<i64>],
    retries: &'a [i64],
    /// Sectors per retry read.
    window: u32,
    /// Retry windows start at the LBA (approach from above) instead of ending
    /// at it.
    from_above: bool,
    total: u64,
    /// Skipping: read the untried runs with jumps over failed chunks.
    sweep: bool,
    /// Skipping: fill the untried gaps inwards from both edges (after the
    /// sweep when both are set).
    fill: bool,
}

/// The runs of untried LBAs this run may read.
fn untried_runs<T: Transport + ?Sized>(run: &Run<'_, T>) -> Vec<Range<i64>> {
    let st = &run.state;
    runs(
        (0..st.class.len())
            .filter(|&i| st.class[i].is_none() && run.cfg.wanted(st.first + i as i64))
            .map(|i| st.first + i as i64),
    )
}

/// Bad single sectors in a row after which the gap fill switches edges.
const FILL_SWITCH_AFTER: u32 = 3;

/// Smallest read of the adaptive sweep (sectors).
const SWEEP_MIN_READ: i64 = 4;
/// Failed reads in a row (since the last good one) before the sweep jumps.
const SWEEP_FAILS_BEFORE_JUMP: u32 = 3;

/// What a forward chunk read did.
enum Chunk {
    /// Read (data or recorded failures).
    Read,
    /// Failed and left untried (skipping).
    Skipped,
    Stopped,
}

/// One pass. `Ok(false)` when stopped.
fn one_pass<T: Transport + ?Sized>(
    run: &mut Run<'_, T>,
    plan: &PassPlan<'_>,
    budget: &mut Budget,
    rep: &mut PassReport,
    done: &mut u64,
    stop: &dyn Fn() -> bool,
    events: &mut dyn FnMut(Event),
) -> Result<bool, String> {
    let pass = plan.pass;
    let chunk = i64::from(run.cfg.chunk);
    // The phase hook runs after the stop check, right before the first read of
    // each phase, so a stopped run changes nothing.
    let mut forward_entered = false;
    run.in_refused_run = false;
    let sweep = !run.cfg.skip || plan.sweep;
    // Adaptive sweep reads (skipping only): after a failed chunk the next
    // reads are half the size, down to SWEEP_MIN_READ sectors, and only a
    // run of failures at that size jumps ahead; two chunks' worth of good
    // sectors in a row double the size again.
    let min_size = SWEEP_MIN_READ.min(chunk);
    for r in plan.untried.iter().filter(|_| sweep) {
        let mut lba = r.start;
        let mut jump = chunk;
        let mut size = chunk;
        let mut streak = 0u32;
        // Sectors read since the last failure.
        let mut good = 0i64;
        while lba < r.end {
            if stop() {
                return Ok(false);
            }
            if !forward_entered {
                run.enter(ReadPhase::Forward, rep)?;
                forward_entered = true;
            }
            // Up to the next multiple of the chunk size, within the run (and
            // of the read size while it is smaller).
            let end = ((lba.div_euclid(chunk) + 1) * chunk)
                .min((lba.div_euclid(size) + 1) * size)
                .min(r.end);
            let n = (end - lba) as u32;
            rep.smaller_reads += u64::from(size < chunk);
            let got = if run.sticky_raw && run.fallback_applies(Flavor::Normal) {
                // Inside a Form 2 stretch: read raw directly.
                match run.probe(lba, end, pass, rep)? {
                    ProbeOutcome::Done { wrong } => {
                        run.sticky_raw = wrong > 0;
                        Chunk::Read
                    }
                    ProbeOutcome::Unclear(lbas) => {
                        match run.singles(lbas, pass, Flavor::Normal, rep, events, stop)? {
                            Some(_) => Chunk::Read,
                            None => Chunk::Stopped,
                        }
                    }
                    ProbeOutcome::Refused(_) | ProbeOutcome::Failed => {
                        run.sticky_raw = false;
                        chunk_read(run, lba, end, pass, rep, events, stop, plan.sweep)?
                    }
                }
            } else {
                chunk_read(run, lba, end, pass, rep, events, stop, plan.sweep)?
            };
            match got {
                Chunk::Stopped => return Ok(false),
                Chunk::Read => {
                    jump = (jump / 2).max(chunk);
                    streak = 0;
                    good += i64::from(n);
                    if size < chunk && good >= 2 * chunk {
                        size = (size * 2).min(chunk);
                        good = 0;
                    }
                    rep.forward_sectors += u64::from(n);
                    *done += u64::from(n);
                    events(Event::Progress {
                        pass,
                        lba: end - 1,
                        done: *done,
                        total: plan.total,
                        failed: rep.failed_samples - rep.wrong_mode_samples,
                    });
                    lba = end;
                }
                Chunk::Skipped => {
                    streak += 1;
                    good = 0;
                    let next = if size > min_size {
                        // Periodic damage (a sanded ring): smaller reads find
                        // the good sectors between the bad ones.
                        size = (size / 2).max(min_size);
                        end
                    } else if streak < SWEEP_FAILS_BEFORE_JUMP {
                        end
                    } else {
                        // A solid bad area: jump, further each time.
                        let next = (end + jump).min(r.end);
                        jump = (jump * 2).min(run.cfg.skip_limit());
                        next
                    };
                    rep.skipped_sectors += (next - lba) as u64;
                    lba = next;
                }
            }
        }
    }
    if plan.fill {
        let gaps = if plan.sweep {
            untried_runs(run)
        } else {
            plan.untried.to_vec()
        };
        for g in gaps {
            if !fill_gap(run, g, pass, rep, done, plan.total, stop, events)? {
                return Ok(false);
            }
        }
    }
    let flavor = if run.cfg.retry.fua {
        Flavor::Fua
    } else {
        Flavor::Normal
    };
    let mut sampled: Vec<Range<i64>> = Vec::new();
    let mut entered = false;
    for &lba in plan.retries {
        if stop() {
            return Ok(false);
        }
        *done += 1;
        if sampled.iter().any(|r| r.contains(&lba)) {
            continue;
        }
        if !budget.take(lba) {
            rep.budget_skipped += 1;
            continue;
        }
        if !entered {
            run.enter(ReadPhase::Retry, rep)?;
            entered = true;
        }
        rep.retry_sectors += 1;
        let w = i64::from(plan.window);
        let (a, b) = if plan.from_above {
            (lba, (lba + w).min(run.cfg.range.end))
        } else {
            ((lba - w + 1).max(run.cfg.range.start), lba + 1)
        };
        if b - a <= 1 {
            run.single(lba, pass, flavor, rep, events)?;
        } else {
            rep.commands += 1;
            rep.fua_reads += u64::from(flavor == Flavor::Fua);
            match run.attempt(a, (b - a) as u32, flavor) {
                Attempt::Ok(out, rec) => {
                    rep.recovered_errors += u64::from(rec);
                    rep.data_samples += out.len() as u64;
                    let samples = out
                        .into_iter()
                        .enumerate()
                        .map(|(k, o)| run.sample(a + k as i64, pass, o, flavor))
                        .collect();
                    run.record(samples)?;
                    sampled.push(a..b);
                }
                Attempt::Failed(sense) => {
                    run.record_failure(lba, pass, sense, flavor, rep, events)?
                }
                Attempt::Illegal(sense) => {
                    run.record_failure(lba, pass, Some(sense), flavor, rep, events)?
                }
                Attempt::Abort(e) => return Err(e),
            }
        }
        events(Event::Progress {
            pass,
            lba,
            done: *done,
            total: plan.total,
            failed: rep.failed_samples - rep.wrong_mode_samples,
        });
    }
    Ok(true)
}

/// One forward chunk read with its fallbacks; with `skip`, a failed chunk of
/// several sectors is left untried.
#[allow(clippy::too_many_arguments)]
fn chunk_read<T: Transport + ?Sized>(
    run: &mut Run<'_, T>,
    lba: i64,
    end: i64,
    pass: u32,
    rep: &mut PassReport,
    events: &mut dyn FnMut(Event),
    stop: &dyn Fn() -> bool,
    skip: bool,
) -> Result<Chunk, String> {
    let n = (end - lba) as u32;
    let done = |cont: bool| if cont { Chunk::Read } else { Chunk::Stopped };
    rep.commands += 1;
    match run.attempt(lba, n, Flavor::Normal) {
        Attempt::Ok(out, rec) => {
            run.in_refused_run = false;
            rep.recovered_errors += u64::from(rec);
            rep.data_samples += u64::from(n);
            let samples = out
                .into_iter()
                .enumerate()
                .map(|(k, o)| run.sample(lba + k as i64, pass, o, Flavor::Normal))
                .collect();
            run.record(samples)?;
            Ok(Chunk::Read)
        }
        Attempt::Illegal(sense) => Ok(done(
            run.refused_chunk(lba, end, pass, sense, rep, events, stop)?,
        )),
        Attempt::Failed(_) if n > 1 && skip => {
            run.in_refused_run = false;
            Ok(Chunk::Skipped)
        }
        Attempt::Failed(_) if n > 1 => {
            run.in_refused_run = false;
            Ok(done(
                run.singles(lba..end, pass, Flavor::Normal, rep, events, stop)?
                    .is_some(),
            ))
        }
        Attempt::Failed(sense) => {
            run.in_refused_run = false;
            run.record_failure(lba, pass, sense, Flavor::Normal, rep, events)?;
            Ok(Chunk::Read)
        }
        Attempt::Abort(e) => Err(e),
    }
}

/// Fills the untried gap `g` inwards from both edges (see the module docs),
/// within `gap_time`. `Ok(false)` when stopped.
#[allow(clippy::too_many_arguments)]
fn fill_gap<T: Transport + ?Sized>(
    run: &mut Run<'_, T>,
    g: Range<i64>,
    pass: u32,
    rep: &mut PassReport,
    done: &mut u64,
    total: u64,
    stop: &dyn Fn() -> bool,
    events: &mut dyn FnMut(Event),
) -> Result<bool, String> {
    let chunk = i64::from(run.cfg.chunk);
    let deadline = run.cfg.gap_time.map(|t| Instant::now() + t);
    let (mut a, mut b) = (g.start, g.end);
    // The read size of each edge, the edge being read, and the bad singles
    // in a row on it.
    let mut size = [chunk, chunk];
    let mut right = false;
    let mut bad_run = 0u32;
    while a < b {
        if stop() {
            return Ok(false);
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            rep.deferred_sectors += (b - a) as u64;
            break;
        }
        run.enter(ReadPhase::Forward, rep)?;
        let side = usize::from(right);
        let n = size[side].min(b - a);
        let at = if right { b - n } else { a };
        let ok = if n == 1 {
            let failed = rep.failed_samples;
            run.single(at, pass, Flavor::Normal, rep, events)?;
            rep.failed_samples == failed
        } else {
            rep.commands += 1;
            match run.attempt(at, n as u32, Flavor::Normal) {
                Attempt::Ok(out, rec) => {
                    rep.recovered_errors += u64::from(rec);
                    rep.data_samples += n as u64;
                    let samples = out
                        .into_iter()
                        .enumerate()
                        .map(|(k, o)| run.sample(at + k as i64, pass, o, Flavor::Normal))
                        .collect();
                    run.record(samples)?;
                    true
                }
                Attempt::Failed(_) | Attempt::Illegal(_) => false,
                Attempt::Abort(e) => return Err(e),
            }
        };
        if ok || n == 1 {
            // Read, or a bad sector recorded: the edge moves on.
            if right {
                b -= n;
            } else {
                a += n;
            }
            rep.forward_sectors += n as u64;
            *done += n as u64;
            events(Event::Progress {
                pass,
                lba: at,
                done: *done,
                total,
                failed: rep.failed_samples - rep.wrong_mode_samples,
            });
        }
        if ok {
            size[side] = (size[side] * 2).min(chunk);
            bad_run = 0;
        } else if n > 1 {
            size[side] = 1;
        } else {
            // A bad sector. Spread damage (a sanded ring) has good sectors
            // right after it: stay on this edge. Only a run of bad sectors
            // (a solid area) sends the fill to the other edge, so evenly
            // spread damage does not cost a seek across the gap per sector.
            bad_run += 1;
            if bad_run >= FILL_SWITCH_AFTER {
                right = !right;
                bad_run = 0;
            }
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_of_lbas() {
        assert_eq!(runs([1, 2, 3, 7, 9, 10]), vec![1..4, 7..8, 9..11]);
        assert!(runs([]).is_empty());
    }

    #[test]
    fn method_names() {
        let mut c = ReaderConfig::new(Mode::Raw, 0..1, "");
        c.c2 = C2Field::Flags;
        assert_eq!(c.method(), "read-cd-raw-c2");
        c.c2_order = BitOrder::LsbFirst;
        c.c2_shift = -2;
        assert_eq!(c.method(), "read-cd-raw-c2(lsb,-2)");
        c.c2 = C2Field::None;
        assert_eq!(c.method(), "read-cd-raw");
        assert_eq!(c.sector_size(), 2352);
        c.mode = Mode::Cooked;
        assert_eq!((c.method().as_str(), c.sector_size()), ("read10", 2048));
        c.read12 = true;
        assert_eq!(c.method(), "read12");
        c.mode = Mode::OmniRaw;
        c.omni = Some(OmniRead {
            disc: OmniDisc::Dvd,
            descramble: true,
            fua: false,
            c2: false,
            sub: drivesalvage_transport::allow_ext::OmniSub::None,
        });
        assert_eq!(
            (c.method().as_str(), c.sector_size()),
            ("omnidrive-raw-dvd", 2064)
        );
    }

    #[test]
    fn budget_counts_per_range() {
        let mut b = Budget::default();
        b.plan(&[5, 6, 7, 20], Some(2));
        assert!(b.take(5) && b.take(7));
        assert!(!b.take(6), "range 5..8 spent");
        assert!(b.take(20) && b.take(20) && !b.take(20));
        assert_eq!(b.exhausted(), vec![[5, 8], [20, 21]]);
        // A later plan does not reset known ranges.
        b.plan(&[6, 30], Some(2));
        assert!(!b.take(6) && b.take(30));
        let mut free = Budget::default();
        free.plan(&[1], None);
        assert!((0..100).all(|_| free.take(1)));
        assert!(free.exhausted().is_empty());
    }

    #[test]
    fn probe_classifies_raw_sectors() {
        use drivesalvage_cdsector::synth::{random_sector, Rng};
        let mut rng = Rng::new(3);
        let m1 = random_sector(&mut rng, CdMode::Mode1, 100);
        assert!(matches!(probe_sector(100, &m1), Probe::User(u) if u == m1[16..2064]));
        // Wrong address or a damaged EDC: the drive decides.
        assert!(matches!(probe_sector(101, &m1), Probe::Unclear));
        let mut bad = m1;
        bad[500] ^= 1;
        assert!(matches!(probe_sector(100, &bad), Probe::Unclear));
        let f1 = random_sector(&mut rng, CdMode::Mode2Form1, 7);
        assert!(matches!(probe_sector(7, &f1), Probe::User(u) if u == f1[24..2072]));
        let f2 = random_sector(&mut rng, CdMode::Mode2Form2, 7);
        assert!(matches!(probe_sector(7, &f2), Probe::WrongMode));
        assert!(
            matches!(probe_sector(7, &[0u8; 2352]), Probe::WrongMode),
            "audio"
        );
        let mut half = f1;
        half[3..9].fill(0x55);
        assert!(
            matches!(probe_sector(7, &half), Probe::Unclear),
            "damaged sync"
        );
        assert!(matches!(probe_sector(7, &[0u8; 12]), Probe::Unclear));
    }
}
