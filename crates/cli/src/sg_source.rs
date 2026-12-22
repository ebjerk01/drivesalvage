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
//! Outcomes: GOOD is data; MEDIUM ERROR, HARDWARE ERROR, ABORTED COMMAND and
//! other sense are a media failure of that command (the engine trims and
//! scrapes); the host adapter's DID_TIME_OUT is a timeout (left for later);
//! DID_NO_CONNECT / DID_BAD_TARGET, ENODEV, ENXIO and NOT READY with MEDIUM
//! NOT PRESENT mean the device went away; ILLEGAL REQUEST stops the run (the
//! disk does not take READ (16), or a wrong sector size).
//!
//! Every command goes through the transport's SBC allow-list (READ (16),
//! `Effect::Read`): no other command can be sent this way.
//!
//! Provenance: original code; SBC-3 5.13 (READ (16)), SPC-4 4.5 (sense), the
//! Linux SCSI generic driver's documented SG_IO interface (host status codes
//! from `include/scsi/scsi.h`, used only as numbers).

use std::io;

use drivesalvage_image::{BlockSource, ReadError};
use drivesalvage_transport::allow_ext::read16;
use drivesalvage_transport::{Transport, TransportError};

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
    /// Commands sent, timeouts seen, unit attentions retried.
    pub commands: u64,
    pub timeouts: u64,
    pub retried_unit_attentions: u64,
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
        })
    }

    /// The per-command timeout.
    pub fn timeout_ms(&self) -> u32 {
        self.timeout_ms
    }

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
            TransportError::Sense {
                key: 2, asc: 0x3a, ..
            } => ReadError::Gone(io_e("medium not present".into())),
            TransportError::Sense { key: 5, asc, ascq } => ReadError::Fatal(io_e(format!(
                "the disk refused READ (16): ILLEGAL REQUEST {asc:02x}h/{ascq:02x}h"
            ))),
            e @ (TransportError::Sense { .. }
            | TransportError::Host { .. }
            | TransportError::ShortTransfer { .. }) => ReadError::Media {
                good,
                error: err(io::ErrorKind::Other, e.to_string()),
            },
            e => ReadError::Fatal(io_e(e.to_string())),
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
            let mut r = self.dev.scsi_read16(&cmd, part, self.timeout_ms);
            self.commands += 1;
            // A reset (after an earlier timeout) is reported once; the command
            // was not executed.
            if let Err(TransportError::Sense { key: 6, asc, .. }) = r {
                if asc != 0x28 && asc != 0x3a {
                    self.retried_unit_attentions += 1;
                    r = self.dev.scsi_read16(&cmd, part, self.timeout_ms);
                    self.commands += 1;
                }
            }
            match r {
                Ok(_) => done += n * ss,
                Err(e) => return Err(self.classify(e, done)),
            }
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
) -> io::Result<SgSource<drivesalvage_transport::linux::LinuxDevice>> {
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
    SgSource::new(dev, size, sector, timeout_ms, max)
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
}
