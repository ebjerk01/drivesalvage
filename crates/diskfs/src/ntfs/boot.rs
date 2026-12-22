// SPDX-License-Identifier: GPL-3.0-or-later
//! The NTFS boot sector (BIOS parameter block) and its backup copy.
//!
//! Provenance: written from public format documentation only: the Linux-NTFS
//! project's "NTFS Documentation" (R. Russon, Y. Fledel), chapter "$Boot";
//! J. Metz, "New Technologies File System (NTFS)" (libyal documentation,
//! section "Volume header"); B. Carrier, *File System Forensic Analysis*
//! (2005), ch. 13; Microsoft Learn "NTFS overview" (cluster sizes). No file
//! system implementation was read.
//!
//! Layout (little-endian): `NTFS    ` at byte 3; bytes per sector (u16) at
//! 0x0B; sectors per cluster (u8) at 0x0D, values above 0x80 meaning
//! 2^(256 - value); total sectors (u64) at 0x28; the first clusters of $MFT
//! (0x30) and $MFTMirr (0x38); the file record segment size (0x40) and index
//! record size (0x44), each a signed byte: positive = clusters, negative =
//! 2^-value bytes; the volume serial number (u64) at 0x48; `55 AA` at 0x1FE.
//! Windows keeps a copy of the boot sector in the last sector of the
//! partition, just after the `total sectors` the boot sector counts.

use crate::ntfs::util::{le16, le64};

/// What the boot sector says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Boot {
    /// Bytes per sector.
    pub sector: u64,
    /// Bytes per cluster.
    pub cluster: u64,
    /// Sectors in the volume (not counting the backup boot sector).
    pub total_sectors: u64,
    /// First cluster of $MFT.
    pub mft_lcn: u64,
    /// First cluster of $MFTMirr.
    pub mirr_lcn: u64,
    /// Bytes per MFT record (file record segment).
    pub record: u64,
    /// Bytes per directory index record.
    pub index: u64,
    /// Volume serial number.
    pub serial: u64,
}

impl Boot {
    /// Clusters in the volume.
    pub fn clusters(&self) -> u64 {
        self.total_sectors.saturating_mul(self.sector) / self.cluster
    }

    /// Volume size in bytes.
    pub fn size(&self) -> u64 {
        self.total_sectors.saturating_mul(self.sector)
    }
}

fn size_field(v: u8, cluster: u64) -> Option<u64> {
    let s = v as i8;
    if s > 0 {
        cluster.checked_mul(s as u64)
    } else if (-31..0).contains(&s) {
        Some(1u64 << (-s) as u32)
    } else {
        None
    }
}

/// Parse and sanity-check a boot sector (at least 512 bytes).
pub fn parse(b: &[u8]) -> Option<Boot> {
    if b.len() < 512 || &b[3..11] != b"NTFS    " {
        return None;
    }
    let sector = u64::from(le16(b, 0x0B)?);
    if !matches!(sector, 256 | 512 | 1024 | 2048 | 4096) {
        return None;
    }
    let spc = b[0x0D];
    let spc = match spc {
        0 => return None,
        1..=0x80 if spc.is_power_of_two() => u64::from(spc),
        0x81..=0xFF if 256 - u32::from(spc) <= 12 => 1u64 << (256 - u32::from(spc)),
        _ => return None,
    };
    let cluster = sector * spc;
    if cluster > 2 << 20 {
        return None;
    }
    let total_sectors = le64(b, 0x28)?;
    let mft_lcn = le64(b, 0x30)?;
    let mirr_lcn = le64(b, 0x38)?;
    let record = size_field(b[0x40], cluster)?;
    let index = size_field(b[0x44], cluster)?;
    let clusters = total_sectors.checked_mul(sector)? / cluster;
    let rec_ok = record.is_power_of_two() && (256..=65536).contains(&record);
    let idx_ok = index.is_power_of_two() && (256..=1 << 20).contains(&index);
    if total_sectors == 0 || !rec_ok || !idx_ok || mft_lcn >= clusters || mirr_lcn >= clusters {
        return None;
    }
    Some(Boot {
        sector,
        cluster,
        total_sectors,
        mft_lcn,
        mirr_lcn,
        record,
        index,
        serial: le64(b, 0x48)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn sample() -> Vec<u8> {
        let mut b = vec![0u8; 512];
        b[3..11].copy_from_slice(b"NTFS    ");
        b[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
        b[0x0D] = 8;
        b[0x28..0x30].copy_from_slice(&20479u64.to_le_bytes());
        b[0x30..0x38].copy_from_slice(&4u64.to_le_bytes());
        b[0x38..0x40].copy_from_slice(&2u64.to_le_bytes());
        b[0x40] = 0xF6; // 2^10
        b[0x44] = 1;
        b[0x48..0x50].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
        b[0x1FE] = 0x55;
        b[0x1FF] = 0xAA;
        b
    }

    #[test]
    fn parses_and_rejects() {
        let b = sample();
        let p = parse(&b).unwrap();
        assert_eq!(p.cluster, 4096);
        assert_eq!(p.record, 1024);
        assert_eq!(p.index, 4096);
        assert_eq!(p.clusters(), 20479 * 512 / 4096);
        let mut c = b.clone();
        c[0x0D] = 3;
        assert!(parse(&c).is_none());
        let mut c = b.clone();
        c[0x0D] = 0xF4; // 2^12 sectors = 2 MiB clusters
        assert_eq!(parse(&c).map(|p| p.cluster), None, "MFT LCN past the end");
        let mut c = b.clone();
        c[0x40] = 0x80;
        assert!(parse(&c).is_none());
        assert!(parse(&b[..100]).is_none());
    }
}
