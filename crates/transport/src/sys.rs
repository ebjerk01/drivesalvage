// SPDX-License-Identifier: GPL-3.0-or-later
//! The only module with `unsafe` code: the SG_IO and NVMe admin passthrough ioctls.
//!
//! Provenance: struct layouts transcribed from the Linux UAPI headers
//! `/usr/include/scsi/sg.h` (struct sg_io_hdr, SG_IO = 2285h, SG_DXFER_FROM_DEV = -3,
//! SG_DXFER_TO_DEV = -2)
//! and `/usr/include/linux/nvme_ioctl.h` (struct nvme_passthru_cmd,
//! NVME_IOCTL_ID = _IO('N', 0x40), NVME_IOCTL_ADMIN_CMD = _IOWR('N', 0x41, struct
//! nvme_passthru_cmd)), and the asm-generic `_IOC` encoding from `asm-generic/ioctl.h`.
//!
//! These functions are crate-private. They are reachable only from
//! [`crate::linux::LinuxDevice`]'s raw send methods, which run only after the
//! allow-list and policy check (see [`crate::Transport`]).
//!
//! Both ioctls work on a file descriptor opened `O_RDONLY`: the kernel lets callers
//! with CAP_SYS_RAWIO (SG_IO) or CAP_SYS_ADMIN (NVMe passthrough) issue them without
//! write access. Nothing here needs `O_RDWR`. For MMC read commands on an optical
//! drive, read access to the node is enough even without those capabilities: the
//! kernel's SG_IO command filter lets read-only openers send the standard MMC read
//! and inquiry commands (observed on Linux 7.0 with `/dev/sr0` and `/dev/sg1` as a
//! member of the `cdrom` group).
//!
//! Also here: `BLKSECTGET` (`linux/fs.h`, `_IO(0x12, 103)`, the request size limit
//! of a block device in 512-byte sectors, written as an unsigned short),
//! `SG_GET_RESERVED_SIZE` (`scsi/sg.h`, 2272h, the sg driver's reserved buffer in
//! bytes) and a SIGINT handler that only sets a flag (`sigaction(2)`).

#![allow(unsafe_code)]

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};

use libc::{c_int, c_uint, c_ushort, c_void};

use crate::nvme::NvmeAdminCommand;

/// struct sg_io_hdr from `scsi/sg.h`. Some fields are only read by the kernel.
#[allow(dead_code)]
#[repr(C)]
struct SgIoHdr {
    interface_id: c_int,
    dxfer_direction: c_int,
    cmd_len: u8,
    mx_sb_len: u8,
    iovec_count: c_ushort,
    dxfer_len: c_uint,
    dxferp: *mut c_void,
    cmdp: *const u8,
    sbp: *mut u8,
    timeout: c_uint,
    flags: c_uint,
    pack_id: c_int,
    usr_ptr: *mut c_void,
    status: u8,
    masked_status: u8,
    msg_status: u8,
    sb_len_wr: u8,
    host_status: c_ushort,
    driver_status: c_ushort,
    resid: c_int,
    duration: c_uint,
    info: c_uint,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<SgIoHdr>() == 88);
#[cfg(target_pointer_width = "32")]
const _: () = assert!(std::mem::size_of::<SgIoHdr>() == 64);

const SG_IO: u32 = 0x2285;
const SG_DXFER_NONE: c_int = -1;
const SG_DXFER_TO_DEV: c_int = -2;
const SG_DXFER_FROM_DEV: c_int = -3;
const SG_GET_RESERVED_SIZE: u32 = 0x2272;
/// `_IO(0x12, 103)`: no direction and no size bits, so the same on every
/// architecture.
const BLKSECTGET: u32 = 0x1267;

/// struct nvme_passthru_cmd (alias nvme_admin_cmd) from `linux/nvme_ioctl.h`. Most
/// fields are only read by the kernel.
#[allow(dead_code)]
#[repr(C)]
struct NvmePassthruCmd {
    opcode: u8,
    flags: u8,
    rsvd1: u16,
    nsid: u32,
    cdw2: u32,
    cdw3: u32,
    metadata: u64,
    addr: u64,
    metadata_len: u32,
    data_len: u32,
    cdw10: u32,
    cdw11: u32,
    cdw12: u32,
    cdw13: u32,
    cdw14: u32,
    cdw15: u32,
    timeout_ms: u32,
    result: u32,
}

const _: () = assert!(std::mem::size_of::<NvmePassthruCmd>() == 72);

/// asm-generic `_IOC(dir, type, nr, size)`. Architectures with a different
/// encoding (mips, powerpc, sparc) are rejected at run time below.
const fn ioc(dir: u32, ty: u8, nr: u8, size: usize) -> u32 {
    (dir << 30) | ((size as u32) << 16) | ((ty as u32) << 8) | nr as u32
}
const IOC_NONE: u32 = 0;
const IOC_READ_WRITE: u32 = 3;
const NVME_IOCTL_ID: u32 = ioc(IOC_NONE, b'N', 0x40, 0);
const NVME_IOCTL_ADMIN_CMD: u32 = ioc(
    IOC_READ_WRITE,
    b'N',
    0x41,
    std::mem::size_of::<NvmePassthruCmd>(),
);
const _: () = assert!(NVME_IOCTL_ADMIN_CMD == 0xc048_4e41);
const _: () = assert!(NVME_IOCTL_ID == 0x4e40);

const GENERIC_IOC: bool = !cfg!(any(
    target_arch = "mips",
    target_arch = "mips32r6",
    target_arch = "mips64",
    target_arch = "mips64r6",
    target_arch = "powerpc",
    target_arch = "powerpc64",
    target_arch = "sparc",
    target_arch = "sparc64"
));

fn len_u32(len: usize) -> io::Result<u32> {
    u32::try_from(len).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "buffer too large"))
}

/// SG_IO output fields.
pub(crate) struct SgOut {
    pub status: u8,
    pub host_status: u16,
    pub driver_status: u16,
    pub resid: i32,
    pub sb_len_wr: u8,
}

/// Issue one SG_IO with a 16-byte CDB, data transferred from the device into
/// `data`. The call is synchronous, also on descriptors opened with O_NONBLOCK.
pub(crate) fn sg_io_from_dev(
    fd: BorrowedFd<'_>,
    cdb: &[u8; 16],
    data: &mut [u8],
    sense: &mut [u8; 32],
    timeout_ms: u32,
) -> io::Result<SgOut> {
    sg_io(fd, cdb, data, sense, timeout_ms)
}

/// Issue one SG_IO with a CDB of 1 to 16 bytes. Data, if `data` is not empty,
/// is transferred from the device; an empty `data` sends a no-data command.
/// `sense` receives up to 255 bytes of sense data.
pub(crate) fn sg_io(
    fd: BorrowedFd<'_>,
    cdb: &[u8],
    data: &mut [u8],
    sense: &mut [u8],
    timeout_ms: u32,
) -> io::Result<SgOut> {
    if cdb.is_empty() || cdb.len() > 16 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "CDB must be 1 to 16 bytes",
        ));
    }
    let mx_sb_len = u8::try_from(sense.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "sense buffer too large"))?;
    let (direction, dxferp) = if data.is_empty() {
        (SG_DXFER_NONE, ptr::null_mut())
    } else {
        (SG_DXFER_FROM_DEV, data.as_mut_ptr().cast())
    };
    let mut hdr = SgIoHdr {
        interface_id: c_int::from(b'S'),
        dxfer_direction: direction,
        cmd_len: cdb.len() as u8,
        mx_sb_len,
        iovec_count: 0,
        dxfer_len: len_u32(data.len())?,
        dxferp,
        cmdp: cdb.as_ptr(),
        sbp: sense.as_mut_ptr(),
        timeout: timeout_ms,
        flags: 0,
        pack_id: 0,
        usr_ptr: ptr::null_mut(),
        status: 0,
        masked_status: 0,
        msg_status: 0,
        sb_len_wr: 0,
        host_status: 0,
        driver_status: 0,
        resid: 0,
        duration: 0,
        info: 0,
    };
    // SAFETY: `hdr` is a correctly laid out sg_io_hdr (size asserted above). Its
    // pointers refer to live buffers borrowed for the whole call: the kernel reads
    // `cmd_len` (= cdb.len(), checked to be 1..=16) bytes from `cdb`, writes at
    // most `dxfer_len` (= data.len(); 0 with a null pointer and SG_DXFER_NONE)
    // bytes into `data` and at most `mx_sb_len` (= sense.len()) bytes into
    // `sense`. SG_IO is synchronous, so nothing is retained after the ioctl
    // returns.
    let rc = unsafe { libc::ioctl(fd.as_raw_fd(), SG_IO as _, ptr::addr_of_mut!(hdr)) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(SgOut {
        status: hdr.status,
        host_status: hdr.host_status,
        driver_status: hdr.driver_status,
        resid: hdr.resid,
        sb_len_wr: hdr.sb_len_wr,
    })
}

/// NVMe admin passthrough. Returns the ioctl's non-negative return value (0 or an
/// NVMe status field) and completion dword 0.
pub(crate) fn nvme_admin_from_dev(
    fd: BorrowedFd<'_>,
    cmd: &NvmeAdminCommand,
    data: &mut [u8],
    timeout_ms: u32,
) -> io::Result<(i32, u32)> {
    if !GENERIC_IOC {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "NVMe ioctl encoding for this architecture is not implemented",
        ));
    }
    let mut pc = NvmePassthruCmd {
        opcode: cmd.opcode,
        flags: 0,
        rsvd1: 0,
        nsid: cmd.nsid,
        cdw2: 0,
        cdw3: 0,
        metadata: 0,
        addr: data.as_mut_ptr() as u64,
        metadata_len: 0,
        data_len: len_u32(data.len())?,
        cdw10: cmd.cdw10,
        cdw11: cmd.cdw11,
        cdw12: cmd.cdw12,
        cdw13: cmd.cdw13,
        cdw14: cmd.cdw14,
        cdw15: cmd.cdw15,
        timeout_ms,
        result: 0,
    };
    // SAFETY: `pc` is a correctly laid out nvme_passthru_cmd (size asserted above).
    // `addr`/`data_len` describe the live, exclusively borrowed `data` buffer; the
    // kernel transfers at most `data_len` bytes into it, and no metadata buffer is
    // given. The ioctl is synchronous.
    let rc = unsafe {
        libc::ioctl(
            fd.as_raw_fd(),
            NVME_IOCTL_ADMIN_CMD as _,
            ptr::addr_of_mut!(pc),
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((rc, pc.result))
}

/// Issue one SG_IO with a CDB of 1 to 16 bytes and `data` transferred to the
/// device (a parameter list); an empty `data` sends a no-data command. Used
/// only for the opt-in drive-state commands, after the allow-list has
/// validated the CDB and every byte of `data`.
pub(crate) fn sg_io_to_dev(
    fd: BorrowedFd<'_>,
    cdb: &[u8],
    data: &[u8],
    sense: &mut [u8],
    timeout_ms: u32,
) -> io::Result<SgOut> {
    if cdb.is_empty() || cdb.len() > 16 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "CDB must be 1 to 16 bytes",
        ));
    }
    let mx_sb_len = u8::try_from(sense.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "sense buffer too large"))?;
    let (direction, dxferp) = if data.is_empty() {
        (SG_DXFER_NONE, ptr::null_mut())
    } else {
        // The kernel only reads a SG_DXFER_TO_DEV buffer; the field is declared
        // mutable because the same struct serves both directions.
        (SG_DXFER_TO_DEV, data.as_ptr().cast_mut().cast())
    };
    let mut hdr = SgIoHdr {
        interface_id: c_int::from(b'S'),
        dxfer_direction: direction,
        cmd_len: cdb.len() as u8,
        mx_sb_len,
        iovec_count: 0,
        dxfer_len: len_u32(data.len())?,
        dxferp,
        cmdp: cdb.as_ptr(),
        sbp: sense.as_mut_ptr(),
        timeout: timeout_ms,
        flags: 0,
        pack_id: 0,
        usr_ptr: ptr::null_mut(),
        status: 0,
        masked_status: 0,
        msg_status: 0,
        sb_len_wr: 0,
        host_status: 0,
        driver_status: 0,
        resid: 0,
        duration: 0,
        info: 0,
    };
    // SAFETY: `hdr` is a correctly laid out sg_io_hdr (size asserted above). Its
    // pointers refer to live buffers borrowed for the whole call: the kernel reads
    // `cmd_len` (= cdb.len(), checked to be 1..=16) bytes from `cdb`, reads at
    // most `dxfer_len` (= data.len(); 0 with a null pointer and SG_DXFER_NONE)
    // bytes from `data` (SG_DXFER_TO_DEV: never written) and writes at most
    // `mx_sb_len` (= sense.len()) bytes into `sense`. SG_IO is synchronous, so
    // nothing is retained after the ioctl returns.
    let rc = unsafe { libc::ioctl(fd.as_raw_fd(), SG_IO as _, ptr::addr_of_mut!(hdr)) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(SgOut {
        status: hdr.status,
        host_status: hdr.host_status,
        driver_status: hdr.driver_status,
        resid: hdr.resid,
        sb_len_wr: hdr.sb_len_wr,
    })
}

/// The request size limit of a block device, in 512-byte sectors (BLKSECTGET).
/// Answered by the kernel; nothing is sent to the device.
pub(crate) fn blk_max_sectors(fd: BorrowedFd<'_>) -> io::Result<u16> {
    let mut v: c_ushort = 0;
    // SAFETY: BLKSECTGET writes one unsigned short through the pointer, which
    // refers to a live local of that type.
    let rc = unsafe { libc::ioctl(fd.as_raw_fd(), BLKSECTGET as _, ptr::addr_of_mut!(v)) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(v)
}

/// `CDROMEJECT` from `linux/cdrom.h`.
const CDROMEJECT: c_uint = 0x5309;

/// Ask the kernel's cdrom driver to open the tray (CDROMEJECT). No SCSI command
/// is built here; the driver refuses (EBUSY) while the disc is mounted or the
/// device is opened exclusively elsewhere.
pub(crate) fn cdrom_eject(fd: BorrowedFd<'_>) -> io::Result<()> {
    // SAFETY: CDROMEJECT takes no argument and touches no user memory.
    let rc = unsafe { libc::ioctl(fd.as_raw_fd(), CDROMEJECT as _) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// `CDROMCLOSETRAY` from `linux/cdrom.h`.
const CDROMCLOSETRAY: c_uint = 0x5319;

/// Ask the kernel's cdrom driver to close the tray (CDROMCLOSETRAY). No SCSI
/// command is built here.
pub(crate) fn cdrom_close_tray(fd: BorrowedFd<'_>) -> io::Result<()> {
    // SAFETY: CDROMCLOSETRAY takes no argument and touches no user memory.
    let rc = unsafe { libc::ioctl(fd.as_raw_fd(), CDROMCLOSETRAY as _) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The sg driver's reserved buffer size in bytes (SG_GET_RESERVED_SIZE).
/// Answered by the kernel; nothing is sent to the device.
pub(crate) fn sg_reserved_size(fd: BorrowedFd<'_>) -> io::Result<i32> {
    let mut v: c_int = 0;
    // SAFETY: SG_GET_RESERVED_SIZE writes one int through the pointer, which
    // refers to a live local of that type.
    let rc = unsafe {
        libc::ioctl(
            fd.as_raw_fd(),
            SG_GET_RESERVED_SIZE as _,
            ptr::addr_of_mut!(v),
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(v)
}

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sigint(_sig: c_int) {
    // Only an atomic store: async-signal-safe.
    INTERRUPTED.store(true, Ordering::SeqCst);
}

/// Installs a SIGINT handler that only sets a flag ([`interrupted`]). SA_RESETHAND
/// restores the default action, so a second Ctrl-C terminates at once; SA_RESTART
/// restarts interrupted system calls.
pub(crate) fn catch_sigint() -> io::Result<()> {
    // SAFETY: a zeroed sigaction is a valid starting value (empty mask, no flags).
    let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
    sa.sa_sigaction = on_sigint as extern "C" fn(c_int) as usize;
    sa.sa_flags = libc::SA_RESETHAND | libc::SA_RESTART;
    // SAFETY: `sa.sa_mask` is a live sigset_t owned by `sa`.
    unsafe { libc::sigemptyset(ptr::addr_of_mut!(sa.sa_mask)) };
    // SAFETY: `sa` is fully initialised; the handler only touches an atomic; a
    // null old-action pointer is allowed.
    let rc = unsafe { libc::sigaction(libc::SIGINT, ptr::addr_of!(sa), ptr::null_mut()) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Whether SIGINT arrived since [`catch_sigint`].
pub(crate) fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}

/// The namespace ID behind an NVMe namespace block device. This is answered by the
/// kernel; no command is sent to the controller.
pub(crate) fn nvme_namespace_id(fd: BorrowedFd<'_>) -> io::Result<u32> {
    if !GENERIC_IOC {
        return Err(io::Error::from(io::ErrorKind::Unsupported));
    }
    // SAFETY: NVME_IOCTL_ID takes no argument and only returns an integer.
    let rc = unsafe { libc::ioctl(fd.as_raw_fd(), NVME_IOCTL_ID as _) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    u32::try_from(rc).map_err(|_| io::Error::from(io::ErrorKind::InvalidData))
}
