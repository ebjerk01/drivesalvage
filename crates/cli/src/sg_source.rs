// SPDX-License-Identifier: GPL-3.0-or-later
//! `image --command-timeout MS`: the native engine reads an sd disk with SCSI
//! READ (16) through SG_IO, each command with its own timeout, instead of
//! read(2) under the kernel's per-device timeout (30 s by default).
//!
//! A short timeout lets the engine skip past a sector the drive is struggling
//! with in a fraction of a second and come back to it in a later phase. When
//! the timeout expires the kernel aborts the command and its error handler
//! may reset the device; the next command then sees UNIT ATTENTION (reset),
//! which is retried once.
//!
//! Outcomes: GOOD is data; RECOVERED ERROR is good data, counted; MEDIUM
//! ERROR, HARDWARE ERROR and other sense are a media failure of that command
//! (the engine trims and scrapes), reported with the sense explained and the
//! failing LBA from the INFORMATION field; UNIT ATTENTION after a reset and
//! ABORTED COMMAND are sent again once; the host adapter's DID_TIME_OUT is a timeout (left for later);
//! DID_NO_CONNECT / DID_BAD_TARGET, ENODEV, ENXIO and NOT READY with MEDIUM
//! NOT PRESENT mean the device went away; ILLEGAL REQUEST stops the run (the
//! disk does not take READ (16), or a wrong sector size).
//!
//! Every command goes through the transport's SCSI disk allow-list
//! (`allow_scsi::BLOCK_LIST`, READ (16), `Effect::Read`), which keeps the
//! complete sense data: no other command can be sent this way.
//!
//! Provenance: original code; SBC-3 5.13 (READ (16)), SPC-4 4.5 (sense), the
//! Linux SCSI generic driver's documented SG_IO interface (host status codes
//! from `include/scsi/scsi.h`, used only as numbers).

use std::io;

use drivesalvage_core::Policy;
use drivesalvage_image::{BlockSource, ReadError};
use drivesalvage_transport::mmc::SenseData;
use drivesalvage_transport::scsi::{explain, explain_within, read16, status_name};
use drivesalvage_transport::{ScsiResponse, ScsiTarget, Transport, TransportError};

/// SG_IO host status: the command timed out.
const DID_TIME_OUT: u16 = 0x03;
/// SG_IO host status: the device is not reachable.
const DID_NO_CONNECT: u16 = 0x01;
const DID_BAD_TARGET: u16 = 0x04;
/// Linux errno values: no such device, no such device or address.
const ENODEV: i32 = 19;
const ENXIO: i32 = 6;
/// Largest transfer when the kernel reports no limit.
const DEFAULT_MAX_BYTES: usize = 64 * 1024;

/// A disk read with READ (16) and a per-command timeout.
pub struct SgSource<T: Transport> {
    dev: T,
    size: u64,
    sector: u32,
    timeout_ms: u32,
    max_blocks: u32,
    /// Commands sent, timeouts seen, unit attentions and aborted commands
    /// retried, recovered errors (good data the disk had to work for),
    /// medium errors.
    pub commands: u64,
    pub timeouts: u64,
    pub retried_unit_attentions: u64,
    pub retried_aborted: u64,
    pub recovered: u64,
    pub medium_errors: u64,
    /// The explanation of the most recent sense data.
    pub last_sense: Option<String>,
    /// Where stall reports go (kept for a reopen).
    stall_sink: crate::stall::Sink,
}

fn err(kind: io::ErrorKind, msg: String) -> io::Error {
    io::Error::new(kind, msg)
}

impl<T: Transport> SgSource<T> {
    /// Over a transport to a disk of `size` bytes with `sector`-byte blocks.
    pub fn new(
        dev: T,
        size: u64,
        sector: u32,
        timeout_ms: u32,
        max_transfer: Option<usize>,
    ) -> io::Result<Self> {
        if ![512, 1024, 2048, 4096].contains(&sector) {
            return Err(err(
                io::ErrorKind::InvalidInput,
                format!(
                    "--command-timeout reads 512-, 1024-, 2048- or 4096-byte blocks, not {sector}"
                ),
            ));
        }
        let max = max_transfer
            .unwrap_or(DEFAULT_MAX_BYTES)
            .max(sector as usize);
        Ok(SgSource {
            dev,
            size,
            sector,
            timeout_ms,
            max_blocks: u32::try_from(max / sector as usize)
                .unwrap_or(u32::MAX)
                .clamp(1, 0xffff),
            commands: 0,
            timeouts: 0,
            retried_unit_attentions: 0,
            retried_aborted: 0,
            recovered: 0,
            medium_errors: 0,
            last_sense: None,
            stall_sink: crate::stall::Sink::Stderr,
        })
    }

    /// The per-command timeout.
    pub fn timeout_ms(&self) -> u32 {
        self.timeout_ms
    }

    /// A transport failure (no SCSI reply): timeout, device gone, ioctl error.
    fn classify(&mut self, e: TransportError, good: usize) -> ReadError {
        let io_e = |m: String| err(io::ErrorKind::Other, m);
        match e {
            TransportError::Host {
                host_status: DID_TIME_OUT,
                ..
            } => {
                self.timeouts += 1;
                ReadError::TimedOut {
                    good,
                    error: err(
                        io::ErrorKind::TimedOut,
                        format!("READ (16) timed out after {} ms", self.timeout_ms),
                    ),
                }
            }
            TransportError::Host {
                host_status: DID_NO_CONNECT | DID_BAD_TARGET,
                ..
            } => ReadError::Gone(io_e(format!("{e}"))),
            TransportError::Io(e) if matches!(e.raw_os_error(), Some(ENODEV | ENXIO)) => {
                ReadError::Gone(e)
            }
            TransportError::Io(e) if drivesalvage_image::source::is_media_error(&e) => {
                ReadError::Media { good, error: e }
            }
            e @ (TransportError::Host { .. } | TransportError::ShortTransfer { .. }) => {
                ReadError::Media {
                    good,
                    error: err(io::ErrorKind::Other, e.to_string()),
                }
            }
            e => ReadError::Fatal(io_e(e.to_string())),
        }
    }

    /// A SCSI reply with sense data: decided from the sense key, with the
    /// explanation (and the failing LBA from the INFORMATION field) in the
    /// error. `lba`/`blocks`: the command; `done`: good bytes before it.
    fn classify_sense(
        &mut self,
        s: &SenseData,
        r: &ScsiResponse,
        lba: u64,
        blocks: u64,
        done: usize,
    ) -> ReadError {
        let ss = self.sector as usize;
        // An INFORMATION field outside this command's blocks is not trusted.
        let named = s.information.filter(|&i| i >= lba && i < lba + blocks);
        let text = explain_within(s, lba, lba + blocks - 1);
        self.last_sense = Some(text.clone());
        let io_e = |m: String| err(io::ErrorKind::Other, m);
        match (s.key, s.asc) {
            (2, 0x3a) => ReadError::Gone(io_e(text)),
            (5, _) => ReadError::Fatal(io_e(format!("the disk refused READ (16): {text}"))),
            _ => {
                // Data before the failing block counts only when the device
                // both names that block and transferred up to it.
                let before = named.map_or(0, |i| {
                    ((i - lba) as usize * ss).min(r.transferred / ss * ss)
                });
                if s.key == 3 {
                    self.medium_errors += 1;
                }
                ReadError::Media {
                    good: done + before,
                    error: io_e(text),
                }
            }
        }
    }
}

impl<T: Transport> BlockSource for SgSource<T> {
    fn size(&self) -> u64 {
        self.size
    }

    fn sector_size(&self) -> u32 {
        self.sector
    }

    fn read_at(&mut self, pos: u64, buf: &mut [u8]) -> Result<(), ReadError> {
        let ss = self.sector as usize;
        if !pos.is_multiple_of(ss as u64) || !buf.len().is_multiple_of(ss) {
            return Err(ReadError::Fatal(err(
                io::ErrorKind::InvalidInput,
                format!("unaligned read of {} bytes at {pos}", buf.len()),
            )));
        }
        let mut done = 0;
        while done < buf.len() {
            let n = ((buf.len() - done) / ss).min(self.max_blocks as usize);
            let lba = (pos + done as u64) / ss as u64;
            let cmd = read16(lba, n as u32);
            let part = &mut buf[done..done + n * ss];
            let mut tries = 0;
            let r = loop {
                tries += 1;
                self.commands += 1;
                let r = match self.dev.scsi(
                    ScsiTarget::Block,
                    Policy::ReadOnly,
                    &cmd,
                    part,
                    self.timeout_ms,
                ) {
                    Ok(r) => r,
                    Err(e) => return Err(self.classify(e, done)),
                };
                // A reset (after an earlier timeout, a bus or USB bridge
                // reset) is reported once and the command did not run; an
                // ABORTED COMMAND is usually the connection. Both are sent
                // again once.
                let again = r.sense().is_some_and(|s| {
                    (s.key == 6 && s.asc != 0x28 && s.asc != 0x3a) || s.key == 0xb
                });
                if again && tries == 1 && !r.is_success() {
                    if r.sense().is_some_and(|s| s.key == 6) {
                        self.retried_unit_attentions += 1;
                    } else {
                        self.retried_aborted += 1;
                    }
                    continue;
                }
                break r;
            };
            if r.is_success() {
                if let Some(s) = r.recovered() {
                    self.recovered += 1;
                    self.last_sense = Some(explain(&s));
                }
                done += n * ss;
                continue;
            }
            return Err(match r.sense() {
                Some(s) => self.classify_sense(&s, &r, lba, n as u64, done),
                None => ReadError::Media {
                    good: done,
                    error: err(
                        io::ErrorKind::Other,
                        format!(
                            "READ (16) ended with SCSI status {:02x}h ({})",
                            r.status,
                            status_name(r.status)
                        ),
                    ),
                },
            });
        }
        Ok(())
    }
}

/// Opens an sd disk node for SG_IO reads.
#[cfg(target_os = "linux")]
pub fn open(
    path: &std::path::Path,
    sector: u32,
    timeout_ms: u32,
    stall: crate::stall::Sink,
) -> io::Result<SgSource<drivesalvage_transport::Watched<drivesalvage_transport::linux::LinuxDevice>>>
{
    use std::io::{Seek, SeekFrom};
    use std::os::unix::fs::FileTypeExt;

    use drivesalvage_transport::linux::{DeviceKind, LinuxDevice};
    let real = std::fs::canonicalize(path)?;
    let is_sd = real
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("sd"));
    if DeviceKind::from_path(path) != Some(DeviceKind::AtaSat) || !is_sd {
        return Err(err(
            io::ErrorKind::InvalidInput,
            format!(
                "--command-timeout reads SCSI disks (SATA, SAS, USB, UAS: /dev/sdX); {} is not one",
                path.display()
            ),
        ));
    }
    let mut f = std::fs::File::open(path)?;
    if !f.metadata()?.file_type().is_block_device() {
        return Err(err(
            io::ErrorKind::InvalidInput,
            format!("{} is not a block device", path.display()),
        ));
    }
    let size = f.seek(SeekFrom::End(0))?;
    let dev = LinuxDevice::open(path, DeviceKind::AtaSat)?;
    let max = dev.max_transfer_bytes();
    // READ (16) runs on an I/O thread with a stall watchdog (crate::stall);
    // the first Ctrl-C (SIGINT, SIGTERM, SIGHUP) ends a wait for a command
    // the kernel does not return.
    let dev = crate::stall::watch(
        dev,
        std::time::Duration::from_millis(u64::from(timeout_ms)),
        None,
        || drivesalvage_image::signal::stop_flag().load(std::sync::atomic::Ordering::SeqCst),
        stall,
    )
    .map_err(io::Error::other)?;
    let mut s = SgSource::new(dev, size, sector, timeout_ms, max)?;
    s.stall_sink = stall;
    Ok(s)
}

impl<T: Transport> SgSource<T> {
    /// The commands the disk did not answer within their timeout plus the
    /// stall grace.
    pub fn stalls(&self) -> Vec<crate::stall::StallEntry> {
        crate::stall::entries(&self.dev)
    }

    /// Where stall reports go.
    pub fn stall_sink(&self) -> crate::stall::Sink {
        self.stall_sink
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivesalvage_transport::mock::{MmcDevice, MmcReply, MockTransport};

    /// A disk of 512-byte blocks whose block `bad` fails, and that reports a
    /// reset to the first command.
    struct Disk {
        bad: u64,
        reset_pending: bool,
        cdbs: std::rc::Rc<std::cell::RefCell<Vec<Vec<u8>>>>,
    }

    impl MmcDevice for Disk {
        fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
            self.cdbs.borrow_mut().push(cdb.to_vec());
            if std::mem::take(&mut self.reset_pending) {
                return MmcReply::sense(6, 0x29, 0);
            }
            assert_eq!(cdb[0], 0x88);
            let lba = u64::from_be_bytes(cdb[2..10].try_into().unwrap());
            let n = u32::from_be_bytes(cdb[10..14].try_into().unwrap()) as u64;
            for (i, l) in (lba..lba + n).enumerate() {
                if l == self.bad {
                    return MmcReply::Check {
                        sense: vec![0x70, 0, 3, 0, 0, 0, 0, 10, 0, 0, 0, 0, 0x11, 0, 0, 0, 0, 0],
                        transferred: i * 512,
                    };
                }
                buf[i * 512..(i + 1) * 512].fill(l as u8);
            }
            MmcReply::Good {
                transferred: buf.len(),
            }
        }
    }

    #[test]
    fn reads_in_transfer_sized_commands_and_reports_media_errors() {
        let cdbs = std::rc::Rc::default();
        let t = MockTransport::new().with_mmc(Disk {
            bad: 40,
            reset_pending: true,
            cdbs: std::rc::Rc::clone(&cdbs),
        });
        let mut s = SgSource::new(t, 1 << 20, 512, 500, Some(8 * 512)).unwrap();
        let mut buf = vec![0u8; 32 * 512];
        s.read_at(0, &mut buf).unwrap();
        assert!(buf
            .chunks(512)
            .enumerate()
            .all(|(i, b)| b.iter().all(|&x| x == i as u8)));
        // 4 commands of 8 blocks, plus the retry after the reset.
        assert_eq!((s.commands, s.retried_unit_attentions), (5, 1));
        assert!(cdbs.borrow().iter().all(|c| c.len() == 16 && c[0] == 0x88));
        let mut buf = vec![0u8; 16 * 512];
        match s.read_at(32 * 512, &mut buf) {
            Err(ReadError::Media { good, .. }) => assert_eq!(good, 8 * 512),
            o => panic!("{o:?}"),
        }
        assert!(matches!(
            s.read_at(3, &mut [0u8; 512]),
            Err(ReadError::Fatal(_))
        ));
        assert!(SgSource::new(MockTransport::new(), 0, 520, 500, None).is_err());
    }

    /// Blocks 0-99 read; 50 is RECOVERED, 60 aborts once, 70 is a medium error
    /// with the LBA in the INFORMATION field and the data before it transferred.
    struct Sensing {
        aborted: bool,
    }

    impl MmcDevice for Sensing {
        fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
            let lba = u64::from_be_bytes(cdb[2..10].try_into().unwrap());
            let n = u32::from_be_bytes(cdb[10..14].try_into().unwrap()) as u64;
            buf.fill(0x33);
            let r = lba..lba + n;
            if r.contains(&60) && !self.aborted {
                self.aborted = true;
                return MmcReply::sense(0xb, 0x47, 0);
            }
            if r.contains(&90) {
                // A fixed INFORMATION value outside the command (scsi_debug
                // reports 0x1234 for every injected medium error).
                return MmcReply::Check {
                    sense: drivesalvage_transport::mmc::fixed_sense(3, 0x11, 0, Some(0x1234)),
                    transferred: buf.len(),
                };
            }
            if r.contains(&70) {
                return MmcReply::Check {
                    sense: drivesalvage_transport::mmc::fixed_sense(3, 0x11, 0, Some(70)),
                    transferred: ((70 - lba) * 512) as usize,
                };
            }
            if r.contains(&50) {
                return MmcReply::Check {
                    sense: drivesalvage_transport::mmc::fixed_sense(1, 0x18, 0, Some(50)),
                    transferred: buf.len(),
                };
            }
            MmcReply::Good {
                transferred: buf.len(),
            }
        }
    }

    #[test]
    fn sense_is_explained_with_the_failing_lba() {
        let t = MockTransport::new().with_mmc(Sensing { aborted: false });
        let mut s = SgSource::new(t, 100 * 512, 512, 500, Some(16 * 512)).unwrap();
        let mut buf = vec![0u8; 16 * 512];
        s.read_at(48 * 512, &mut buf).unwrap();
        assert_eq!(s.recovered, 1);
        assert!(s
            .last_sense
            .as_deref()
            .unwrap()
            .contains("recovered error at LBA 50"));
        s.read_at(56 * 512, &mut buf[..8 * 512]).unwrap();
        assert_eq!(s.retried_aborted, 1);
        match s.read_at(64 * 512, &mut buf) {
            Err(ReadError::Media { good, error }) => {
                assert_eq!(good, 6 * 512, "blocks 64-69 were transferred before LBA 70");
                let m = error.to_string();
                assert!(m.contains("medium error at LBA 70"), "{m}");
            }
            o => panic!("{o:?}"),
        }
        assert_eq!(s.medium_errors, 1);
        match s.read_at(88 * 512, &mut buf[..8 * 512]) {
            Err(ReadError::Media { good, error }) => {
                assert_eq!(good, 0, "an INFORMATION outside the read names no block");
                let m = error.to_string();
                assert!(
                    m.starts_with("medium error in LBA 88-95 (the device named LBA 4660"),
                    "{m}"
                );
            }
            o => panic!("{o:?}"),
        }
    }

    /// A disk whose READ (16) of block 8 never returns until the gate opens.
    struct Stuck(std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);

    impl MmcDevice for Stuck {
        fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
            let lba = u64::from_be_bytes(cdb[2..10].try_into().unwrap());
            let n = u64::from(u32::from_be_bytes(cdb[10..14].try_into().unwrap()));
            if (lba..lba + n).contains(&8) {
                let (m, c) = &*self.0;
                let g = m.lock().unwrap();
                let _g = c.wait_while(g, |open| !*open).unwrap();
            }
            buf.fill(0x5a);
            MmcReply::Good {
                transferred: buf.len(),
            }
        }
    }

    #[test]
    fn a_disk_that_stops_answering_ends_the_read() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{mpsc, Arc, Condvar, Mutex};
        use std::time::Duration;

        use drivesalvage_transport::watchdog::{StallConfig, StallPhase};
        use drivesalvage_transport::Watched;

        let (done_tx, done_rx) = mpsc::channel();
        let gate: Arc<(Mutex<bool>, Condvar)> = Arc::default();
        let g = Arc::clone(&gate);
        let body = std::thread::spawn(move || {
            let stop = Arc::new(AtomicBool::new(false));
            let (s1, s2) = (Arc::clone(&stop), Arc::clone(&stop));
            let w = Watched::spawn(move || MockTransport::new().with_mmc(Stuck(g)))
                .unwrap()
                .with_config(StallConfig {
                    grace: Duration::from_millis(50),
                    poll: Duration::from_millis(5),
                    repeat: Duration::from_millis(50),
                    busy_wait: Duration::from_millis(20),
                })
                .with_cancel(move || s1.load(Ordering::SeqCst))
                .with_observer(move |n| {
                    if n.phase == StallPhase::Stalled {
                        s2.store(true, Ordering::SeqCst);
                    }
                });
            // 100 ms command timeout, four blocks per command.
            let mut src = SgSource::new(w, 64 * 512, 512, 100, Some(4 * 512)).unwrap();
            let mut buf = vec![0u8; 16 * 512];
            let e = src.read_at(0, &mut buf).unwrap_err();
            let _ = done_tx.send((e.to_string(), src.stalls()));
        });
        let (e, stalls) = done_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("the stalled read did not end within 20 s");
        assert!(e.contains("drive not answering"), "{e}");
        assert_eq!(stalls.len(), 1);
        assert!(stalls[0].abandoned());
        assert_eq!(stalls[0].lba, Some(8));
        // Release the stuck worker.
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        body.join().unwrap();
    }
}
