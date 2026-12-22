// SPDX-License-Identifier: GPL-3.0-or-later
//! The bridge: every SCSI command the kernel queues on a vhba target goes to a
//! [`ScsiTarget`] (the `vdrive` engine: the read-only drive or the writable
//! recorder), and its status, sense and data go back.
//!
//! The bridge is generic. It does not look at opcodes: whatever the target
//! accepts works through the kernel (reads, the volatile drive settings, and
//! on a [`VirtualRecorder`] the write commands of a burn). Data-out commands
//! go to `command_out`, everything else to `command`. Only LUN 0 exists; other LUNs answer INQUIRY with
//! peripheral qualifier 011b and anything else with LOGICAL UNIT NOT SUPPORTED.
//!
//! Provenance: SPC-4 (T10/1731-D) 6.4.2 (peripheral qualifier 011b) and the
//! additional sense code 25h/00h; the vhba wire format in [`crate::proto`].
//! Original code.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;

use drivesalvage_vdrive::{Completion, Status, VirtualDrive, VirtualRecorder};

use crate::proto::{encode_response, Data, Outcome, Request, MAX_TRANSFER, REQUEST_LEN};

/// Something that executes SCSI commands: a virtual drive.
pub trait ScsiTarget {
    /// Executes `cdb` for `lun`. `data` says the direction (and carries the
    /// data-out bytes); `data_in` is the data-in buffer, sized to the
    /// command's allocation.
    fn execute(&mut self, lun: u32, cdb: &[u8], data: &Data, data_in: &mut [u8]) -> Outcome;
}

fn outcome(c: Completion) -> Outcome {
    match c.status {
        Status::Good => Outcome::Good {
            transferred: c.transferred,
        },
        Status::Check(s) => Outcome::Check { sense: s.fixed() },
    }
}

/// LOGICAL UNIT NOT SUPPORTED (ILLEGAL REQUEST, 25h/00h), fixed format.
fn lun_not_supported() -> Vec<u8> {
    let mut s = vec![0u8; 18];
    s[0] = 0x70;
    s[2] = 0x05;
    s[7] = 10;
    s[12] = 0x25;
    s
}

impl ScsiTarget for VirtualDrive {
    fn execute(&mut self, lun: u32, cdb: &[u8], data: &Data, data_in: &mut [u8]) -> Outcome {
        if lun != 0 {
            return other_lun(cdb, data_in);
        }
        match data {
            Data::Out(d) => outcome(self.command_out(cdb, d)),
            Data::None => outcome(self.command(cdb, &mut [])),
            Data::In(_) => outcome(self.command(cdb, data_in)),
        }
    }
}

impl ScsiTarget for VirtualRecorder {
    fn execute(&mut self, lun: u32, cdb: &[u8], data: &Data, data_in: &mut [u8]) -> Outcome {
        if lun != 0 {
            return other_lun(cdb, data_in);
        }
        match data {
            Data::Out(d) => outcome(self.command_out(cdb, d)),
            Data::None => outcome(self.command(cdb, &mut [])),
            Data::In(_) => outcome(self.command(cdb, data_in)),
        }
    }
}

/// The answer of a LUN that does not exist.
pub fn other_lun(cdb: &[u8], data_in: &mut [u8]) -> Outcome {
    if cdb.first() == Some(&0x12) && cdb.get(1).is_some_and(|b| b & 1 == 0) {
        // Standard INQUIRY: peripheral qualifier 011b, device type 1Fh.
        let mut d = [0u8; 36];
        d[0] = 0x7F;
        d[2] = 0x05;
        d[3] = 0x02;
        d[4] = 31;
        let n = d.len().min(data_in.len());
        data_in[..n].copy_from_slice(&d[..n]);
        return Outcome::Good { transferred: n };
    }
    Outcome::Check {
        sense: lun_not_supported(),
    }
}

/// Counters of one bridge, shared with whoever watches it.
#[derive(Debug, Default)]
pub struct Stats {
    pub commands: AtomicU64,
    pub check_conditions: AtomicU64,
    pub bytes_in: AtomicU64,
    pub bytes_out: AtomicU64,
    /// Responses the kernel did not take (the command was aborted after a
    /// timeout, or the target is going away).
    pub lost_responses: AtomicU64,
    /// Requests that could not be parsed.
    pub bad_requests: AtomicU64,
}

/// A snapshot of [`Stats`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct StatsSnapshot {
    pub commands: u64,
    pub check_conditions: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub lost_responses: u64,
    pub bad_requests: u64,
}

impl Stats {
    pub fn snapshot(&self) -> StatsSnapshot {
        let g = |a: &AtomicU64| a.load(Ordering::Relaxed);
        StatsSnapshot {
            commands: g(&self.commands),
            check_conditions: g(&self.check_conditions),
            bytes_in: g(&self.bytes_in),
            bytes_out: g(&self.bytes_out),
            lost_responses: g(&self.lost_responses),
            bad_requests: g(&self.bad_requests),
        }
    }
}

/// Executes one request and returns the encoded response. `data_in` is
/// scratch space, grown as needed.
pub fn handle<T: ScsiTarget>(
    t: &mut T,
    req: &Request,
    data_in: &mut Vec<u8>,
    stats: &Stats,
) -> Vec<u8> {
    stats.commands.fetch_add(1, Ordering::Relaxed);
    let n = match req.data {
        Data::In(n) => n.min(MAX_TRANSFER * 16),
        _ => 0,
    };
    data_in.clear();
    data_in.resize(n, 0);
    if let Data::Out(d) = &req.data {
        stats.bytes_out.fetch_add(d.len() as u64, Ordering::Relaxed);
    }
    let o = t.execute(req.lun, req.cdb(), &req.data, data_in);
    if trace_enabled() {
        eprintln!("{}", trace_line(req, &o));
    }
    match &o {
        Outcome::Good { transferred } => {
            stats
                .bytes_in
                .fetch_add((*transferred).min(n) as u64, Ordering::Relaxed);
        }
        Outcome::Check { .. } => {
            stats.check_conditions.fetch_add(1, Ordering::Relaxed);
        }
    }
    encode_response(req.metatag, &o, data_in)
}

/// Whether every command is logged to stderr (`DRIVESALVAGE_VDRIVE_TRACE=1`),
/// to see what a burner or the kernel sends.
fn trace_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("DRIVESALVAGE_VDRIVE_TRACE").as_deref() == Ok("1"))
}

/// One trace line: the CDB, the direction and length, and the outcome.
pub fn trace_line(req: &Request, o: &Outcome) -> String {
    let cdb: Vec<String> = req.cdb().iter().map(|b| format!("{b:02x}")).collect();
    let dir = match &req.data {
        Data::None => "none".to_string(),
        Data::In(n) => format!("in {n}"),
        // Parameter lists (mode pages, cue sheets) in full, data blocks not.
        Data::Out(d) if d.len() <= 256 => format!(
            "out {} [{}]",
            d.len(),
            d.iter()
                .map(|b| format!("{b:02x}"))
                .collect::<Vec<_>>()
                .join(" ")
        ),
        Data::Out(d) => format!("out {}", d.len()),
    };
    let res = match o {
        Outcome::Good { transferred } => format!("GOOD {transferred}"),
        Outcome::Check { sense } => format!(
            "CHECK {:x}/{:02x}/{:02x}",
            sense.get(2).map_or(0, |k| k & 0x0f),
            sense.get(12).copied().unwrap_or(0),
            sense.get(13).copied().unwrap_or(0)
        ),
    };
    format!("vdrive trace: [{}] {dir} -> {res}", cdb.join(" "))
}

/// Fixed-format sense for a request the bridge could not parse: ILLEGAL
/// REQUEST, INVALID FIELD IN CDB (24h/00h).
fn invalid_field() -> Vec<u8> {
    let mut s = vec![0u8; 18];
    s[0] = 0x70;
    s[2] = 0x05;
    s[7] = 10;
    s[12] = 0x24;
    s
}

/// A vhba target served by the bridge.
#[cfg(target_os = "linux")]
pub struct Bridge {
    ctl: crate::sys::Control,
    buf: Vec<u8>,
    data_in: Vec<u8>,
    stats: Arc<Stats>,
}

#[cfg(target_os = "linux")]
impl Bridge {
    pub fn new(ctl: crate::sys::Control) -> Bridge {
        Bridge {
            ctl,
            buf: vec![0u8; REQUEST_LEN + MAX_TRANSFER],
            data_in: Vec::new(),
            stats: Arc::new(Stats::default()),
        }
    }

    pub fn address(&self) -> crate::sys::ScsiAddress {
        self.ctl.address()
    }

    pub fn stats(&self) -> Arc<Stats> {
        self.stats.clone()
    }

    /// Executes every queued command; returns how many.
    pub fn serve_pending<T: ScsiTarget>(&mut self, t: &mut T) -> io::Result<usize> {
        let mut served = 0;
        loop {
            let n = match self.ctl.next(&mut self.buf) {
                Ok(Some(n)) => n,
                Ok(None) => return Ok(served),
                // The kernel refuses a read into a buffer too small for the
                // request (EIO) and keeps the command queued: grow and retry.
                Err(e) if e.raw_os_error() == Some(libc::EIO) && self.buf.len() < (64 << 20) => {
                    let len = self.buf.len() * 2;
                    self.buf.resize(len, 0);
                    continue;
                }
                Err(e) => return Err(e),
            };
            served += 1;
            let resp = match Request::parse(&self.buf[..n]) {
                Ok(req) => handle(t, &req, &mut self.data_in, &self.stats),
                Err(_) => {
                    self.stats.bad_requests.fetch_add(1, Ordering::Relaxed);
                    if n < 4 {
                        // No metatag to answer; the kernel times the command out.
                        continue;
                    }
                    let tag =
                        u32::from_ne_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]);
                    encode_response(
                        tag,
                        &Outcome::Check {
                            sense: invalid_field(),
                        },
                        &[],
                    )
                }
            };
            if self.ctl.respond(&resp).is_err() {
                self.stats.lost_responses.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Serves commands until `stop` is set. Every `tick` (and after each batch
    /// of commands) `between` runs with the target, for operator actions such
    /// as eject; it returns `false` to stop.
    pub fn run<T: ScsiTarget>(
        &mut self,
        t: &mut T,
        stop: &AtomicBool,
        tick: Duration,
        mut between: impl FnMut(&mut T) -> bool,
    ) -> io::Result<()> {
        while !stop.load(Ordering::SeqCst) {
            if !between(t) {
                break;
            }
            if self.ctl.wait(tick)? {
                self.serve_pending(t)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{decode_response, STATUS_CHECK_CONDITION};
    use drivesalvage_vdrive::{DriveConfig, Medium};

    fn drive(name: &str) -> (VirtualDrive, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("ds-vhba-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let iso = dir.join("t.iso");
        let data: Vec<u8> = (0..32 * 2048u32).map(|i| (i / 2048) as u8).collect();
        std::fs::write(&iso, data).unwrap();
        let m = Medium::open(&iso, None).unwrap();
        let cfg = DriveConfig {
            vendor: "DSTEST".into(),
            ..DriveConfig::default()
        };
        (VirtualDrive::with_medium(cfg, m), dir)
    }

    fn run(d: &mut VirtualDrive, req: Request) -> crate::proto::Response {
        let stats = Stats::default();
        let mut buf = Vec::new();
        decode_response(&handle(d, &req, &mut buf, &stats)).unwrap()
    }

    #[test]
    fn commands_reach_the_engine() {
        let (mut d, dir) = drive("engine");
        let r = run(
            &mut d,
            Request::new(1, 0, &[0x12, 0, 0, 0, 96, 0], Data::In(96)),
        );
        assert_eq!((r.metatag, r.status), (1, 0));
        assert_eq!(&r.payload[8..16], b"DSTEST  ");
        assert_eq!(r.payload[0], 0x05);

        // READ (10) of LBA 3, two blocks.
        let r = run(
            &mut d,
            Request::new(2, 0, &[0x28, 0, 0, 0, 0, 3, 0, 0, 2, 0], Data::In(4096)),
        );
        assert_eq!(r.status, 0);
        assert_eq!(r.payload.len(), 4096);
        assert!(r.payload[..2048].iter().all(|&b| b == 3));
        assert!(r.payload[2048..].iter().all(|&b| b == 4));

        // Out of range: CHECK CONDITION with fixed sense 05/21/00.
        let r = run(
            &mut d,
            Request::new(3, 0, &[0x28, 0, 0, 0, 0, 200, 0, 0, 1, 0], Data::In(2048)),
        );
        assert_eq!(r.status, STATUS_CHECK_CONDITION);
        assert_eq!((r.payload[2], r.payload[12]), (5, 0x21));

        // TEST UNIT READY, no data.
        let r = run(&mut d, Request::new(4, 0, &[0; 6], Data::None));
        assert_eq!((r.status, r.payload.len()), (0, 0));

        // A write is refused by the read-only medium (DATA PROTECT).
        let r = run(
            &mut d,
            Request::new(
                5,
                0,
                &[0x2A, 0, 0, 0, 0, 0, 0, 0, 1, 0],
                Data::Out(vec![0; 2048]),
            ),
        );
        assert_eq!(r.status, STATUS_CHECK_CONDITION);

        // START STOP UNIT LoEj=1, Start=0 opens the tray: NOT READY afterwards.
        let r = run(
            &mut d,
            Request::new(6, 0, &[0x1B, 0, 0, 0, 0x02, 0], Data::None),
        );
        assert_eq!(r.status, 0);
        assert!(d.is_tray_open());
        let r = run(&mut d, Request::new(7, 0, &[0; 6], Data::None));
        assert_eq!((r.status, r.payload[2], r.payload[12]), (2, 2, 0x3A));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn other_luns_do_not_exist() {
        let (mut d, dir) = drive("luns");
        let r = run(
            &mut d,
            Request::new(1, 1, &[0x12, 0, 0, 0, 36, 0], Data::In(36)),
        );
        assert_eq!((r.status, r.payload[0]), (0, 0x7F));
        let r = run(&mut d, Request::new(2, 3, &[0; 6], Data::None));
        assert_eq!((r.status, r.payload[12]), (STATUS_CHECK_CONDITION, 0x25));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn hostile_cdbs_never_panic() {
        let (mut d, dir) = drive("fuzz");
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for i in 0..20_000u32 {
            let len = (next() % 16 + 1) as usize;
            let cdb: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            let data = match next() % 3 {
                0 => Data::None,
                1 => Data::In((next() % 70_000) as usize),
                _ => Data::Out((0..(next() % 300)).map(|_| next() as u8).collect()),
            };
            let r = run(&mut d, Request::new(i, (next() % 2) as u32, &cdb, data));
            assert_eq!(r.metatag, i);
            if d.is_tray_open() {
                d.close_tray();
            }
        }
        std::fs::remove_dir_all(dir).ok();
    }
}
