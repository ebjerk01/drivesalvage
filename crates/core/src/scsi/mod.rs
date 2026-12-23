// SPDX-License-Identifier: GPL-3.0-or-later
//! Parsers for SCSI data returned by read-only commands: standard INQUIRY and
//! vital product data, READ CAPACITY, LOG SENSE pages, the READ DEFECT DATA
//! header, and the sequential-access (tape) data of SSC.
//!
//! Provenance: written from the public T10 drafts SPC-4 (T10/BSR INCITS 513,
//! revision 37a) clauses 6.6 INQUIRY, 6.7 LOG SENSE, 7.3 log parameters and
//! 7.8 vital product data; SPC-5 for the later additions noted in each module;
//! SBC-3 (T10/BSR INCITS 514, revision 35) 5.16 READ CAPACITY (10), 5.17 READ
//! CAPACITY (16), 5.13 READ DEFECT DATA (10)/(12), 6.4 block device log pages
//! and 6.6 block device VPD pages; SAT-3 (T10/BSR INCITS 517) 12.4.2 ATA
//! Information VPD page; SSC-3 (T10/1611-D revision 05) and SSC-4 for tape
//! (see [`ssc`]); SPC-4 7.4 READ ATTRIBUTE (medium auxiliary memory). No
//! vendor code, firmware or third-party tool source was consulted; sg3_utils
//! and smartmontools were used only as black-box oracles on simulated devices.
//!
//! All multi-byte fields are big-endian. Every parser checks lengths before it
//! reads, never panics on short, truncated or hostile input, and allocates
//! only in proportion to the input buffer.

pub mod capacity;
pub mod inquiry;
pub mod log;
pub mod ssc;
pub mod tapefmt;
pub mod vpd;

pub use capacity::Capacity;
pub use inquiry::StandardInquiry;

/// Big-endian integer of up to 8 bytes at `o..o + n`; 0 when out of range.
pub(crate) fn be(b: &[u8], o: usize, n: usize) -> u64 {
    match b.get(o..o.saturating_add(n)) {
        Some(s) if n <= 8 => s.iter().fold(0u64, |a, &x| (a << 8) | u64::from(x)),
        _ => 0,
    }
}

pub(crate) fn be16(b: &[u8], o: usize) -> u16 {
    be(b, o, 2) as u16
}

pub(crate) fn be32(b: &[u8], o: usize) -> u32 {
    be(b, o, 4) as u32
}

pub(crate) fn be64(b: &[u8], o: usize) -> u64 {
    be(b, o, 8)
}

/// ASCII field `o..o + n` (clamped to the buffer), trimmed, with
/// non-printable bytes escaped.
pub(crate) fn ascii(b: &[u8], o: usize, n: usize) -> String {
    let end = o.saturating_add(n).min(b.len());
    let start = o.min(end);
    crate::parse::printable(&b[start..end])
}

/// Lower-case hex of `b`.
pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// SPC-4 Table 140 (peripheral device type).
pub fn peripheral_type_name(pdt: u8) -> &'static str {
    match pdt & 0x1f {
        0x00 => "direct access block device (disk)",
        0x01 => "sequential access device (tape)",
        0x02 => "printer",
        0x03 => "processor",
        0x04 => "write-once device",
        0x05 => "CD/DVD/BD device",
        0x07 => "optical memory device",
        0x08 => "media changer",
        0x0c => "storage array controller",
        0x0d => "enclosure services device",
        0x0e => "simplified direct access device",
        0x0f => "optical card reader/writer",
        0x11 => "object-based storage device",
        0x12 => "automation/drive interface",
        0x14 => "host managed zoned block device",
        0x1e => "well known logical unit",
        0x1f => "unknown or no device type",
        _ => "reserved device type",
    }
}

/// SPC-4 6.4.2 VERSION field: the standard the device claims.
pub fn version_name(v: u8) -> &'static str {
    match v {
        0x00 => "no standard claimed",
        0x01 | 0x02 => "SCSI-2 or earlier",
        0x03 => "SPC (SCSI-3)",
        0x04 => "SPC-2",
        0x05 => "SPC-3",
        0x06 => "SPC-4",
        0x07 => "SPC-5",
        _ => "unknown",
    }
}

/// SPC-4 Table 47 (sense keys).
pub fn sense_key_name(k: u8) -> &'static str {
    match k & 0x0f {
        0x0 => "NO SENSE",
        0x1 => "RECOVERED ERROR",
        0x2 => "NOT READY",
        0x3 => "MEDIUM ERROR",
        0x4 => "HARDWARE ERROR",
        0x5 => "ILLEGAL REQUEST",
        0x6 => "UNIT ATTENTION",
        0x7 => "DATA PROTECT",
        0x8 => "BLANK CHECK",
        0x9 => "VENDOR SPECIFIC",
        0xa => "COPY ABORTED",
        0xb => "ABORTED COMMAND",
        0xd => "VOLUME OVERFLOW",
        0xe => "MISCOMPARE",
        _ => "reserved",
    }
}

/// Short descriptions of the additional sense codes a disk or tape recovery
/// meets most (SPC-4 Annex D, D.2). `None` for codes not in the table.
pub fn asc_text(asc: u8, ascq: u8) -> Option<&'static str> {
    Some(match (asc, ascq) {
        (0x00, 0x00) => "no additional sense information",
        (0x00, 0x01) => "filemark detected",
        (0x00, 0x02) => "end-of-partition/medium detected",
        (0x00, 0x04) => "beginning-of-partition/medium detected",
        (0x00, 0x05) => "end-of-data detected",
        (0x00, 0x16) => "operation in progress",
        (0x03, 0x00) => "peripheral device write fault",
        (0x04, 0x00) => "logical unit not ready, cause not reportable",
        (0x04, 0x01) => "logical unit is in process of becoming ready",
        (0x04, 0x02) => "logical unit not ready, initializing command required",
        (0x04, 0x03) => "logical unit not ready, manual intervention required",
        (0x0c, _) => "write error",
        (0x11, 0x01) => "read retries exhausted",
        (0x11, 0x02) => "error too long to correct",
        (0x11, 0x04) => "unrecovered read error, auto reallocate failed",
        (0x11, 0x0b) => "unrecovered read error, recommend reassignment",
        (0x11, 0x0c) => "unrecovered read error, recommend rewrite the data",
        (0x11, _) => "unrecovered read error",
        (0x14, 0x00) => "recorded entity not found",
        (0x14, 0x01) => "record not found",
        (0x14, 0x03) => "end-of-data not found",
        (0x15, _) => "positioning error",
        (0x17, _) => "recovered data with retries or without error correction",
        (0x18, _) => "recovered data with error correction applied",
        (0x1c, 0x00) => "defect list not found",
        (0x1c, 0x01) => "primary defect list not found",
        (0x1c, 0x02) => "grown defect list not found",
        (0x20, 0x00) => "invalid command operation code",
        (0x21, 0x00) => "logical block address out of range",
        (0x24, 0x00) => "invalid field in CDB",
        (0x25, 0x00) => "logical unit not supported",
        (0x26, _) => "invalid field in parameter list",
        (0x27, _) => "write protected",
        (0x28, 0x00) => "not ready to ready change, medium may have changed",
        (0x29, 0x01) => "power on occurred",
        (0x29, 0x02) => "SCSI bus reset occurred",
        (0x29, 0x03) => "bus device reset function occurred",
        (0x29, 0x07) => "I_T nexus loss occurred",
        (0x29, _) => "power on, reset, or bus device reset occurred",
        (0x2a, 0x01) => "mode parameters changed",
        (0x2a, 0x09) => "capacity data has changed",
        (0x2a, _) => "parameters changed",
        (0x30, 0x00) => "incompatible medium installed",
        (0x30, 0x01) => "cannot read medium, unknown format",
        (0x30, 0x02) => "cannot read medium, incompatible format",
        (0x31, 0x00) => "medium format corrupted",
        (0x32, 0x00) => "no defect spare location available",
        (0x3a, _) => "medium not present",
        (0x3b, 0x00) => "sequential positioning error",
        (0x3f, 0x0e) => "reported LUNs data has changed",
        (0x3f, _) => "target operating conditions have changed",
        (0x40, _) | (0x44, 0x00) => "internal target failure",
        (0x47, _) => "SCSI parity or CRC error on the bus",
        (0x48, 0x00) => "initiator detected error message received",
        (0x4b, _) => "data phase error",
        (0x4e, 0x00) => "overlapped commands attempted",
        (0x50, _) => "write append error",
        (0x51, _) => "erase failure",
        (0x52, 0x00) => "cartridge fault",
        (0x53, 0x00) => "media load or eject failed",
        (0x5d, 0xff) => "failure prediction threshold exceeded (false, a test)",
        (0x5d, _) => "failure prediction threshold exceeded",
        (0x5e, _) => "low power condition",
        _ => return None,
    })
}

#[cfg(test)]
pub(crate) mod fuzz {
    /// Deterministic xorshift64* generator for the bounded fuzz loops.
    pub struct Rng(pub u64);

    impl Rng {
        pub fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }

        pub fn below(&mut self, n: usize) -> usize {
            (self.next() % n.max(1) as u64) as usize
        }
    }

    /// Feeds `parse` every truncation of `good`, `rounds` random bit-flipped
    /// copies, `rounds` random buffers (lengths 0..600) and a copy with every
    /// byte's high nibble set (declared lengths far beyond the buffer). The
    /// parser must not panic; what it returns does not matter.
    pub fn run(good: &[u8], rounds: usize, parse: &mut dyn FnMut(&[u8])) {
        for n in 0..=good.len() {
            parse(&good[..n]);
        }
        let hostile: Vec<u8> = good.iter().map(|x| x | 0xf0).collect();
        parse(&hostile);
        let mut r = Rng(0x9e37_79b9_7f4a_7c15 ^ good.len() as u64);
        for _ in 0..rounds {
            let mut b = good.to_vec();
            for _ in 0..1 + r.below(8) {
                if b.is_empty() {
                    break;
                }
                let i = r.below(b.len());
                b[i] ^= 1 << r.below(8);
            }
            parse(&b);
            let mut junk = vec![0u8; r.below(600)];
            for x in &mut junk {
                *x = r.next() as u8;
            }
            parse(&junk);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers_are_bounded() {
        assert_eq!(be(&[1, 2, 3], 1, 2), 0x0203);
        assert_eq!(be(&[1, 2, 3], 2, 2), 0);
        assert_eq!(be(&[1, 2, 3], usize::MAX, 2), 0);
        assert_eq!(ascii(b"  AB  ", 0, 100), "AB");
        assert_eq!(ascii(b"AB", 5, 3), "");
        assert_eq!(hex(&[0xab, 1]), "ab01");
    }

    #[test]
    fn names() {
        assert!(peripheral_type_name(0).contains("disk"));
        assert!(peripheral_type_name(1).contains("tape"));
        assert_eq!(version_name(6), "SPC-4");
        assert_eq!(sense_key_name(3), "MEDIUM ERROR");
        assert_eq!(asc_text(0x11, 0), Some("unrecovered read error"));
        assert_eq!(asc_text(0x29, 0x02), Some("SCSI bus reset occurred"));
        assert_eq!(asc_text(0xf0, 0xf0), None);
    }
}
