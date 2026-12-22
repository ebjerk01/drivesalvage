// SPDX-License-Identifier: GPL-3.0-or-later
//! The only module with `unsafe` code: the firewire-core character device
//! ioctls, read(2)/poll(2) of its events, and the mmap'ed isochronous buffer.
//!
//! Provenance: struct layouts, ioctl numbers and semantics transcribed from
//! the Linux UAPI header `linux/firewire-cdev.h` (kernel 7.0; `_IOC` encoding
//! from `asm-generic/ioctl.h`: dir << 30 | size << 16 | type << 8 | nr, type
//! '#'). Sizes and numbers are checked in the tests against values printed by
//! a C program compiled with that header on the build host (see
//! `layouts_match_the_kernel_header`).
//!
//! Everything here is crate-private and reached only from
//! [`crate::linux::LinuxBus`], whose callers go through
//! [`crate::unit::Camcorder`] (allow-list and policy) first.

#![allow(unsafe_code)]

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};

use libc::{c_ulong, c_void};

const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

const fn ioc(dir: u32, nr: u32, size: usize) -> c_ulong {
    (dir << 30 | (size as u32) << 16 | (b'#' as u32) << 8 | nr) as c_ulong
}

/// struct fw_cdev_get_info.
#[repr(C)]
#[derive(Debug, Default)]
pub struct GetInfo {
    pub version: u32,
    pub rom_length: u32,
    pub rom: u64,
    pub bus_reset: u64,
    pub bus_reset_closure: u64,
    pub card: u32,
}

/// struct fw_cdev_event_bus_reset.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct BusReset {
    pub closure: u64,
    pub type_: u32,
    pub node_id: u32,
    pub local_node_id: u32,
    pub bm_node_id: u32,
    pub irm_node_id: u32,
    pub root_node_id: u32,
    pub generation: u32,
}

/// struct fw_cdev_send_request.
#[repr(C)]
#[derive(Debug, Default)]
pub struct SendRequest {
    pub tcode: u32,
    pub length: u32,
    pub offset: u64,
    pub closure: u64,
    pub data: u64,
    pub generation: u32,
}

/// struct fw_cdev_send_response.
#[repr(C)]
#[derive(Debug, Default)]
pub struct SendResponse {
    pub rcode: u32,
    pub length: u32,
    pub data: u64,
    pub handle: u32,
}

/// struct fw_cdev_allocate.
#[repr(C)]
#[derive(Debug, Default)]
pub struct Allocate {
    pub offset: u64,
    pub closure: u64,
    pub length: u32,
    pub handle: u32,
    pub region_end: u64,
}

/// struct fw_cdev_deallocate.
#[repr(C)]
#[derive(Debug, Default)]
pub struct Deallocate {
    pub handle: u32,
}

/// struct fw_cdev_create_iso_context.
#[repr(C)]
#[derive(Debug, Default)]
pub struct CreateIsoContext {
    pub type_: u32,
    pub header_size: u32,
    pub channel: u32,
    pub speed: u32,
    pub closure: u64,
    pub handle: u32,
}

/// struct fw_cdev_queue_iso.
#[repr(C)]
#[derive(Debug, Default)]
pub struct QueueIso {
    pub packets: u64,
    pub data: u64,
    pub size: u32,
    pub handle: u32,
}

/// struct fw_cdev_start_iso.
#[repr(C)]
#[derive(Debug, Default)]
pub struct StartIso {
    pub cycle: i32,
    pub sync: u32,
    pub tags: u32,
    pub handle: u32,
}

/// struct fw_cdev_stop_iso.
#[repr(C)]
#[derive(Debug, Default)]
pub struct StopIso {
    pub handle: u32,
}

/// struct fw_cdev_allocate_iso_resource.
#[repr(C)]
#[derive(Debug, Default)]
pub struct AllocateIsoResource {
    pub closure: u64,
    pub channels: u64,
    pub bandwidth: u32,
    pub handle: u32,
}

pub const GET_INFO: c_ulong = ioc(IOC_READ | IOC_WRITE, 0x00, std::mem::size_of::<GetInfo>());
pub const SEND_REQUEST: c_ulong = ioc(IOC_WRITE, 0x01, std::mem::size_of::<SendRequest>());
pub const ALLOCATE: c_ulong = ioc(IOC_READ | IOC_WRITE, 0x02, std::mem::size_of::<Allocate>());
pub const SEND_RESPONSE: c_ulong = ioc(IOC_WRITE, 0x04, std::mem::size_of::<SendResponse>());
pub const CREATE_ISO_CONTEXT: c_ulong = ioc(
    IOC_READ | IOC_WRITE,
    0x08,
    std::mem::size_of::<CreateIsoContext>(),
);
pub const QUEUE_ISO: c_ulong = ioc(IOC_READ | IOC_WRITE, 0x09, std::mem::size_of::<QueueIso>());
pub const START_ISO: c_ulong = ioc(IOC_WRITE, 0x0a, std::mem::size_of::<StartIso>());
pub const STOP_ISO: c_ulong = ioc(IOC_WRITE, 0x0b, std::mem::size_of::<StopIso>());
pub const ALLOCATE_ISO_RESOURCE: c_ulong = ioc(
    IOC_READ | IOC_WRITE,
    0x0d,
    std::mem::size_of::<AllocateIsoResource>(),
);
pub const DEALLOCATE_ISO_RESOURCE: c_ulong =
    ioc(IOC_WRITE, 0x0e, std::mem::size_of::<Deallocate>());

/// Event types.
pub const EVENT_BUS_RESET: u32 = 0x00;
pub const EVENT_RESPONSE: u32 = 0x01;
pub const EVENT_ISO_INTERRUPT: u32 = 0x03;
pub const EVENT_ISO_RESOURCE_ALLOCATED: u32 = 0x04;
pub const EVENT_ISO_RESOURCE_DEALLOCATED: u32 = 0x05;
pub const EVENT_REQUEST2: u32 = 0x06;

/// The ABI version we implement: request2 and response (not request3/
/// response2), packet-per-buffer reception.
pub const ABI_VERSION: u32 = 5;

/// Marker for the structs above: plain old data the kernel reads and writes.
pub trait IoctlArg {}
impl IoctlArg for GetInfo {}
impl IoctlArg for SendRequest {}
impl IoctlArg for SendResponse {}
impl IoctlArg for Allocate {}
impl IoctlArg for Deallocate {}
impl IoctlArg for CreateIsoContext {}
impl IoctlArg for QueueIso {}
impl IoctlArg for StartIso {}
impl IoctlArg for StopIso {}
impl IoctlArg for AllocateIsoResource {}

/// ioctl(2) with a pointer to `arg`. Pointers inside `arg` must point to
/// memory that stays valid and large enough for the call; the callers in
/// `linux.rs` pass slices that outlive the call.
pub fn ioctl<T: IoctlArg>(fd: BorrowedFd<'_>, req: c_ulong, arg: &mut T) -> io::Result<i32> {
    // SAFETY: `arg` is a valid, exclusively borrowed #[repr(C)] struct of the
    // size encoded in `req`; embedded user pointers are provided by callers
    // from live buffers of the lengths they state (see each call site).
    let r = unsafe { libc::ioctl(fd.as_raw_fd(), req, arg as *mut T as *mut c_void) };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

/// read(2) one event into `buf`.
pub fn read_event(fd: BorrowedFd<'_>, buf: &mut [u8]) -> io::Result<usize> {
    // SAFETY: `buf` is a live, writable buffer of `buf.len()` bytes.
    let r = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr() as *mut c_void, buf.len()) };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r as usize)
    }
}

/// poll(2) for input; true if readable within `timeout_ms`.
pub fn poll_in(fd: BorrowedFd<'_>, timeout_ms: i32) -> io::Result<bool> {
    let mut p = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd for the duration of the call.
    let r = unsafe { libc::poll(&mut p, 1, timeout_ms) };
    if r < 0 {
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(e);
    }
    if p.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0
        && p.revents & libc::POLLIN == 0
    {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "the FireWire node went away",
        ));
    }
    Ok(r > 0 && p.revents & libc::POLLIN != 0)
}

/// A read-only shared mapping of a device's isochronous buffer.
pub struct Mmap {
    ptr: *mut c_void,
    len: usize,
}

impl Mmap {
    /// mmap(2) `len` bytes of `fd`, PROT_READ, MAP_SHARED.
    pub fn map(fd: BorrowedFd<'_>, len: usize) -> io::Result<Mmap> {
        // SAFETY: a fresh mapping chosen by the kernel; checked for MAP_FAILED.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Mmap { ptr, len })
    }

    /// Start address (for fw_cdev_queue_iso.data).
    pub fn addr(&self) -> u64 {
        self.ptr as u64
    }

    /// Copy `n` bytes at `off` (bounds-checked).
    pub fn copy(&self, off: usize, n: usize) -> Vec<u8> {
        if off >= self.len {
            return Vec::new();
        }
        let n = n.min(self.len - off);
        let mut v = vec![0u8; n];
        // SAFETY: off + n <= len, inside the live mapping; the kernel writes
        // only to slots not queued to it, which the caller reads after the
        // completion event and before re-queueing them.
        unsafe {
            std::ptr::copy_nonoverlapping((self.ptr as *const u8).add(off), v.as_mut_ptr(), n);
        }
        v
    }
}

impl Drop for Mmap {
    fn drop(&mut self) {
        // SAFETY: unmapping exactly the mapping created in `map`.
        unsafe {
            libc::munmap(self.ptr, self.len);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Values printed on Linux 7.0, x86_64 by a C program including
    /// <linux/firewire-cdev.h>: sizeof of each struct and each ioctl number.
    #[test]
    fn layouts_match_the_kernel_header() {
        use std::mem::size_of;
        assert_eq!(size_of::<GetInfo>(), 40);
        assert_eq!(size_of::<BusReset>(), 40);
        assert_eq!(size_of::<SendRequest>(), 40);
        assert_eq!(size_of::<SendResponse>(), 24);
        assert_eq!(size_of::<Allocate>(), 32);
        assert_eq!(size_of::<CreateIsoContext>(), 32);
        assert_eq!(size_of::<QueueIso>(), 24);
        assert_eq!(size_of::<StartIso>(), 16);
        assert_eq!(size_of::<AllocateIsoResource>(), 24);
        assert_eq!(GET_INFO, 0xc028_2300);
        assert_eq!(SEND_REQUEST, 0x4028_2301);
        assert_eq!(ALLOCATE, 0xc020_2302);
        assert_eq!(SEND_RESPONSE, 0x4018_2304);
        assert_eq!(CREATE_ISO_CONTEXT, 0xc020_2308);
        assert_eq!(QUEUE_ISO, 0xc018_2309);
        assert_eq!(START_ISO, 0x4010_230a);
        assert_eq!(STOP_ISO, 0x4004_230b);
        assert_eq!(ALLOCATE_ISO_RESOURCE, 0xc018_230d);
        assert_eq!(DEALLOCATE_ISO_RESOURCE, 0x4004_230e);
    }
}
