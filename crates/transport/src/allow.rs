// SPDX-License-Identifier: GPL-3.0-or-later
//! The command allow-list: every command this crate can send, with its effect and
//! the standard it comes from.
//!
//! Provenance: ACS-4 (INCITS 529) command and log definitions; NVM Express Base
//! Specification 2.0 Identify and Get Log Page. Effects were classified from the
//! standards' descriptions: each listed command only returns data. Commands that
//! start a self-test or off-line scan, change settings, clear logs or acknowledge
//! events, or touch firmware are not listed and are therefore refused.
//!
//! Matching is exact: opcode, feature/subcommand, the fixed parts of the LBA field
//! (log address, SMART signature), the transfer size, and for NVMe every command
//! dword. Get Log Page must set RAE = 1 so that reading a log does not clear
//! asynchronous events, and LSP must be zero.

use drivesalvage_core::{Effect, Policy, Refused};

use crate::ata::AtaCommand;
use crate::nvme::{self, NvmeAdminCommand};
use crate::sealed::Checked;
use crate::TransportError;

/// One permitted command.
#[derive(Debug, PartialEq, Eq)]
pub struct AllowEntry {
    pub name: &'static str,
    pub effect: Effect,
    /// Standard and clause the command and its effect come from.
    pub source: &'static str,
    pub matcher: Matcher,
}

/// What a command must look like to match an entry.
#[derive(Debug, PartialEq, Eq)]
pub enum Matcher {
    /// ATA command sent as PIO data-in through SAT ATA PASS-THROUGH (16).
    Ata {
        command: u8,
        features: u16,
        /// Bits of the 48-bit LBA field that are fixed by the entry...
        lba_mask: u64,
        /// ...and their required value. Bits outside the mask are free (page numbers).
        lba_value: u64,
        extend: bool,
        /// Largest permitted transfer, in 512-byte blocks.
        max_blocks: u16,
    },
    /// NVMe admin command transferring data from the controller.
    NvmeAdmin {
        opcode: u8,
        /// CNS for Identify, LID for Get Log Page.
        select: u8,
        /// Largest permitted transfer in bytes.
        max_len: u32,
        /// The transfer must be exactly `max_len` bytes.
        exact_len: bool,
    },
    /// Plain SCSI/MMC command for an optical drive, data-in or no data. Fields are
    /// validated per [`MmcShape`](crate::allow_mmc::MmcShape); the entries live in
    /// [`crate::allow_mmc::MMC_ALLOW_LIST`].
    Mmc {
        opcode: u8,
        cdb_len: u8,
        shape: crate::allow_mmc::MmcShape,
    },
    /// MMC command for recording, blanking, formatting or closing an optical
    /// medium, or a recorder query. Fields are validated per
    /// [`BurnShape`](crate::allow_burn::BurnShape); the entries live in
    /// [`crate::allow_burn::BURN_ALLOW_LIST`].
    Burn {
        opcode: u8,
        cdb_len: u8,
        shape: crate::allow_burn::BurnShape,
    },
    /// Plain SCSI command for a disk or a tape drive. Fields are validated
    /// per [`ScsiShape`](crate::allow_scsi::ScsiShape); the entries live in
    /// [`crate::allow_scsi`].
    Scsi {
        opcode: u8,
        cdb_len: u8,
        shape: crate::allow_scsi::ScsiShape,
    },
}

const LBA_ALL: u64 = 0xffff_ffff_ffff;
/// READ LOG EXT: LBA(15:8) and LBA(39:32) carry the page number and are free.
const LBA_PAGE_FREE: u64 = LBA_ALL & !0x0000_ff00 & !0x00ff_0000_0000;
/// SMART commands carry C24Fh in LBA(23:8).
const SMART_SIG: u64 = 0x00c2_4f00;

const ENTRIES: [AllowEntry; 10] = [
    AllowEntry {
        name: "IDENTIFY DEVICE",
        effect: Effect::Read,
        source: "ACS-4 7.13 IDENTIFY DEVICE (ECh)",
        matcher: Matcher::Ata {
            command: 0xec,
            features: 0,
            lba_mask: LBA_ALL,
            lba_value: 0,
            extend: false,
            max_blocks: 1,
        },
    },
    AllowEntry {
        name: "SMART READ DATA",
        effect: Effect::Read,
        source: "ACS-4 SMART READ DATA (B0h/D0h)",
        matcher: Matcher::Ata {
            command: 0xb0,
            features: 0xd0,
            lba_mask: LBA_ALL,
            lba_value: SMART_SIG,
            extend: false,
            max_blocks: 1,
        },
    },
    AllowEntry {
        name: "SMART READ LOG (SMART self-test log)",
        effect: Effect::Read,
        source: "ACS-4 SMART READ LOG (B0h/D5h), log address 06h SMART self-test log",
        matcher: Matcher::Ata {
            command: 0xb0,
            features: 0xd5,
            lba_mask: LBA_ALL,
            lba_value: SMART_SIG | 0x06,
            extend: false,
            max_blocks: 1,
        },
    },
    AllowEntry {
        name: "READ LOG EXT (General Purpose Log Directory)",
        effect: Effect::Read,
        source: "ACS-4 READ LOG EXT (2Fh), log address 00h General Purpose Log Directory",
        matcher: Matcher::Ata {
            command: 0x2f,
            features: 0,
            lba_mask: LBA_PAGE_FREE,
            lba_value: 0x00,
            extend: true,
            max_blocks: 1,
        },
    },
    AllowEntry {
        name: "READ LOG EXT (Device Statistics)",
        effect: Effect::Read,
        source: "ACS-4 READ LOG EXT (2Fh), log address 04h Device Statistics",
        matcher: Matcher::Ata {
            command: 0x2f,
            features: 0,
            lba_mask: LBA_PAGE_FREE,
            lba_value: 0x04,
            extend: true,
            max_blocks: 1,
        },
    },
    AllowEntry {
        name: "NVMe Identify Namespace",
        effect: Effect::Read,
        source: "NVMe Base 2.0 Identify (06h), CNS 00h Identify Namespace data structure",
        matcher: Matcher::NvmeAdmin {
            opcode: nvme::OPC_IDENTIFY,
            select: 0x00,
            max_len: 4096,
            exact_len: true,
        },
    },
    AllowEntry {
        name: "NVMe Identify Controller",
        effect: Effect::Read,
        source: "NVMe Base 2.0 Identify (06h), CNS 01h Identify Controller data structure",
        matcher: Matcher::NvmeAdmin {
            opcode: nvme::OPC_IDENTIFY,
            select: 0x01,
            max_len: 4096,
            exact_len: true,
        },
    },
    AllowEntry {
        name: "NVMe Get Log Page (Error Information)",
        effect: Effect::Read,
        source: "NVMe Base 2.0 Get Log Page (02h), LID 01h Error Information, RAE=1",
        matcher: Matcher::NvmeAdmin {
            opcode: nvme::OPC_GET_LOG_PAGE,
            select: 0x01,
            max_len: 4096,
            exact_len: false,
        },
    },
    AllowEntry {
        name: "NVMe Get Log Page (SMART / Health Information)",
        effect: Effect::Read,
        source: "NVMe Base 2.0 Get Log Page (02h), LID 02h SMART / Health Information, RAE=1",
        matcher: Matcher::NvmeAdmin {
            opcode: nvme::OPC_GET_LOG_PAGE,
            select: 0x02,
            max_len: 512,
            exact_len: true,
        },
    },
    AllowEntry {
        name: "NVMe Get Log Page (Firmware Slot Information)",
        effect: Effect::Read,
        source: "NVMe Base 2.0 Get Log Page (02h), LID 03h Firmware Slot Information, RAE=1",
        matcher: Matcher::NvmeAdmin {
            opcode: nvme::OPC_GET_LOG_PAGE,
            select: 0x03,
            max_len: 512,
            exact_len: true,
        },
    },
];

/// Compile-time proof that every entry is a read and cites a source.
const fn all_read_and_cited(entries: &[AllowEntry]) -> bool {
    let mut i = 0;
    while i < entries.len() {
        if !matches!(entries[i].effect, Effect::Read) || entries[i].source.is_empty() {
            return false;
        }
        i += 1;
    }
    true
}
const _: () = assert!(all_read_and_cited(&ENTRIES));

/// The static allow-list.
pub static ALLOW_LIST: &[AllowEntry] = &ENTRIES;

const UNLISTED_ATA: &str = "unlisted ATA command";
const UNLISTED_NVME: &str = "unlisted NVMe admin command";

impl AllowEntry {
    fn matches_ata(&self, c: &AtaCommand) -> bool {
        match self.matcher {
            Matcher::Ata {
                command,
                features,
                lba_mask,
                lba_value,
                extend,
                ..
            } => {
                c.command == command
                    && c.features == features
                    && c.extend == extend
                    && (c.lba & !LBA_ALL) == 0
                    && (c.lba & lba_mask) == lba_value
            }
            Matcher::NvmeAdmin { .. }
            | Matcher::Mmc { .. }
            | Matcher::Burn { .. }
            | Matcher::Scsi { .. } => false,
        }
    }

    fn matches_nvme(&self, c: &NvmeAdminCommand) -> bool {
        match self.matcher {
            Matcher::NvmeAdmin { opcode, select, .. } => {
                c.opcode == opcode && (c.cdw10 & 0xff) as u8 == select
            }
            Matcher::Ata { .. }
            | Matcher::Mmc { .. }
            | Matcher::Burn { .. }
            | Matcher::Scsi { .. } => false,
        }
    }
}

/// Policy-check `(name, effect)`, turning a refusal into a [`TransportError`].
fn policy(name: &'static str, effect: Effect, detail: String) -> Result<(), TransportError> {
    Policy::default()
        .check(name, effect)
        .map_err(|refused: Refused| TransportError::Refused { refused, detail })
}

/// Look up an ATA command, apply the policy, then validate its shape.
pub(crate) fn check_ata(
    table: &'static [AllowEntry],
    cmd: &AtaCommand,
    buf_len: usize,
) -> Result<Checked, TransportError> {
    let entry = table.iter().find(|e| e.matches_ata(cmd));
    let Some(entry) = entry else {
        policy(UNLISTED_ATA, Effect::Unknown, format!("{cmd:?}"))?;
        // Unreachable under any policy that refuses Effect::Unknown; kept as a
        // second line of defence.
        return Err(TransportError::BadRequest(format!(
            "not allow-listed: {cmd:?}"
        )));
    };
    policy(entry.name, entry.effect, entry.source.to_string())?;

    let Matcher::Ata { max_blocks, .. } = entry.matcher else {
        return Err(TransportError::BadRequest("matcher kind mismatch".into()));
    };
    if cmd.count == 0 || cmd.count > max_blocks {
        return Err(TransportError::BadRequest(format!(
            "{}: {} blocks requested, 1..={max_blocks} allowed",
            entry.name, cmd.count
        )));
    }
    if buf_len != usize::from(cmd.count) * 512 {
        return Err(TransportError::BadRequest(format!(
            "{}: buffer is {buf_len} bytes, command transfers {} blocks",
            entry.name, cmd.count
        )));
    }
    // DEVICE bits 3:0 would carry LBA(27:24) for 28-bit commands; none of ours use them.
    if cmd.device & 0x0f != 0 {
        return Err(TransportError::BadRequest(format!(
            "{}: DEVICE field {:02x}h has LBA bits set",
            entry.name, cmd.device
        )));
    }
    Ok(Checked { entry })
}

/// Look up an NVMe admin command, apply the policy, then validate every dword.
pub(crate) fn check_nvme(
    table: &'static [AllowEntry],
    cmd: &NvmeAdminCommand,
    buf_len: usize,
) -> Result<Checked, TransportError> {
    let entry = table.iter().find(|e| e.matches_nvme(cmd));
    let Some(entry) = entry else {
        policy(UNLISTED_NVME, Effect::Unknown, format!("{cmd:?}"))?;
        return Err(TransportError::BadRequest(format!(
            "not allow-listed: {cmd:?}"
        )));
    };
    policy(entry.name, entry.effect, entry.source.to_string())?;

    let Matcher::NvmeAdmin {
        opcode,
        max_len,
        exact_len,
        ..
    } = entry.matcher
    else {
        return Err(TransportError::BadRequest("matcher kind mismatch".into()));
    };
    let bad = |what: String| {
        Err(TransportError::BadRequest(format!(
            "{}: {what}",
            entry.name
        )))
    };
    let len_ok = if exact_len {
        buf_len == max_len as usize
    } else {
        buf_len > 0 && buf_len <= max_len as usize
    };
    if !len_ok || !buf_len.is_multiple_of(4) {
        return bad(format!(
            "buffer is {buf_len} bytes, allowed up to {max_len}"
        ));
    }
    if cmd.cdw15 != 0 || cmd.cdw14 != 0 {
        return bad("CDW14/CDW15 must be zero".into());
    }
    match opcode {
        nvme::OPC_IDENTIFY => {
            // CNTID (CDW10 31:16), CNS-specific identifier and CSI (CDW11) zero.
            if cmd.cdw10 >> 16 != 0 || cmd.cdw11 != 0 || cmd.cdw12 != 0 || cmd.cdw13 != 0 {
                return bad("Identify with nonzero CNTID/CSI or reserved dwords".into());
            }
        }
        nvme::OPC_GET_LOG_PAGE => {
            if cmd.cdw10 & nvme::GLP_RAE == 0 {
                return bad("Get Log Page must set RAE=1 (retain asynchronous event)".into());
            }
            if cmd.cdw10 & nvme::GLP_LSP_MASK != 0 {
                return bad("Get Log Page log-specific field (LSP) must be zero".into());
            }
            if cmd.cdw11 >> 16 != 0 || cmd.cdw12 != 0 || cmd.cdw13 != 0 {
                return bad("Get Log Page with LSI or offset is not allow-listed".into());
            }
            let numd = ((cmd.cdw11 & 0xffff) << 16) | (cmd.cdw10 >> 16);
            if (u64::from(numd) + 1) * 4 != buf_len as u64 {
                return bad(format!(
                    "NUMD {numd} does not match a {buf_len}-byte buffer"
                ));
            }
        }
        _ => return bad("unexpected opcode".into()),
    }
    Ok(Checked { entry })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{MockReply, MockTransport};
    use crate::Transport;

    #[test]
    fn every_entry_is_read_with_a_source() {
        assert!(!ALLOW_LIST.is_empty());
        for e in ALLOW_LIST {
            assert_eq!(e.effect, Effect::Read, "{}", e.name);
            assert!(
                e.source.starts_with("ACS-4") || e.source.starts_with("NVMe Base"),
                "{}: {}",
                e.name,
                e.source
            );
        }
    }

    #[test]
    fn get_log_entries_cite_rae() {
        for e in ALLOW_LIST {
            if let Matcher::NvmeAdmin {
                opcode: nvme::OPC_GET_LOG_PAGE,
                ..
            } = e.matcher
            {
                assert!(e.source.contains("RAE=1"), "{}", e.name);
            }
        }
    }

    #[test]
    fn listed_commands_pass() {
        let ata = [
            AtaCommand::identify_device(),
            AtaCommand::smart_read_data(),
            AtaCommand::smart_read_log(0x06),
            AtaCommand::read_log_ext(0x00, 0, 1),
            AtaCommand::read_log_ext(0x04, 7, 1),
            AtaCommand::read_log_ext(0x04, 0x1ff, 1),
        ];
        for c in &ata {
            assert!(check_ata(ALLOW_LIST, c, 512).is_ok(), "{c:?}");
        }
        let nv = [
            (NvmeAdminCommand::identify(0x01, 0), 4096),
            (NvmeAdminCommand::identify(0x00, 1), 4096),
            (
                NvmeAdminCommand::get_log_page(0x02, nvme::NSID_ALL, 512),
                512,
            ),
            (NvmeAdminCommand::get_log_page(0x03, 0, 512), 512),
            (NvmeAdminCommand::get_log_page(0x01, 0, 64 * 64), 4096),
            (NvmeAdminCommand::get_log_page(0x01, 0, 64), 64),
        ];
        for (c, len) in &nv {
            assert!(check_nvme(ALLOW_LIST, c, *len).is_ok(), "{c:?}");
        }
    }

    /// Commands a recovery tool must never send in read-only mode.
    fn dangerous_ata() -> Vec<AtaCommand> {
        let raw = |command, features, lba, extend| AtaCommand {
            command,
            features,
            count: 1,
            lba,
            device: 0,
            extend,
        };
        vec![
            raw(0xb0, 0xd4, SMART_SIG | 0x02, false), // SMART EXECUTE OFF-LINE IMMEDIATE
            raw(0xb0, 0xd6, SMART_SIG | 0x06, false), // SMART WRITE LOG
            raw(0xb0, 0xd8, SMART_SIG, false),        // SMART ENABLE OPERATIONS
            raw(0xb0, 0xd9, SMART_SIG, false),        // SMART DISABLE OPERATIONS
            raw(0xb0, 0xd5, SMART_SIG | 0x01, false), // SMART READ LOG of an unlisted log
            raw(0xb0, 0xd0, 0, false),                // SMART READ DATA without signature
            raw(0x92, 0x03, 0, false),                // DOWNLOAD MICROCODE
            raw(0xf4, 0, 0, false),                   // SECURITY ERASE UNIT
            raw(0x06, 0x01, 0, true),                 // DATA SET MANAGEMENT (TRIM)
            raw(0x35, 0, 0, true),                    // WRITE DMA EXT
            raw(0xef, 0x02, 0, false),                // SET FEATURES
            raw(0x3f, 0, 0x04, true),                 // WRITE LOG EXT
            raw(0x2f, 0, 0x10, true), // READ LOG EXT NCQ error log (has side effects)
            raw(0x2f, 0, 0x24, true), // READ LOG EXT current internal status
            raw(0x2f, 0, 0x04, false), // READ LOG EXT without EXTEND
            raw(0x2f, 0, 0x0001_0004, true), // reserved LBA(31:16) bits set
            raw(0xec, 0, 0, true),    // IDENTIFY with EXTEND
            raw(0xec, 1, 0, false),   // IDENTIFY with features
            raw(0xec, 0, 1 << 50, false), // LBA beyond 48 bits
        ]
    }

    fn dangerous_nvme() -> Vec<NvmeAdminCommand> {
        let mut v = vec![
            NvmeAdminCommand::raw(0x10, 0, 0x8),    // Firmware Commit
            NvmeAdminCommand::raw(0x11, 0, 0x3ff),  // Firmware Image Download
            NvmeAdminCommand::raw(0x80, 1, 0),      // Format NVM
            NvmeAdminCommand::raw(0x84, 1, 0),      // Sanitize
            NvmeAdminCommand::raw(0x14, 0, 0x1),    // Device Self-test
            NvmeAdminCommand::raw(0x09, 0, 0x7),    // Set Features
            NvmeAdminCommand::raw(0x0d, 1, 0),      // Namespace Attachment
            NvmeAdminCommand::raw(0x06, 0, 0x02),   // Identify CNS 02h (unlisted)
            NvmeAdminCommand::raw(0x02, 0, 0x8007), // Get Log Page telemetry host-initiated
            NvmeAdminCommand::raw(0x02, 0, 0x8006), // Get Log Page device self-test
            NvmeAdminCommand::raw(0xc0, 0, 0),      // vendor specific
        ];
        // Listed log pages with RAE cleared, with LSP set, or with an offset.
        let mut no_rae = NvmeAdminCommand::get_log_page(0x02, nvme::NSID_ALL, 512);
        no_rae.cdw10 &= !nvme::GLP_RAE;
        let mut lsp = NvmeAdminCommand::get_log_page(0x02, nvme::NSID_ALL, 512);
        lsp.cdw10 |= 1 << 8;
        let mut off = NvmeAdminCommand::get_log_page(0x02, nvme::NSID_ALL, 512);
        off.cdw12 = 512;
        let mut cntid = NvmeAdminCommand::identify(0x01, 0);
        cntid.cdw10 |= 1 << 16;
        v.extend([no_rae, lsp, off, cntid]);
        v
    }

    #[test]
    fn dangerous_commands_are_refused_before_io() {
        let mut t = MockTransport::new();
        for c in dangerous_ata() {
            let mut buf = [0u8; 512];
            let r = t.ata_pio_in(&c, &mut buf);
            assert!(
                matches!(&r, Err(e) if e.is_pre_io()),
                "{c:?} was not refused: {r:?}"
            );
        }
        for c in dangerous_nvme() {
            let mut buf = [0u8; 512];
            let r = t.nvme_admin(&c, &mut buf);
            assert!(
                matches!(&r, Err(e) if e.is_pre_io()),
                "{c:?} was not refused: {r:?}"
            );
        }
        assert_eq!(t.io_count(), 0, "no command may reach the device");
    }

    #[test]
    fn unlisted_commands_go_through_policy_as_unknown() {
        let c = AtaCommand {
            command: 0x92,
            features: 0,
            count: 1,
            lba: 0,
            device: 0,
            extend: false,
        };
        match check_ata(ALLOW_LIST, &c, 512) {
            Err(TransportError::Refused { refused, .. }) => {
                assert_eq!(refused.effect, Effect::Unknown);
                assert_eq!(refused.command, UNLISTED_ATA);
            }
            other => panic!("expected refusal, got {other:?}"),
        }
    }

    /// A table with a Write entry: the policy must refuse it even though it is listed.
    static WRITE_TABLE: [AllowEntry; 2] = [
        AllowEntry {
            name: "TEST WRITE (ATA)",
            effect: Effect::Write,
            source: "test only",
            matcher: Matcher::Ata {
                command: 0xec,
                features: 0,
                lba_mask: LBA_ALL,
                lba_value: 0,
                extend: false,
                max_blocks: 1,
            },
        },
        AllowEntry {
            name: "TEST WRITE (NVMe)",
            effect: Effect::Write,
            source: "test only",
            matcher: Matcher::NvmeAdmin {
                opcode: nvme::OPC_IDENTIFY,
                select: 0x01,
                max_len: 4096,
                exact_len: true,
            },
        },
    ];

    #[test]
    fn listed_write_entry_is_refused() {
        match check_ata(&WRITE_TABLE, &AtaCommand::identify_device(), 512) {
            Err(TransportError::Refused { refused, .. }) => {
                assert_eq!(refused.effect, Effect::Write);
                assert_eq!(refused.command, "TEST WRITE (ATA)");
            }
            other => panic!("expected refusal, got {other:?}"),
        }
        match check_nvme(&WRITE_TABLE, &NvmeAdminCommand::identify(0x01, 0), 4096) {
            Err(TransportError::Refused { refused, .. }) => {
                assert_eq!(refused.effect, Effect::Write);
            }
            other => panic!("expected refusal, got {other:?}"),
        }
    }

    #[test]
    fn shape_errors_are_pre_io() {
        let mut t = MockTransport::new()
            .on_ata(AtaCommand::identify_device(), MockReply::Data(vec![0; 512]));
        let mut small = [0u8; 256];
        let r = t.ata_pio_in(&AtaCommand::identify_device(), &mut small);
        assert!(matches!(r, Err(TransportError::BadRequest(_))));
        let mut big = [0u8; 1024];
        let r = t.ata_pio_in(&AtaCommand::read_log_ext(0x04, 0, 2), &mut big);
        assert!(matches!(r, Err(TransportError::BadRequest(_))), "{r:?}");
        let r = t.ata_pio_in(&AtaCommand::read_log_ext(0x04, 0, 0), &mut []);
        assert!(matches!(r, Err(TransportError::BadRequest(_))));
        let mut dev = AtaCommand::identify_device();
        dev.device = 0xa1;
        let r = t.ata_pio_in(&dev, &mut [0u8; 512]);
        assert!(matches!(r, Err(TransportError::BadRequest(_))));
        // NUMD that disagrees with the buffer.
        let c = NvmeAdminCommand::get_log_page(0x02, nvme::NSID_ALL, 512);
        let r = t.nvme_admin(&c, &mut [0u8; 256]);
        assert!(matches!(r, Err(TransportError::BadRequest(_))));
        let c = NvmeAdminCommand::get_log_page(0x01, 0, 8192);
        let r = t.nvme_admin(&c, &mut [0u8; 8192]);
        assert!(matches!(r, Err(TransportError::BadRequest(_))));
        assert_eq!(t.io_count(), 0);
    }
}
