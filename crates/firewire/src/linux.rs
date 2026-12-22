// SPDX-License-Identifier: GPL-3.0-or-later
//! [`Bus`] over the Linux firewire-core character devices (`/dev/fw*`).
//!
//! - One file per node (opened read-write: the cdev ABI needs it for ioctls;
//!   udev gives AV/C units to the `video` group or the seat user). FCP
//!   responses arrive as REQUEST2 events at the FCP response register, which
//!   firewire-core lets several clients share; each event is released with
//!   SEND_RESPONSE as the header requires (the kernel has already answered).
//! - Isochronous reception uses a second file on the camera's node: one
//!   receive context (header size 8: the iso packet header and the cycle
//!   time stamp), a ring of fixed-size payload slots in the mmap'ed buffer,
//!   an interrupt every 16 packets, and slots re-queued as they are consumed.
//! - Channels and bandwidth are reserved with ALLOCATE_ISO_RESOURCE, which the
//!   kernel re-allocates after bus resets and frees when the file closes.
//!
//! Payloads are big-endian byte streams as on the bus (quadlet read and lock
//! data included). Provenance: `linux/firewire-cdev.h` and
//! `linux/firewire-constants.h` (see [`crate::sys`]); sysfs attributes from
//! the kernel's `Documentation/ABI/stable/sysfs-bus-firewire`. Not yet run
//! against real hardware.

use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::bus::{
    Bus, BusError, IsoEvent, IsoPacket, NodeInfo, FCP_COMMAND, FCP_RESPONSE, FCP_SIZE,
};
use crate::rom;
use crate::sys::{self, Mmap};

const TCODE_WRITE_BLOCK: u32 = 0x1;
const TCODE_READ_QUADLET: u32 = 0x4;
const TCODE_LOCK_COMPARE_SWAP: u32 = 0x12;
const RCODE_COMPLETE: u32 = 0;

const ISO_SLOTS: usize = 512;
const ISO_IRQ_EVERY: usize = 16;
const ISO_HEADER: usize = 8;

fn ne32(b: &[u8], off: usize) -> u32 {
    b.get(off..off + 4)
        .map_or(0, |x| u32::from_ne_bytes([x[0], x[1], x[2], x[3]]))
}

fn ne64(b: &[u8], off: usize) -> u64 {
    b.get(off..off + 8).map_or(0, |x| {
        u64::from_ne_bytes([x[0], x[1], x[2], x[3], x[4], x[5], x[6], x[7]])
    })
}

fn io(e: io::Error) -> BusError {
    match e.raw_os_error() {
        Some(libc::ENODEV) => BusError::NoDevice("the FireWire node went away".into()),
        Some(libc::ESTALE) | Some(libc::EAGAIN) => BusError::BusReset,
        _ => BusError::Io(e.to_string()),
    }
}

/// One node's file and state.
struct Dev {
    file: File,
    card: u32,
    generation: u32,
    node_id: u32,
    local_node_id: u32,
    rom: Vec<u8>,
    fcp_handle: Option<u32>,
    fcp: VecDeque<Vec<u8>>,
    closure: u64,
    reset_seen: bool,
}

enum Event {
    BusReset {
        node_id: u32,
        local: u32,
        generation: u32,
    },
    Response {
        closure: u64,
        rcode: u32,
        data: Vec<u8>,
    },
    Request2 {
        offset: u64,
        source: u32,
        handle: u32,
        data: Vec<u8>,
    },
    IsoInterrupt {
        header: Vec<u8>,
    },
    IsoResource {
        closure: u64,
        allocated: bool,
        handle: u32,
        channel: i32,
        bandwidth: i32,
    },
    Other,
}

fn parse_event(b: &[u8]) -> Event {
    let ty = ne32(b, 8);
    match ty {
        sys::EVENT_BUS_RESET => Event::BusReset {
            node_id: ne32(b, 12),
            local: ne32(b, 16),
            generation: ne32(b, 32),
        },
        sys::EVENT_RESPONSE => {
            let len = ne32(b, 16) as usize;
            Event::Response {
                closure: ne64(b, 0),
                rcode: ne32(b, 12),
                data: b.get(20..20 + len).map(<[u8]>::to_vec).unwrap_or_default(),
            }
        }
        sys::EVENT_REQUEST2 => {
            let len = ne32(b, 44) as usize;
            Event::Request2 {
                offset: ne64(b, 16),
                source: ne32(b, 24),
                handle: ne32(b, 40),
                data: b.get(48..48 + len).map(<[u8]>::to_vec).unwrap_or_default(),
            }
        }
        sys::EVENT_ISO_INTERRUPT => {
            let len = ne32(b, 16) as usize;
            Event::IsoInterrupt {
                header: b.get(20..20 + len).map(<[u8]>::to_vec).unwrap_or_default(),
            }
        }
        sys::EVENT_ISO_RESOURCE_ALLOCATED | sys::EVENT_ISO_RESOURCE_DEALLOCATED => {
            Event::IsoResource {
                closure: ne64(b, 0),
                allocated: ty == sys::EVENT_ISO_RESOURCE_ALLOCATED,
                handle: ne32(b, 12),
                channel: ne32(b, 16) as i32,
                bandwidth: ne32(b, 20) as i32,
            }
        }
        _ => Event::Other,
    }
}

impl Dev {
    fn open(path: &Path) -> io::Result<Dev> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let mut rom = vec![0u8; 1024];
        let mut reset = sys::BusReset::default();
        let mut gi = sys::GetInfo {
            version: sys::ABI_VERSION,
            rom_length: rom.len() as u32,
            rom: rom.as_mut_ptr() as u64,
            bus_reset: &mut reset as *mut sys::BusReset as u64,
            bus_reset_closure: 0,
            card: 0,
        };
        // `rom` (rom_length bytes) and `reset` outlive the call.
        sys::ioctl(file.as_fd(), sys::GET_INFO, &mut gi)?;
        rom.truncate((gi.rom_length as usize).min(1024));
        // The kernel copies the ROM in host quadlet order; put it in bus
        // (big-endian) order.
        for q in rom.as_chunks_mut::<4>().0 {
            let v = u32::from_ne_bytes([q[0], q[1], q[2], q[3]]);
            q.copy_from_slice(&v.to_be_bytes());
        }
        Ok(Dev {
            file,
            card: gi.card,
            generation: reset.generation,
            node_id: reset.node_id,
            local_node_id: reset.local_node_id,
            rom,
            fcp_handle: None,
            fcp: VecDeque::new(),
            closure: 1,
            reset_seen: false,
        })
    }

    fn handle(&mut self, ev: Event) -> Option<Event> {
        match ev {
            Event::BusReset {
                node_id,
                local,
                generation,
            } => {
                self.node_id = node_id;
                self.local_node_id = local;
                self.generation = generation;
                self.reset_seen = true;
                None
            }
            Event::Request2 {
                offset,
                source,
                handle,
                data,
            } => {
                // Release the kernel-side request (already answered for FCP).
                let mut r = sys::SendResponse {
                    rcode: RCODE_COMPLETE,
                    length: 0,
                    data: 0,
                    handle,
                };
                let _ = sys::ioctl(self.file.as_fd(), sys::SEND_RESPONSE, &mut r);
                if (FCP_RESPONSE..FCP_RESPONSE + FCP_SIZE).contains(&offset)
                    && source & 0x3F == self.node_id & 0x3F
                {
                    self.fcp.push_back(data);
                }
                None
            }
            other => Some(other),
        }
    }

    /// Read events until `want` matches one or the deadline passes.
    fn wait<T>(
        &mut self,
        deadline: Instant,
        mut want: impl FnMut(&mut Dev, Event) -> Option<T>,
    ) -> Result<Option<T>, BusError> {
        let mut buf = vec![0u8; 4096];
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if !sys::poll_in(
                self.file.as_fd(),
                left.as_millis().min(i32::MAX as u128) as i32,
            )
            .map_err(io)?
            {
                if Instant::now() >= deadline {
                    return Ok(None);
                }
                continue;
            }
            let n = sys::read_event(self.file.as_fd(), &mut buf).map_err(io)?;
            let ev = parse_event(&buf[..n]);
            if let Some(ev) = self.handle(ev) {
                if let Some(t) = want(self, ev) {
                    return Ok(Some(t));
                }
            }
        }
    }

    fn request(
        &mut self,
        tcode: u32,
        offset: u64,
        data: &mut [u8],
        len: u32,
        timeout: Duration,
    ) -> Result<Vec<u8>, BusError> {
        self.closure += 1;
        let closure = self.closure;
        let mut r = sys::SendRequest {
            tcode,
            length: len,
            offset,
            closure,
            data: data.as_mut_ptr() as u64,
            generation: self.generation,
        };
        // `data` holds at least `len` bytes and outlives the call.
        debug_assert!(data.len() >= len as usize);
        sys::ioctl(self.file.as_fd(), sys::SEND_REQUEST, &mut r).map_err(io)?;
        let deadline = Instant::now() + timeout;
        let got = self.wait(deadline, |_, ev| match ev {
            Event::Response {
                closure: c,
                rcode,
                data,
            } if c == closure => Some((rcode, data)),
            _ => None,
        })?;
        match got {
            Some((RCODE_COMPLETE, d)) => Ok(d),
            Some((0x13, _)) => Err(BusError::BusReset),
            Some((rc, _)) => Err(BusError::Rcode(rc)),
            None => Err(BusError::Timeout("FireWire transaction")),
        }
    }

    fn ensure_fcp(&mut self) -> Result<(), BusError> {
        if self.fcp_handle.is_some() {
            return Ok(());
        }
        let mut a = sys::Allocate {
            offset: FCP_RESPONSE,
            closure: 0,
            length: FCP_SIZE as u32,
            handle: 0,
            region_end: FCP_RESPONSE + FCP_SIZE,
        };
        sys::ioctl(self.file.as_fd(), sys::ALLOCATE, &mut a).map_err(io)?;
        self.fcp_handle = Some(a.handle);
        Ok(())
    }
}

struct Iso {
    file: File,
    map: Mmap,
    handle: u32,
    slot: usize,
    /// Next slot the kernel fills.
    head: usize,
    channel: u8,
    generation_seen: u32,
}

impl Iso {
    fn queue(&mut self, first: usize, count: usize) -> Result<(), BusError> {
        let mut start = first;
        let mut left = count;
        while left > 0 {
            let n = left.min(ISO_SLOTS - start);
            let controls: Vec<u32> = (0..n)
                .map(|i| {
                    let irq = if (start + i + 1).is_multiple_of(ISO_IRQ_EVERY) {
                        1 << 16
                    } else {
                        0
                    };
                    (self.slot as u32) | irq | (ISO_HEADER as u32) << 24
                })
                .collect();
            let mut q = sys::QueueIso {
                packets: controls.as_ptr() as u64,
                data: self.map.addr() + (start * self.slot) as u64,
                size: (controls.len() * 4) as u32,
                handle: self.handle,
            };
            // `controls` outlives the call; the data range is inside the mapping.
            sys::ioctl(self.file.as_fd(), sys::QUEUE_ISO, &mut q).map_err(io)?;
            start = (start + n) % ISO_SLOTS;
            left -= n;
        }
        Ok(())
    }
}

/// The firewire-core backend.
pub struct LinuxBus {
    start: Instant,
    devs: HashMap<String, Dev>,
    iso: Option<Iso>,
    allocations: HashMap<u8, u32>,
}

/// What the scan found at one `/dev/fw*` node (for `dv list`, including
/// nodes we may not open).
#[derive(Debug, Clone, Serialize)]
pub struct NodeScan {
    pub path: String,
    pub owner_uid: u32,
    pub group: String,
    pub mode: String,
    /// From sysfs: vendor and model name, unit specifiers.
    pub sysfs_vendor: Option<String>,
    pub sysfs_model: Option<String>,
    pub sysfs_units: Option<String>,
    pub is_local: Option<bool>,
    /// Why it cannot be opened (permission), if so.
    pub open_error: Option<String>,
}

impl NodeScan {
    /// Whether sysfs says this is an AV/C unit (specifier 00a02d, version
    /// 01xxxx).
    pub fn looks_avc(&self) -> bool {
        self.sysfs_units
            .as_deref()
            .is_some_and(|u| u.to_ascii_lowercase().contains("0x00a02d:0x01"))
    }
}

fn group_name(gid: u32) -> String {
    std::fs::read_to_string("/etc/group")
        .ok()
        .and_then(|g| {
            g.lines().find_map(|l| {
                let f: Vec<&str> = l.split(':').collect();
                (f.len() > 2 && f[2] == gid.to_string()).then(|| f[0].to_string())
            })
        })
        .unwrap_or_else(|| gid.to_string())
}

fn fw_nodes() -> Vec<String> {
    let mut v: Vec<(u32, String)> = std::fs::read_dir("/dev")
        .map(|d| {
            d.filter_map(Result::ok)
                .filter_map(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    let num = n.strip_prefix("fw")?.parse::<u32>().ok()?;
                    Some((num, format!("/dev/{n}")))
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v.into_iter().map(|x| x.1).collect()
}

/// Every `/dev/fw*` node with ownership, sysfs identity and whether we can
/// open it. Opens each node read-write only to test access, sending nothing.
pub fn scan() -> Vec<NodeScan> {
    fw_nodes()
        .into_iter()
        .map(|path| {
            let name = path.trim_start_matches("/dev/").to_string();
            let sys = |a: &str| {
                std::fs::read_to_string(format!("/sys/bus/firewire/devices/{name}/{a}"))
                    .ok()
                    .map(|s| s.trim().to_string())
            };
            let md = std::fs::metadata(&path).ok();
            let open_error = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .err()
                .map(|e| e.to_string());
            NodeScan {
                owner_uid: md.as_ref().map_or(0, |m| m.uid()),
                group: md
                    .as_ref()
                    .map_or_else(String::new, |m| group_name(m.gid())),
                mode: md
                    .as_ref()
                    .map_or_else(String::new, |m| format!("{:o}", m.mode() & 0o777)),
                sysfs_vendor: sys("vendor_name"),
                sysfs_model: sys("model_name"),
                sysfs_units: sys("units"),
                is_local: sys("is_local").map(|s| s == "1"),
                open_error,
                path,
            }
        })
        .collect()
}

impl LinuxBus {
    /// Open every `/dev/fw*` node we may open. Nothing is sent.
    pub fn open() -> LinuxBus {
        let mut devs = HashMap::new();
        for p in fw_nodes() {
            if let Ok(d) = Dev::open(Path::new(&p)) {
                devs.insert(p, d);
            }
        }
        LinuxBus {
            start: Instant::now(),
            devs,
            iso: None,
            allocations: HashMap::new(),
        }
    }

    fn dev(&mut self, node: &str) -> Result<&mut Dev, BusError> {
        self.devs
            .get_mut(node)
            .ok_or_else(|| BusError::NoDevice(node.into()))
    }
}

impl Bus for LinuxBus {
    fn nodes(&mut self) -> Result<Vec<NodeInfo>, BusError> {
        let mut v: Vec<NodeInfo> = self
            .devs
            .iter()
            .map(|(p, d)| NodeInfo {
                path: p.clone(),
                node_id: d.node_id as u16,
                local: d.node_id == d.local_node_id,
                generation: d.generation,
                card: d.card,
                rom: d.rom.clone(),
            })
            .collect();
        v.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(v)
    }

    fn read_quadlet(&mut self, node: &str, addr: u64) -> Result<u32, BusError> {
        let d = self.dev(node)?;
        let mut buf = [0u8; 4];
        let r = d.request(
            TCODE_READ_QUADLET,
            addr,
            &mut buf,
            4,
            Duration::from_millis(500),
        )?;
        let b: [u8; 4] = r
            .get(..4)
            .and_then(|x| x.try_into().ok())
            .ok_or(BusError::Protocol("short quadlet read response".into()))?;
        Ok(u32::from_be_bytes(b))
    }

    fn lock_compare_swap(
        &mut self,
        node: &str,
        addr: u64,
        expect: u32,
        new: u32,
    ) -> Result<u32, BusError> {
        let d = self.dev(node)?;
        let mut buf = [0u8; 8];
        buf[..4].copy_from_slice(&expect.to_be_bytes());
        buf[4..].copy_from_slice(&new.to_be_bytes());
        let r = d.request(
            TCODE_LOCK_COMPARE_SWAP,
            addr,
            &mut buf,
            8,
            Duration::from_millis(500),
        )?;
        let b: [u8; 4] = r
            .get(..4)
            .and_then(|x| x.try_into().ok())
            .ok_or(BusError::Protocol("short lock response".into()))?;
        Ok(u32::from_be_bytes(b))
    }

    fn fcp_transact(
        &mut self,
        node: &str,
        frame: &[u8],
        timeout: Duration,
    ) -> Result<Vec<u8>, BusError> {
        let d = self.dev(node)?;
        d.ensure_fcp()?;
        d.fcp.clear();
        let mut buf = frame.to_vec();
        let len = buf.len() as u32;
        d.request(TCODE_WRITE_BLOCK, FCP_COMMAND, &mut buf, len, timeout)?;
        self.fcp_wait(node, timeout)
    }

    fn fcp_wait(&mut self, node: &str, timeout: Duration) -> Result<Vec<u8>, BusError> {
        let d = self.dev(node)?;
        if let Some(f) = d.fcp.pop_front() {
            return Ok(f);
        }
        let deadline = Instant::now() + timeout;
        loop {
            d.wait(deadline, |_, _| None::<()>).ok();
            if let Some(f) = d.fcp.pop_front() {
                return Ok(f);
            }
            if Instant::now() >= deadline {
                return Err(BusError::Timeout("AV/C response"));
            }
        }
    }

    fn allocate_iso(&mut self, node: &str, channels: u64, bandwidth: u32) -> Result<u8, BusError> {
        let d = self.dev(node)?;
        d.closure += 1;
        let closure = d.closure;
        let mut a = sys::AllocateIsoResource {
            closure,
            channels,
            bandwidth,
            handle: 0,
        };
        sys::ioctl(d.file.as_fd(), sys::ALLOCATE_ISO_RESOURCE, &mut a).map_err(io)?;
        let handle = a.handle;
        let got = d.wait(Instant::now() + Duration::from_secs(2), |_, ev| match ev {
            Event::IsoResource {
                closure: c,
                allocated: true,
                channel,
                bandwidth,
                ..
            } if c == closure => Some((channel, bandwidth)),
            _ => None,
        })?;
        match got {
            Some((ch, bw)) if ch >= 0 && bw as u32 == bandwidth => {
                self.allocations.insert(ch as u8, handle);
                Ok(ch as u8)
            }
            Some(_) => Err(BusError::Io(
                "the isochronous resource manager has no free channel or bandwidth".into(),
            )),
            None => Err(BusError::Timeout("isochronous resource allocation")),
        }
    }

    fn deallocate_iso(&mut self, node: &str, channel: u8, _bandwidth: u32) -> Result<(), BusError> {
        let Some(handle) = self.allocations.remove(&channel) else {
            return Ok(());
        };
        let d = self.dev(node)?;
        let mut a = sys::Deallocate { handle };
        sys::ioctl(d.file.as_fd(), sys::DEALLOCATE_ISO_RESOURCE, &mut a).map_err(io)?;
        let _ = d.wait(Instant::now() + Duration::from_secs(2), |_, ev| match ev {
            Event::IsoResource {
                allocated: false,
                handle: h,
                ..
            } if h == handle => Some(()),
            _ => None,
        });
        Ok(())
    }

    fn iso_start(&mut self, node: &str, channel: u8, max_payload: usize) -> Result<(), BusError> {
        if self.iso.is_some() {
            self.iso_stop()?;
        }
        let gen = self.dev(node)?.generation;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(node)
            .map_err(io)?;
        let mut gi = sys::GetInfo {
            version: sys::ABI_VERSION,
            ..Default::default()
        };
        sys::ioctl(file.as_fd(), sys::GET_INFO, &mut gi).map_err(io)?;
        let mut c = sys::CreateIsoContext {
            type_: 1,
            header_size: ISO_HEADER as u32,
            channel: u32::from(channel),
            speed: 0,
            closure: 0,
            handle: 0,
        };
        sys::ioctl(file.as_fd(), sys::CREATE_ISO_CONTEXT, &mut c).map_err(io)?;
        let slot = (max_payload.max(64) + 3) & !3;
        let map = Mmap::map(file.as_fd(), slot * ISO_SLOTS).map_err(io)?;
        let mut iso = Iso {
            file,
            map,
            handle: c.handle,
            slot,
            head: 0,
            channel,
            generation_seen: gen,
        };
        iso.queue(0, ISO_SLOTS)?;
        let mut s = sys::StartIso {
            cycle: -1,
            sync: 0,
            tags: 2, // tag 1 (CIP)
            handle: iso.handle,
        };
        sys::ioctl(iso.file.as_fd(), sys::START_ISO, &mut s).map_err(io)?;
        self.iso = Some(iso);
        Ok(())
    }

    fn iso_read(&mut self, timeout: Duration) -> Result<IsoEvent, BusError> {
        // Bus resets are reported on the node files.
        let current = self.devs.values().map(|d| d.generation).max().unwrap_or(0);
        let Some(iso) = self.iso.as_mut() else {
            return Err(BusError::Io("isochronous reception not started".into()));
        };
        if current > iso.generation_seen {
            iso.generation_seen = current;
            return Ok(IsoEvent::BusReset {
                generation: current,
            });
        }
        let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
        if !sys::poll_in(iso.file.as_fd(), ms).map_err(io)? {
            // Let the node files see a pending bus reset.
            for d in self.devs.values_mut() {
                let _ = d.wait(Instant::now(), |_, _| None::<()>);
            }
            return Ok(IsoEvent::Idle);
        }
        let mut buf = vec![0u8; 64 * 1024];
        let n = sys::read_event(iso.file.as_fd(), &mut buf).map_err(io)?;
        let Event::IsoInterrupt { header } = parse_event(&buf[..n]) else {
            if let Event::BusReset { generation, .. } = parse_event(&buf[..n]) {
                iso.generation_seen = generation;
                return Ok(IsoEvent::BusReset { generation });
            }
            return Ok(IsoEvent::Idle);
        };
        let count = header.len() / ISO_HEADER;
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let h = &header[i * ISO_HEADER..];
            // Iso header (big-endian): data_length 16, tag 2, channel 6, tcode 4, sy 4.
            let ih = u32::from_be_bytes([h[0], h[1], h[2], h[3]]);
            let ts = u32::from_be_bytes([h[4], h[5], h[6], h[7]]);
            let len = (ih >> 16) as usize;
            let slot = (iso.head + i) % ISO_SLOTS;
            out.push(IsoPacket {
                cycle: ts as u16,
                channel: (ih >> 8 & 0x3F) as u8,
                tag: (ih >> 14 & 3) as u8,
                sy: (ih & 0xF) as u8,
                payload: iso.map.copy(slot * iso.slot, len.min(iso.slot)),
            });
        }
        let first = iso.head;
        iso.head = (iso.head + count) % ISO_SLOTS;
        iso.queue(first, count)?;
        let _ = iso.channel;
        Ok(IsoEvent::Packets(out))
    }

    fn iso_stop(&mut self) -> Result<(), BusError> {
        if let Some(iso) = self.iso.take() {
            let mut s = sys::StopIso { handle: iso.handle };
            let _ = sys::ioctl(iso.file.as_fd(), sys::STOP_ISO, &mut s);
        }
        Ok(())
    }

    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d);
    }

    fn now(&self) -> Duration {
        self.start.elapsed()
    }
}

impl Drop for LinuxBus {
    fn drop(&mut self) {
        let _ = self.iso_stop();
    }
}

/// Identity of a scanned node from its ROM (for `dv list`).
pub fn rom_info(n: &NodeInfo) -> rom::RomInfo {
    rom::parse(&n.rom)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_parse_from_kernel_layout() {
        // fw_cdev_event_response: closure 7, type 1, rcode 0, length 4, data.
        let mut b = Vec::new();
        b.extend_from_slice(&7u64.to_ne_bytes());
        b.extend_from_slice(&1u32.to_ne_bytes());
        b.extend_from_slice(&0u32.to_ne_bytes());
        b.extend_from_slice(&4u32.to_ne_bytes());
        b.extend_from_slice(&[0x80, 0x3F, 0x00, 0x7A]);
        match parse_event(&b) {
            Event::Response {
                closure,
                rcode,
                data,
            } => {
                assert_eq!((closure, rcode), (7, 0));
                assert_eq!(data, [0x80, 0x3F, 0x00, 0x7A]);
            }
            _ => panic!("not a response"),
        }
        // Truncated and garbage events do not panic.
        for n in 0..b.len() {
            let _ = parse_event(&b[..n]);
        }
        let mut big = vec![0xFFu8; 64];
        big[8..12].copy_from_slice(&6u32.to_ne_bytes());
        let _ = parse_event(&big);
        big[8..12].copy_from_slice(&3u32.to_ne_bytes());
        let _ = parse_event(&big);
    }

    #[test]
    fn scan_without_firewire_hardware_is_empty_or_harmless() {
        // The build host has no FireWire controller; this must not fail.
        let _ = scan();
        let mut b = LinuxBus::open();
        let _ = b.nodes().unwrap();
    }
}
