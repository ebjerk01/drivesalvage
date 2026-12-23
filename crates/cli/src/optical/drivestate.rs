// SPDX-License-Identifier: GPL-3.0-or-later
//! Opt-in drive-state control for `optical read` (off by default, by design):
//! the read speed (`--read-speed`, `--retry-speed`) and the Read Retry Count of
//! mode page 01h (`--drive-retries`), only with `--allow-drive-state`.
//!
//! - Every command goes through the transport's allow-list under
//!   [`Policy::ReadOnlyWithDriveState`]; see `drivesalvage-transport`'s
//!   `allow_mmc` for exactly what is permitted. Without `--allow-drive-state`
//!   the options are refused before the drive is opened.
//! - The original values are read first: the nominal read speed (GET
//!   PERFORMANCE) and page 01h (MODE SENSE (10)). The Read Retry Count is set
//!   before reading; the speed by the reader's [`PhaseHook`] before the forward
//!   reads and the retry reads, so `--retry-speed` applies to retries only.
//!   After each change the value is read back: drives round speeds.
//! - [`Session::restore`] puts everything back and verifies it: the speed goes
//!   back to the drive's default (SET CD SPEED FFFFh, or SET STREAMING with RDD
//!   = 1, since MMC has no way to read a previously selected speed), the page
//!   01h Read Retry Count to its original value, after which the whole page
//!   must equal the original. It runs once on every path: a finished, failed
//!   or stopped (Ctrl-C) read, an early return and a panic. A failed restore is
//!   reported loudly and makes the exit status non-zero. A second Ctrl-C kills
//!   the process without a restore; the drive drops both settings at power-off
//!   (and the speed when the medium is removed).
//! - The restore sends a command once more after a UNIT ATTENTION (a reset or
//!   medium change, which also resets the settings); with no medium in the
//!   drive the speed restore is moot (the drive dropped it with the medium).
//!   During the read a unit attention is never retried here: it must reach the
//!   reader, which stops on it.
//! - Speeds: on CD, SET CD SPEED (MMC-6 6.39) unless the drive reports Real Time
//!   Streaming without SET CD SPEED support; on DVD and BD, SET STREAMING (6.41)
//!   over the whole disc. `max` asks for the drive's default (optimal) speed,
//!   `min` for 1x of the medium, `Nx` for N times 1x: CD 176.4 kB/s (75 sectors
//!   of 2352 bytes per second, ECMA-130), DVD 1385 kB/s (11.08 Mbit/s,
//!   ECMA-267), BD 4500 kB/s (36 Mbit/s); `N` is kB/s (1000 bytes/s).
//!
//! Not yet run on a real drive. The real-drive checklist is in
//! docs/SAFETY.md.
//!
//! Provenance: original code over `drivesalvage-transport` (MMC-6 6.7 GET
//! PERFORMANCE, 6.11 MODE SELECT (10), 6.39 SET CD SPEED, 6.41 SET STREAMING,
//! 7.3 page 01h).

use serde::Serialize;

use drivesalvage_core::mmc::{parse_mode_sense10, parse_performance, MediaFamily};
use drivesalvage_core::Policy;
use drivesalvage_transport::mmc::{PageControl, StreamingRequest, SPEED_OPTIMAL};
use drivesalvage_transport::{MmcCommand, Transport, TransportError};

use super::probe::{describe, DriveReport};
use super::reader::{PhaseHook, ReadPhase, SpeedUsed};

/// The policy drive-state commands are sent under.
pub const POLICY: Policy = Policy::ReadOnlyWithDriveState;

/// GET PERFORMANCE descriptors asked for.
const PERF_DESCRIPTORS: u16 = 8;

/// `--read-speed` / `--retry-speed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeedArg {
    /// The drive's default (optimal) speed.
    Max,
    /// 1x of the medium.
    Min,
    /// kB/s (1000 bytes per second).
    Kbps(u32),
    /// A multiple of 1x, in tenths (`2.4x` = 24).
    Times(u32),
}

impl SpeedArg {
    /// `max`, `min`, `N` (kB/s) or `Nx` / `N.Mx` (times 1x of the medium).
    pub fn parse(flag: &str, v: &str) -> Result<SpeedArg, String> {
        let bad = || format!("{flag}: '{v}' is not max, min, N (kB/s) or Nx");
        let w = v.trim().to_ascii_lowercase();
        match w.as_str() {
            "max" => return Ok(SpeedArg::Max),
            "min" => return Ok(SpeedArg::Min),
            _ => {}
        }
        if let Some(x) = w.strip_suffix('x') {
            let (int, frac) = match x.split_once('.') {
                Some((i, f)) if f.len() == 1 => (i, f),
                Some(_) => return Err(bad()),
                None => (x, "0"),
            };
            let i: u32 = int.parse().map_err(|_| bad())?;
            let f: u32 = frac.parse().map_err(|_| bad())?;
            let tenths = i.checked_mul(10).and_then(|t| t.checked_add(f));
            return match tenths {
                Some(t) if (1..=1000).contains(&t) => Ok(SpeedArg::Times(t)),
                _ => Err(format!("{flag}: '{v}' must be 0.1x to 100x")),
            };
        }
        let n: u32 = w.parse().map_err(|_| bad())?;
        if !(1..=1_000_000).contains(&n) {
            return Err(format!("{flag}: '{v}' must be 1 to 1000000 kB/s"));
        }
        Ok(SpeedArg::Kbps(n))
    }

    /// kB/s to request on `media`; 0 = the drive's default (maximum).
    pub fn resolve(self, media: MediaFamily) -> Result<u32, String> {
        let one_x_tenths = match media {
            MediaFamily::Cd => Some(1_764u64),
            MediaFamily::Dvd => Some(13_850),
            MediaFamily::Bd => Some(45_000),
            _ => None,
        };
        let times = |t: u32| {
            one_x_tenths
                .map(|x| ((u64::from(t) * x + 50) / 100).max(1) as u32)
                .ok_or_else(|| "speeds in x need a CD, DVD or BD medium".to_string())
        };
        match self {
            SpeedArg::Max => Ok(0),
            SpeedArg::Min => times(10),
            SpeedArg::Kbps(n) => Ok(n),
            SpeedArg::Times(t) => times(t),
        }
    }
}

/// The drive-state options of `optical read`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DriveStateArgs {
    /// `--allow-drive-state`: the required gate.
    pub allow: bool,
    /// `--read-speed`: every read.
    pub read_speed: Option<SpeedArg>,
    /// `--retry-speed`: retry reads only (defaults to `--read-speed`).
    pub retry_speed: Option<SpeedArg>,
    /// `--drive-retries`: page 01h Read Retry Count for the run.
    pub drive_retries: Option<u8>,
    /// `--sweep-drive-retries`: the Read Retry Count for the forward reads
    /// (sweep and fill) only; the retry reads use `--drive-retries`, or the
    /// drive's own count.
    pub sweep_retries: Option<u8>,
}

impl DriveStateArgs {
    /// Whether any drive setting is to be changed.
    pub fn wants_changes(&self) -> bool {
        self.read_speed.is_some()
            || self.retry_speed.is_some()
            || self.drive_retries.is_some()
            || self.sweep_retries.is_some()
    }

    /// Refuses drive-setting options without `--allow-drive-state`.
    pub fn check(&self) -> Result<(), String> {
        if self.wants_changes() && !self.allow {
            return Err(
                "--read-speed, --retry-speed, --drive-retries and --sweep-drive-retries change \
                 drive settings (volatile: \
                 not on the disc, gone at power-off); add --allow-drive-state to permit that \
                 (see docs/SAFETY.md)"
                    .into(),
            );
        }
        Ok(())
    }
}

/// How the speed is set on this medium.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SpeedCommand {
    SetCdSpeed,
    SetStreaming,
}

/// What the drive-state control set and restored.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DriveStateReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed_command: Option<SpeedCommand>,
    /// Nominal read speed before any change (GET PERFORMANCE), kB/s.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed_before_kbps: Option<u32>,
    /// Speed of the forward reads, as first applied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_speed: Option<SpeedUsed>,
    /// Speed of the retry reads, as first applied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_speed: Option<SpeedUsed>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_count_before: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_count_requested: Option<u8>,
    /// The Read Retry Count read back after the change.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_count_accepted: Option<u8>,
    /// `--sweep-drive-retries`: the count for the sweep and fill reads.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sweep_retry_count: Option<u8>,
    /// Read Retry Count changes between the forward and the retry reads.
    #[serde(skip_serializing_if = "is_zero")]
    pub retry_count_switches: u32,
    /// Whether the speed was changed (and so restored).
    pub speed_changed: bool,
    /// Whether the Read Retry Count was changed (and so restored).
    pub retry_count_changed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed_after_restore_kbps: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_count_after_restore: Option<u8>,
    /// Every change was undone and verified (true when nothing was changed).
    pub restored: bool,
    /// Why the restore failed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub restore_errors: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// A transport error, with a hint when the kernel refused the command.
fn explain(e: &TransportError) -> String {
    let mut s = describe(e);
    if let TransportError::Io(io) = e {
        // EPERM or EACCES.
        if matches!(io.raw_os_error(), Some(1 | 13)) {
            s.push_str(
                " (the kernel lets only root / CAP_SYS_RAWIO send drive-setting commands on the \
                 read-only descriptor; drivesalvage never reopens the drive for writing)",
            );
        }
    }
    s
}

/// Whether a restore may send a command once more: after a UNIT ATTENTION
/// (a reset or medium change, reported once and consumed by the command it
/// failed). Only after the read: during it, a unit attention must reach the
/// reader, which stops on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ua {
    Fail,
    RetryOnce,
}

fn unit_attention(e: &TransportError) -> bool {
    matches!(e, TransportError::Sense { key: 0x06, .. })
}

/// NOT READY, MEDIUM NOT PRESENT: the drive has dropped the selected speed
/// with the medium (MMC-6 6.39.3, 6.41.3.1).
fn no_medium(e: &TransportError) -> bool {
    matches!(
        e,
        TransportError::Sense {
            key: 0x02,
            asc: 0x3a,
            ..
        }
    )
}

fn with_ua<R>(
    ua: Ua,
    mut f: impl FnMut() -> Result<R, TransportError>,
) -> Result<R, TransportError> {
    match f() {
        Err(e) if ua == Ua::RetryOnce && unit_attention(&e) => f(),
        r => r,
    }
}

fn fetch<T: Transport + ?Sized>(
    dev: &mut T,
    cmd: MmcCommand,
    alloc: usize,
    ua: Ua,
) -> Result<Vec<u8>, TransportError> {
    with_ua(ua, || {
        let mut buf = vec![0u8; alloc];
        let out = dev.mmc_in(&cmd, &mut buf)?;
        buf.truncate(out.transferred);
        Ok(buf)
    })
}

/// The current page 01h (MODE SENSE (10)).
fn read_page_01<T: Transport + ?Sized>(dev: &mut T, ua: Ua) -> Result<Vec<u8>, String> {
    let b = fetch(
        dev,
        MmcCommand::mode_sense10(PageControl::Current, 0x01, 265),
        265,
        ua,
    )
    .map_err(|e| describe(&e))?;
    let pages = parse_mode_sense10(&b).map_err(|e| e.to_string())?;
    pages
        .into_iter()
        .find(|p| p.code == 0x01 && p.bytes.len() >= 4)
        .map(|p| p.bytes)
        .ok_or_else(|| "the drive returned no page 01h".into())
}

/// The nominal read speed the drive reports (GET PERFORMANCE): the highest of
/// its descriptors. `None` without descriptors.
fn read_speed<T: Transport + ?Sized>(dev: &mut T, ua: Ua) -> Result<Option<u32>, String> {
    let n = usize::from(PERF_DESCRIPTORS);
    let b = fetch(
        dev,
        MmcCommand::get_performance_read(PERF_DESCRIPTORS),
        8 + 16 * n,
        ua,
    )
    .map_err(|e| describe(&e))?;
    let p = parse_performance(&b).map_err(|e| e.to_string())?;
    Ok(p.iter().map(|d| d.start_kbps.max(d.end_kbps)).max())
}

/// Page 01h equality, ignoring the PS bit (reserved in MODE SELECT).
fn same_page(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a[0] & 0x3f == b[0] & 0x3f && a[1..] == b[1..]
}

/// An active drive-state change for one `optical read` run.
#[derive(Debug)]
pub struct Session {
    report: DriveStateReport,
    command: SpeedCommand,
    end_lba: u32,
    /// Resolved speeds in kB/s (0 = default).
    read_kbps: Option<u32>,
    retry_kbps: Option<u32>,
    /// The speed this session last set, and what it reported.
    applied: Option<(u32, SpeedUsed)>,
    original_page: Option<Vec<u8>>,
    /// Read Retry Count for the forward and the retry reads, and the one set.
    forward_count: Option<u8>,
    retry_count: Option<u8>,
    count_now: Option<u8>,
    finished: bool,
}

impl Session {
    /// Saves the original values and sets the Read Retry Count; speeds are set
    /// later by the reader's phase hook. `None` when nothing is to change. On an
    /// error, whatever was changed is restored first and the error says how
    /// that went.
    pub fn begin<T: Transport + ?Sized>(
        dev: &mut T,
        a: &DriveStateArgs,
        r: &DriveReport,
        range_end: i64,
    ) -> Result<Option<Session>, String> {
        a.check()?;
        if !a.wants_changes() {
            return Ok(None);
        }
        let media = r.summary.media;
        let mut s = Session {
            report: DriveStateReport {
                restored: true,
                ..DriveStateReport::default()
            },
            command: SpeedCommand::SetStreaming,
            end_lba: r
                .capacity
                .map(|c| c.last_lba)
                .unwrap_or_else(|| u32::try_from(range_end.saturating_sub(1)).unwrap_or(0)),
            read_kbps: None,
            retry_kbps: None,
            applied: None,
            original_page: None,
            forward_count: None,
            retry_count: None,
            count_now: None,
            finished: false,
        };
        if a.read_speed.is_some() || a.retry_speed.is_some() {
            if !matches!(media, MediaFamily::Cd | MediaFamily::Dvd | MediaFamily::Bd) {
                return Err("speed control needs a CD, DVD or BD medium".into());
            }
            let rts = r.configuration.as_ref().and_then(|c| c.real_time_streaming);
            s.command = match (media, rts) {
                (MediaFamily::Cd, Some(f)) if !f.set_cd_speed => SpeedCommand::SetStreaming,
                (MediaFamily::Cd, _) => SpeedCommand::SetCdSpeed,
                _ => SpeedCommand::SetStreaming,
            };
            if rts.is_none() {
                s.report.notes.push(
                    "the drive does not report the Real Time Streaming feature; it may refuse \
                     speed commands"
                        .into(),
                );
            }
            s.report.speed_command = Some(s.command);
            let command = s.command;
            let resolve = |v: Option<SpeedArg>| -> Result<Option<u32>, String> {
                let Some(v) = v else { return Ok(None) };
                let k = v.resolve(media)?;
                if command == SpeedCommand::SetCdSpeed && k > 0xFFFE {
                    return Err(format!("{k} kB/s is above what SET CD SPEED can express"));
                }
                Ok(Some(k))
            };
            s.read_kbps = resolve(a.read_speed)?;
            s.retry_kbps = resolve(a.retry_speed)?;
            match read_speed(dev, Ua::Fail) {
                Ok(v) => s.report.speed_before_kbps = v,
                Err(e) => s.report.notes.push(format!(
                    "could not read the speed before (GET PERFORMANCE): {e}"
                )),
            }
        }
        if let Some(n) = a.sweep_retries.or(a.drive_retries) {
            let page = read_page_01(dev, Ua::Fail)
                .map_err(|e| format!("could not read mode page 01h before the change: {e}"))?;
            s.report.retry_count_before = Some(page[3]);
            s.report.retry_count_requested = a.drive_retries;
            s.report.sweep_retry_count = a.sweep_retries;
            // The first reads are forward reads.
            s.forward_count = Some(n);
            s.retry_count = Some(a.drive_retries.unwrap_or(page[3]));
            s.count_now = Some(n);
            s.original_page = Some(page);
            // From here on a restore is attempted, even if the change fails.
            s.report.retry_count_changed = true;
            if let Err(e) = dev.mmc_set_read_retry_count(POLICY, n) {
                let mut msg = format!("could not set the read retry count: {}", explain(&e));
                s.restore(dev);
                msg.push_str(&s.restore_summary());
                return Err(msg);
            }
            match read_page_01(dev, Ua::Fail) {
                Ok(p) => s.report.retry_count_accepted = Some(p[3]),
                Err(e) => s
                    .report
                    .notes
                    .push(format!("could not read back the read retry count: {e}")),
            }
        }
        Ok(Some(s))
    }

    /// The report so far.
    pub fn report(&self) -> &DriveStateReport {
        &self.report
    }

    fn send_speed<T: Transport + ?Sized>(
        &self,
        dev: &mut T,
        kbps: u32,
    ) -> Result<(), TransportError> {
        match self.command {
            SpeedCommand::SetCdSpeed => {
                let v = if kbps == 0 {
                    SPEED_OPTIMAL
                } else {
                    u16::try_from(kbps).unwrap_or(SPEED_OPTIMAL - 1)
                };
                dev.mmc_drive_state(POLICY, &MmcCommand::set_cd_speed(v), &[])?;
            }
            SpeedCommand::SetStreaming => {
                let req = if kbps == 0 {
                    StreamingRequest::RestoreDefaults
                } else {
                    StreamingRequest::Read {
                        start_lba: 0,
                        end_lba: self.end_lba,
                        kbps,
                    }
                };
                dev.mmc_drive_state(
                    POLICY,
                    &MmcCommand::set_streaming_performance(),
                    &req.to_bytes(),
                )?;
            }
        }
        Ok(())
    }

    /// Undoes every change and verifies it. Runs once; returns whether it ran
    /// now (false when it had already run).
    pub fn restore<T: Transport + ?Sized>(&mut self, dev: &mut T) -> bool {
        if self.finished {
            return false;
        }
        self.finished = true;
        let mut errors = Vec::new();
        if self.report.speed_changed {
            match with_ua(Ua::RetryOnce, || self.send_speed(dev, 0)) {
                Ok(()) => match read_speed(dev, Ua::RetryOnce) {
                    Ok(v) => {
                        self.report.speed_after_restore_kbps = v;
                        if let (Some(b), Some(a)) = (self.report.speed_before_kbps, v) {
                            if a != b {
                                self.report.notes.push(format!(
                                    "after the restore the drive reports {a} kB/s, before the \
                                     run {b} kB/s: it is back at its default speed, which a \
                                     speed chosen by other software may have differed from"
                                ));
                            }
                        }
                    }
                    Err(e) => self
                        .report
                        .notes
                        .push(format!("could not read the speed after the restore: {e}")),
                },
                Err(e) if no_medium(&e) => self.report.notes.push(
                    "no medium at the restore: the drive dropped the selected speed with the \
                     medium (MMC-6 6.39.3)"
                        .into(),
                ),
                Err(e) => errors.push(format!(
                    "read speed: could not return the drive to its default speed: {}",
                    explain(&e)
                )),
            }
        }
        if self.report.retry_count_changed {
            if let Some(orig) = self.original_page.clone() {
                let set = with_ua(Ua::RetryOnce, || {
                    dev.mmc_set_read_retry_count(POLICY, orig[3])
                });
                if let Err(e) = set {
                    errors.push(format!(
                        "read retry count: could not set it back to {}: {}",
                        orig[3],
                        explain(&e)
                    ));
                }
                match read_page_01(dev, Ua::RetryOnce) {
                    Ok(p) => {
                        self.report.retry_count_after_restore = Some(p[3]);
                        if !same_page(&p, &orig) {
                            errors.push(format!(
                                "mode page 01h after the restore ({:02x?}) differs from before \
                                 ({orig:02x?})",
                                p
                            ));
                        }
                    }
                    Err(e) => errors.push(format!(
                        "read retry count: could not verify the restore: {e}"
                    )),
                }
            }
        }
        self.report.restored = errors.is_empty();
        self.report.restore_errors = errors;
        true
    }

    /// One-line summary of the restore for error messages.
    pub fn restore_summary(&self) -> String {
        if !self.report.speed_changed && !self.report.retry_count_changed {
            String::new()
        } else if self.report.restored {
            "; the drive settings were restored".into()
        } else {
            format!(
                "; WARNING: drive settings NOT restored: {}",
                self.report.restore_errors.join("; ")
            )
        }
    }
}

impl<T: Transport + ?Sized> PhaseHook<T> for Session {
    fn enter(&mut self, dev: &mut T, phase: ReadPhase) -> Result<Option<SpeedUsed>, String> {
        // With --sweep-drive-retries the Read Retry Count differs per phase.
        let count = match phase {
            ReadPhase::Forward => self.forward_count,
            ReadPhase::Retry => self.retry_count,
        };
        if let Some(n) = count.filter(|&n| self.count_now != Some(n)) {
            dev.mmc_set_read_retry_count(POLICY, n)
                .map_err(|e| format!("could not set the read retry count: {}", explain(&e)))?;
            self.count_now = Some(n);
            self.report.retry_count_switches += 1;
        }
        let default = self.report.speed_changed.then_some(0);
        let want = match phase {
            ReadPhase::Forward => self.read_kbps.or(default),
            ReadPhase::Retry => self.retry_kbps.or(self.read_kbps).or(default),
        };
        let Some(kbps) = want else {
            return Ok(None);
        };
        let used = match self.applied {
            Some((k, used)) if k == kbps => used,
            _ => {
                self.report.speed_changed = true;
                self.send_speed(dev, kbps)
                    .map_err(|e| format!("could not set the read speed: {}", explain(&e)))?;
                let accepted = match read_speed(dev, Ua::Fail) {
                    Ok(v) => v,
                    Err(e) => {
                        self.report
                            .notes
                            .push(format!("could not read back the read speed: {e}"));
                        None
                    }
                };
                let used = SpeedUsed {
                    requested_kbps: kbps,
                    accepted_kbps: accepted,
                };
                self.applied = Some((kbps, used));
                used
            }
        };
        let slot = match phase {
            ReadPhase::Forward => &mut self.report.read_speed,
            ReadPhase::Retry => &mut self.report.retry_speed,
        };
        slot.get_or_insert(used);
        Ok(Some(used))
    }
}

/// Display of a requested speed.
pub fn speed_label(kbps: u32) -> String {
    if kbps == 0 {
        "max (the drive's default)".into()
    } else {
        format!("{kbps} kB/s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speed_arguments() {
        let p = |v| SpeedArg::parse("--read-speed", v);
        assert_eq!(p("max"), Ok(SpeedArg::Max));
        assert_eq!(p("MIN"), Ok(SpeedArg::Min));
        assert_eq!(p("1385"), Ok(SpeedArg::Kbps(1385)));
        assert_eq!(p("4x"), Ok(SpeedArg::Times(40)));
        assert_eq!(p("2.4x"), Ok(SpeedArg::Times(24)));
        for bad in ["", "0", "fast", "x", "2.45x", "0x", "101x", "-4", "1000001"] {
            assert!(p(bad).is_err(), "{bad}");
        }
        let cd = MediaFamily::Cd;
        assert_eq!(SpeedArg::Max.resolve(cd), Ok(0));
        assert_eq!(SpeedArg::Min.resolve(cd), Ok(176));
        assert_eq!(SpeedArg::Times(40).resolve(cd), Ok(706));
        assert_eq!(SpeedArg::Times(480).resolve(cd), Ok(8_467));
        assert_eq!(SpeedArg::Times(24).resolve(MediaFamily::Dvd), Ok(3_324));
        assert_eq!(SpeedArg::Min.resolve(MediaFamily::Bd), Ok(4_500));
        assert_eq!(SpeedArg::Kbps(999).resolve(MediaFamily::Other), Ok(999));
        assert!(SpeedArg::Times(10).resolve(MediaFamily::Other).is_err());
    }

    #[test]
    fn the_gate() {
        let mut a = DriveStateArgs::default();
        assert!(a.check().is_ok() && !a.wants_changes());
        a.drive_retries = Some(3);
        assert!(a.check().unwrap_err().contains("--allow-drive-state"));
        a.allow = true;
        assert!(a.check().is_ok());
        let a = DriveStateArgs {
            sweep_retries: Some(0),
            ..DriveStateArgs::default()
        };
        assert!(a.wants_changes());
        assert!(a.check().is_err());
    }
}

#[cfg(test)]
mod e2e;
