// SPDX-License-Identifier: GPL-3.0-or-later
//! The backend interface: what a FireWire bus can do for us.
//!
//! A [`Bus`] sends raw transactions. Nothing outside this crate calls it
//! directly: [`crate::unit::Camcorder`] checks every operation against the
//! allow-list and the policy first. Backends: [`crate::linux::LinuxBus`]
//! (firewire-core character devices) and [`crate::sim::SimBus`].
//!
//! Provenance: register addresses from IEEE 1394-1995 / ISO/IEC 13213 (CSR
//! space at FFFF F000 0000h, configuration ROM at +400h, FCP command and
//! response registers at +B00h/+D00h) and IEC 61883-1 (oMPR at +900h, oPCR[n]
//! at +904h + 4n, iMPR at +980h, iPCR[n] at +984h + 4n).

use std::fmt;
use std::time::Duration;

use serde::Serialize;

/// Start of the initial register space (IEEE 1394 CSR architecture).
pub const CSR_BASE: u64 = 0xFFFF_F000_0000;
/// Configuration ROM, 1 KiB.
pub const CONFIG_ROM: u64 = CSR_BASE + 0x400;
/// End of the configuration ROM (exclusive).
pub const CONFIG_ROM_END: u64 = CSR_BASE + 0x800;
/// Output master plug register (IEC 61883-1).
pub const OMPR: u64 = CSR_BASE + 0x900;
/// Input master plug register (IEC 61883-1).
pub const IMPR: u64 = CSR_BASE + 0x980;
/// FCP command register (IEC 61883-1 / AV/C): AV/C commands are block writes here.
pub const FCP_COMMAND: u64 = CSR_BASE + 0xB00;
/// FCP response register: the target writes its AV/C responses here, on the
/// controller's node.
pub const FCP_RESPONSE: u64 = CSR_BASE + 0xD00;
/// Size of each FCP register.
pub const FCP_SIZE: u64 = 0x200;

/// Address of output plug control register `n` (0..=30).
pub const fn opcr(n: u8) -> u64 {
    OMPR + 4 + 4 * n as u64
}

/// Address of input plug control register `n` (0..=30).
pub const fn ipcr(n: u8) -> u64 {
    IMPR + 4 + 4 * n as u64
}

/// One node on the bus, as the backend sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NodeInfo {
    /// Backend handle: `/dev/fwN` on Linux, `sim:N` for the simulation.
    pub path: String,
    /// 16-bit node ID (bus ID and physical ID) in the current generation.
    pub node_id: u16,
    /// The local node (our own controller).
    pub local: bool,
    /// Bus generation the node ID belongs to.
    pub generation: u32,
    /// Index of the controller card.
    pub card: u32,
    /// The configuration ROM, big-endian bytes as on the bus.
    #[serde(skip)]
    pub rom: Vec<u8>,
}

/// One received isochronous packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsoPacket {
    /// Cycle time stamp: 3 bits cycle seconds, 13 bits cycle count.
    pub cycle: u16,
    /// Channel the packet arrived on.
    pub channel: u8,
    /// Tag field (1 for CIP streams).
    pub tag: u8,
    /// Sync field.
    pub sy: u8,
    /// The payload: CIP header (two quadlets) and data blocks.
    pub payload: Vec<u8>,
}

/// What [`Bus::iso_read`] returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IsoEvent {
    /// Packets in arrival order.
    Packets(Vec<IsoPacket>),
    /// A bus reset happened; connections must be restored (IEC 61883-1 allows
    /// one second). Reception continues on the same channel.
    BusReset {
        /// New bus generation.
        generation: u32,
    },
    /// Nothing arrived within the timeout.
    Idle,
}

/// Errors from a backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BusError {
    /// An operating-system error (open, ioctl, read).
    Io(String),
    /// No response within the time limit.
    Timeout(&'static str),
    /// The transaction completed with this IEEE 1394 response code.
    Rcode(u32),
    /// The bus was reset during the transaction; retry in the new generation.
    BusReset,
    /// The node does not exist (any more).
    NoDevice(String),
    /// Malformed data from the bus.
    Protocol(String),
    /// The backend cannot do this.
    Unsupported(&'static str),
}

impl fmt::Display for BusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BusError::Io(e) => write!(f, "{e}"),
            BusError::Timeout(what) => write!(f, "no answer to {what} in time"),
            BusError::Rcode(r) => write!(f, "transaction failed: {}", rcode_name(*r)),
            BusError::BusReset => write!(f, "the bus was reset during the transaction"),
            BusError::NoDevice(p) => write!(f, "{p}: no such FireWire node"),
            BusError::Protocol(m) => write!(f, "protocol error: {m}"),
            BusError::Unsupported(m) => write!(f, "not supported: {m}"),
        }
    }
}

impl std::error::Error for BusError {}

/// IEEE 1394 / Linux response code names (`linux/firewire-constants.h`).
pub fn rcode_name(r: u32) -> String {
    match r {
        0x0 => "complete".into(),
        0x4 => "conflict error".into(),
        0x5 => "data error".into(),
        0x6 => "type error".into(),
        0x7 => "address error".into(),
        0x10 => "send error".into(),
        0x11 => "cancelled".into(),
        0x12 => "busy".into(),
        0x13 => "bus generation changed".into(),
        0x14 => "no acknowledge".into(),
        o => format!("response code {o:#x}"),
    }
}

/// A FireWire bus. Raw: callers outside this crate go through
/// [`crate::unit::Camcorder`], which applies the allow-list and the policy.
pub trait Bus {
    /// Every node, the local one included.
    fn nodes(&mut self) -> Result<Vec<NodeInfo>, BusError>;
    /// Quadlet read request (tcode 4).
    fn read_quadlet(&mut self, node: &str, addr: u64) -> Result<u32, BusError>;
    /// Compare-swap lock request (extended tcode 2); returns the old value.
    fn lock_compare_swap(
        &mut self,
        node: &str,
        addr: u64,
        expect: u32,
        new: u32,
    ) -> Result<u32, BusError>;
    /// Write an AV/C frame to the node's FCP command register and return the
    /// first response frame written back to our FCP response register.
    fn fcp_transact(
        &mut self,
        node: &str,
        frame: &[u8],
        timeout: Duration,
    ) -> Result<Vec<u8>, BusError>;
    /// Wait for the next FCP response from `node` (after an INTERIM).
    fn fcp_wait(&mut self, node: &str, timeout: Duration) -> Result<Vec<u8>, BusError>;
    /// Reserve an isochronous channel from `channels` (a bit mask, bit n =
    /// channel n) and `bandwidth` allocation units at the isochronous resource
    /// manager. Returns the channel. The reservation lasts until
    /// [`Bus::deallocate_iso`] or the bus is closed; the backend re-allocates
    /// it after a bus reset.
    fn allocate_iso(&mut self, node: &str, channels: u64, bandwidth: u32) -> Result<u8, BusError>;
    /// Give back what [`Bus::allocate_iso`] reserved.
    fn deallocate_iso(&mut self, node: &str, channel: u8, bandwidth: u32) -> Result<(), BusError>;
    /// Start receiving `channel` on the node's controller.
    fn iso_start(&mut self, node: &str, channel: u8, max_payload: usize) -> Result<(), BusError>;
    /// Received packets, a bus reset, or [`IsoEvent::Idle`] after `timeout`.
    fn iso_read(&mut self, timeout: Duration) -> Result<IsoEvent, BusError>;
    /// Stop receiving.
    fn iso_stop(&mut self) -> Result<(), BusError>;
    /// Wait. The simulation advances its virtual clock instead of sleeping.
    fn sleep(&mut self, d: Duration);
    /// Time since the bus was opened (virtual in the simulation).
    fn now(&self) -> Duration;
}
