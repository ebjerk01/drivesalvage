// SPDX-License-Identifier: GPL-3.0-or-later
//! IEC 61883-1 connection management (CMP): plug control registers.
//!
//! oPCR layout (IEC 61883-1): bit 31 on-line, bit 30 broadcast connection
//! counter, bits 29-24 point-to-point connection counter, bits 23-22
//! reserved, bits 21-16 channel, bits 15-14 data rate (0 S100, 1 S200, 2
//! S400), bits 13-10 overhead ID, bits 9-0 payload in quadlets.
//! oMPR: bits 31-30 data rate capability, bits 29-24 broadcast channel base,
//! bits 4-0 number of output plugs.
//!
//! Bandwidth allocation units (IEC 61883-1): the overhead (overhead ID × 32,
//! 512 for ID 0) plus (payload + 3) quadlets at the plug's data rate, one
//! quadlet being 16 units at S100, 8 at S200 and 4 at S400.
//!
//! Provenance: IEC 61883-1 plug control registers and bandwidth allocation
//! units, as cited above. Original code.

use serde::Serialize;

/// An output (or input) plug control register value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pcr(pub u32);

impl Pcr {
    pub fn new(
        online: bool,
        bcast: bool,
        p2p: u8,
        channel: u8,
        rate: u8,
        overhead: u8,
        payload: u16,
    ) -> Pcr {
        Pcr(u32::from(online) << 31
            | u32::from(bcast) << 30
            | u32::from(p2p & 0x3F) << 24
            | u32::from(channel & 0x3F) << 16
            | u32::from(rate & 3) << 14
            | u32::from(overhead & 0xF) << 10
            | u32::from(payload & 0x3FF))
    }
    pub fn online(self) -> bool {
        self.0 >> 31 != 0
    }
    pub fn broadcast(self) -> bool {
        self.0 >> 30 & 1 != 0
    }
    pub fn p2p(self) -> u8 {
        (self.0 >> 24 & 0x3F) as u8
    }
    pub fn reserved(self) -> u8 {
        (self.0 >> 22 & 3) as u8
    }
    pub fn channel(self) -> u8 {
        (self.0 >> 16 & 0x3F) as u8
    }
    pub fn rate(self) -> u8 {
        (self.0 >> 14 & 3) as u8
    }
    pub fn overhead_id(self) -> u8 {
        (self.0 >> 10 & 0xF) as u8
    }
    pub fn payload(self) -> u16 {
        (self.0 & 0x3FF) as u16
    }
    pub fn with_p2p(self, n: u8) -> Pcr {
        Pcr(self.0 & !(0x3F << 24) | u32::from(n & 0x3F) << 24)
    }
    pub fn with_channel(self, c: u8) -> Pcr {
        Pcr(self.0 & !(0x3F << 16) | u32::from(c & 0x3F) << 16)
    }
    pub fn with_payload(self, p: u16) -> Pcr {
        Pcr(self.0 & !0x3FF | u32::from(p & 0x3FF))
    }
    pub fn with_broadcast(self, b: bool) -> Pcr {
        Pcr(self.0 & !(1 << 30) | u32::from(b) << 30)
    }
    /// Whether the plug transmits (any connection).
    pub fn connected(self) -> bool {
        self.broadcast() || self.p2p() > 0
    }
    /// Bandwidth allocation units this plug's stream needs.
    pub fn bandwidth_units(self) -> u32 {
        let overhead = match self.overhead_id() {
            0 => 512,
            n => u32::from(n) * 32,
        };
        let per_quadlet = match self.rate() {
            0 => 16,
            1 => 8,
            _ => 4,
        };
        overhead + (u32::from(self.payload()) + 3) * per_quadlet
    }
    pub fn describe(self) -> PcrInfo {
        PcrInfo {
            raw: format!("{:08x}", self.0),
            online: self.online(),
            broadcast: self.broadcast(),
            point_to_point: self.p2p(),
            channel: self.channel(),
            rate: ["S100", "S200", "S400", "reserved"][self.rate() as usize],
            payload_quadlets: self.payload(),
        }
    }
}

/// A plug register for reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PcrInfo {
    pub raw: String,
    pub online: bool,
    pub broadcast: bool,
    pub point_to_point: u8,
    pub channel: u8,
    pub rate: &'static str,
    pub payload_quadlets: u16,
}

/// The output master plug register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mpr(pub u32);

impl Mpr {
    pub fn plugs(self) -> u8 {
        (self.0 & 0x1F) as u8
    }
    pub fn broadcast_base(self) -> u8 {
        (self.0 >> 24 & 0x3F) as u8
    }
    pub fn rate_capability(self) -> u8 {
        (self.0 >> 30) as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_roundtrip() {
        let p = Pcr::new(true, false, 1, 63, 0, 0, 122);
        assert!(p.online() && !p.broadcast());
        assert_eq!((p.p2p(), p.channel(), p.payload()), (1, 63, 122));
        assert_eq!(p.with_channel(5).channel(), 5);
        assert_eq!(p.with_p2p(0).p2p(), 0);
        // A PAL DV stream at S100: 512 + (122 + 3) * 16 = 2512 units.
        assert_eq!(p.bandwidth_units(), 2512);
    }
}
