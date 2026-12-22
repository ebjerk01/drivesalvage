// SPDX-License-Identifier: GPL-3.0-or-later
//! NVMe admin commands that transfer data from the controller.
//!
//! Provenance: NVM Express Base Specification 2.0:
//! - Identify (opcode 06h): CDW10 bits 7:0 CNS, bits 31:16 CNTID; CDW11 CNS-specific
//!   identifier and CSI; 4096-byte data structure.
//! - Get Log Page (opcode 02h): CDW10 bits 7:0 LID, bits 14:8 LSP, bit 15 RAE
//!   (Retain Asynchronous Event), bits 31:16 NUMDL; CDW11 bits 15:0 NUMDU, bits
//!   31:16 LSI; CDW12/13 log page offset; NUMD is a 0's based dword count.
//! - NSID FFFFFFFFh selects all namespaces / controller-wide data.

/// Identify.
pub const OPC_IDENTIFY: u8 = 0x06;
/// Get Log Page.
pub const OPC_GET_LOG_PAGE: u8 = 0x02;
/// Get Log Page CDW10 bit 15: retain asynchronous event.
pub const GLP_RAE: u32 = 1 << 15;
/// Get Log Page CDW10 bits 14:8: log specific field.
pub const GLP_LSP_MASK: u32 = 0x7f << 8;
/// Broadcast namespace ID.
pub const NSID_ALL: u32 = 0xffff_ffff;

/// Log identifiers used by `logs`.
pub const LID_ERROR: u8 = 0x01;
pub const LID_SMART: u8 = 0x02;
pub const LID_FW_SLOT: u8 = 0x03;

/// CNS values used by `identify`.
pub const CNS_NAMESPACE: u8 = 0x00;
pub const CNS_CONTROLLER: u8 = 0x01;

/// An NVMe admin command. Data always flows from the controller to the host.
///
/// Any value can be built, but only commands matching [`crate::allow::ALLOW_LIST`]
/// can be sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NvmeAdminCommand {
    pub opcode: u8,
    pub nsid: u32,
    pub cdw10: u32,
    pub cdw11: u32,
    pub cdw12: u32,
    pub cdw13: u32,
    pub cdw14: u32,
    pub cdw15: u32,
}

impl NvmeAdminCommand {
    /// A command with only the opcode, NSID and CDW10 set.
    pub const fn raw(opcode: u8, nsid: u32, cdw10: u32) -> NvmeAdminCommand {
        NvmeAdminCommand {
            opcode,
            nsid,
            cdw10,
            cdw11: 0,
            cdw12: 0,
            cdw13: 0,
            cdw14: 0,
            cdw15: 0,
        }
    }

    /// Identify with the given CNS. Transfers 4096 bytes.
    pub const fn identify(cns: u8, nsid: u32) -> NvmeAdminCommand {
        NvmeAdminCommand::raw(OPC_IDENTIFY, nsid, cns as u32)
    }

    /// Get Log Page of `len` bytes (a nonzero multiple of 4) from offset 0, with
    /// RAE = 1 so that the read does not clear an asynchronous event.
    pub const fn get_log_page(lid: u8, nsid: u32, len: usize) -> NvmeAdminCommand {
        let numd = (len / 4).saturating_sub(1) as u32;
        let mut c = NvmeAdminCommand::raw(
            OPC_GET_LOG_PAGE,
            nsid,
            (lid as u32) | GLP_RAE | ((numd & 0xffff) << 16),
        );
        c.cdw11 = numd >> 16;
        c
    }
}

/// Result of a successful NVMe admin command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NvmeOutcome {
    /// Completion queue entry dword 0.
    pub result: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_log_page_encoding() {
        let c = NvmeAdminCommand::get_log_page(LID_SMART, NSID_ALL, 512);
        assert_eq!(c.opcode, 0x02);
        assert_eq!(c.nsid, 0xffff_ffff);
        assert_eq!(c.cdw10 & 0xff, 0x02);
        assert_ne!(c.cdw10 & GLP_RAE, 0, "RAE must be set");
        assert_eq!(c.cdw10 & GLP_LSP_MASK, 0);
        assert_eq!(
            c.cdw10 >> 16,
            127,
            "NUMDL is 0's based: 512 bytes = 128 dwords"
        );
        assert_eq!(c.cdw11, 0);

        let big = NvmeAdminCommand::get_log_page(LID_ERROR, 0, 4 * 0x2_0000);
        assert_eq!(big.cdw10 >> 16, 0xffff);
        assert_eq!(big.cdw11, 1, "NUMDU carries the upper half");
    }

    #[test]
    fn identify_encoding() {
        let c = NvmeAdminCommand::identify(CNS_CONTROLLER, 0);
        assert_eq!((c.opcode, c.nsid, c.cdw10), (0x06, 0, 0x01));
        let n = NvmeAdminCommand::identify(CNS_NAMESPACE, 1);
        assert_eq!((n.nsid, n.cdw10), (1, 0));
    }
}
