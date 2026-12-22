// SPDX-License-Identifier: GPL-3.0-or-later
//! The copy-protection check of a disc at intake, from standard information
//! only. drivesalvage never decrypts anything and asks the drive for no key:
//! this only tells the batch (and the catalogue) whether a disc says it is
//! protected, so that a library can follow its policy (copy the sectors as
//! they come, or refuse the disc).
//!
//! - DVD: READ DISC STRUCTURE, Media Type 0h, Format Code 01h, the DVD
//!   copyright information (MMC-6 6.22): its Copyright Protection System
//!   Type (CPST) is 00h for none, 01h for CSS/CPPM, 02h for CPRM (the
//!   protection of recordable DVDs); any other nonzero value is another
//!   system. A drive that refuses the command leaves the result unknown.
//! - BD (and as a fallback any disc whose file system is readable): an
//!   `AACS` folder at the root of the UDF (ECMA-167 / OSTA UDF 2.50) or ISO
//!   9660 file system, which AACS-protected discs carry (the AACS
//!   specifications' public "Introduction and Common Cryptographic Elements"
//!   book places its files there). Only directory entries are read (READ
//!   (10), at most [`FS_BUDGET`] sectors).
//! - CD: CSS, CPRM and AACS do not exist on CDs; the result is "not
//!   protected" by these systems.
//!
//! An uncertain result is `unknown` and never blocks a batch.
//!
//! Provenance: original code. MMC-6 (T10/1836-D revision 2g) 6.22 READ DISC
//! STRUCTURE, Format Code 01h; the file systems through this workspace's
//! `drivesalvage-discfs` readers.

use std::io::{self, Read, Seek, SeekFrom};

use drivesalvage_archive::model::{Protection, ProtectionStatus};
use drivesalvage_discfs::{iso9660, udf, BadRanges, DiscImage, EntryKind};
use drivesalvage_transport::{MmcCommand, Transport};

use super::engine::Identity;
use crate::optical::DriveReport;

/// Sectors the file-system look-up may read at most.
pub const FS_BUDGET: u64 = 4096;

/// The name of a Copyright Protection System Type (MMC-6 6.22, format 01h).
pub fn cpst_name(cpst: u8) -> Option<String> {
    match cpst {
        0x00 => None,
        0x01 => Some("CSS/CPPM".into()),
        0x02 => Some("CPRM".into()),
        n => Some(format!("copy-protection system type {n:02X}h")),
    }
}

/// Checks the disc in the drive. Never fails: what cannot be told is
/// [`ProtectionStatus::Unknown`].
pub fn check(dev: &mut dyn Transport, _report: &DriveReport, ident: &Identity) -> Protection {
    match ident.kind {
        "cd" => Protection {
            status: ProtectionStatus::NotProtected,
            system: None,
            how: "a CD: CSS, CPRM and AACS do not exist on CDs".into(),
        },
        "dvd" => dvd(dev),
        _ => match file_system(dev, ident.sectors) {
            Ok(true) => Protection {
                status: ProtectionStatus::Protected,
                system: Some("AACS".into()),
                how: "an AACS folder at the root of the disc's file system".into(),
            },
            Ok(false) => Protection {
                status: ProtectionStatus::NotProtected,
                system: None,
                how: "no AACS folder at the root of the disc's file system".into(),
            },
            Err(e) => Protection {
                status: ProtectionStatus::Unknown,
                system: None,
                how: format!("the file system could not be read for the check ({e})"),
            },
        },
    }
}

/// The DVD copyright information of layer 0.
fn dvd(dev: &mut dyn Transport) -> Protection {
    let mut buf = [0u8; 8];
    match dev.mmc_in(&MmcCommand::read_dvd_copyright(0), &mut buf) {
        Ok(out) if out.transferred >= 5 => parse_dvd_copyright(&buf[..out.transferred]),
        Ok(out) => Protection {
            status: ProtectionStatus::Unknown,
            system: None,
            how: format!(
                "the drive returned {} bytes of copyright information",
                out.transferred
            ),
        },
        Err(e) => Protection {
            status: ProtectionStatus::Unknown,
            system: None,
            how: format!(
                "the drive did not report the DVD copyright information ({})",
                crate::optical::probe::describe(&e)
            ),
        },
    }
}

/// Parses the 8-byte response of READ DISC STRUCTURE format 01h.
pub fn parse_dvd_copyright(b: &[u8]) -> Protection {
    let Some(&cpst) = b.get(4) else {
        return Protection {
            status: ProtectionStatus::Unknown,
            system: None,
            how: "the copyright information was too short".into(),
        };
    };
    let rmi = b.get(5).copied().unwrap_or(0);
    let how = format!(
        "DVD copyright information (READ DISC STRUCTURE format 01h): CPST {cpst:02X}h, region \
         management {rmi:02X}h"
    );
    match cpst_name(cpst) {
        None => Protection {
            status: ProtectionStatus::NotProtected,
            system: None,
            how,
        },
        Some(s) => Protection {
            status: ProtectionStatus::Protected,
            system: Some(s),
            how,
        },
    }
}

/// Whether the root of the UDF or ISO 9660 file system has an `AACS` folder;
/// an error when neither could be read.
fn file_system(dev: &mut dyn Transport, sectors: u64) -> Result<bool, String> {
    let reader = DeviceReader {
        dev,
        size: sectors * 2048,
        pos: 0,
        cache: None,
        budget: FS_BUDGET,
    };
    let mut img = DiscImage::new(reader, 0, BadRanges::new()).map_err(|e| e.to_string())?;
    let has_aacs = |entries: &[drivesalvage_discfs::Entry]| {
        entries.iter().any(|e| {
            e.kind == EntryKind::Directory
                && e.path.trim_end_matches('/').eq_ignore_ascii_case("/AACS")
        })
    };
    if let Some(t) = udf::read_with(&mut img, None, false).and_then(|v| v.tree) {
        return Ok(has_aacs(&t));
    }
    if let Some(t) = iso9660::read(&mut img).and_then(|v| v.best().map(|(_, t)| t.clone())) {
        return Ok(has_aacs(&t));
    }
    Err("no readable UDF or ISO 9660 file system".into())
}

/// A disc as `Read + Seek` through READ (10), 16 sectors at a time, with a
/// read budget.
struct DeviceReader<'d> {
    dev: &'d mut dyn Transport,
    size: u64,
    pos: u64,
    /// (first sector, data) of the last chunk.
    cache: Option<(u64, Vec<u8>)>,
    budget: u64,
}

const CHUNK: u64 = 16;

impl DeviceReader<'_> {
    fn chunk(&mut self, first: u64) -> io::Result<&[u8]> {
        if self.cache.as_ref().is_none_or(|c| c.0 != first) {
            let n = CHUNK.min(self.size / 2048 - first);
            if n > self.budget {
                return Err(io::Error::other("read budget of the check used up"));
            }
            self.budget -= n;
            let lba = u32::try_from(first).map_err(io::Error::other)?;
            let mut buf = vec![0u8; n as usize * 2048];
            self.dev
                .mmc_in(&MmcCommand::read10(lba, n as u16), &mut buf)
                .map_err(|e| io::Error::other(e.to_string()))?;
            self.cache = Some((first, buf));
        }
        Ok(self.cache.as_ref().map_or(&[][..], |c| &c.1[..]))
    }
}

impl Read for DeviceReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.size || out.is_empty() {
            return Ok(0);
        }
        let sector = self.pos / 2048;
        let first = sector - sector % CHUNK;
        let off = (self.pos - first * 2048) as usize;
        let data = self.chunk(first)?;
        let n = out.len().min(data.len().saturating_sub(off));
        out[..n].copy_from_slice(&data[off..off + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for DeviceReader<'_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let p = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => self.size.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        }
        .ok_or_else(|| io::Error::other("seek out of range"))?;
        self.pos = p;
        Ok(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copyright_information() {
        let p = parse_dvd_copyright(&[0, 6, 0, 0, 1, 0xfe, 0, 0]);
        assert_eq!(p.status, ProtectionStatus::Protected);
        assert_eq!(p.system.as_deref(), Some("CSS/CPPM"));
        assert!(
            p.how.contains("CPST 01h") && p.how.contains("FEh"),
            "{}",
            p.how
        );
        assert_eq!(
            parse_dvd_copyright(&[0, 6, 0, 0, 2, 0, 0, 0])
                .system
                .as_deref(),
            Some("CPRM")
        );
        assert_eq!(
            parse_dvd_copyright(&[0, 6, 0, 0, 0, 0, 0, 0]).status,
            ProtectionStatus::NotProtected
        );
        assert_eq!(
            parse_dvd_copyright(&[0, 6, 0, 0]).status,
            ProtectionStatus::Unknown
        );
        assert!(cpst_name(0x0a).unwrap().contains("0Ah"));
        // No wording about circumvention: the texts only describe.
        for c in 0..=255u8 {
            let p = parse_dvd_copyright(&[0, 6, 0, 0, c, c, 0, 0]);
            let t = format!("{} {}", p.line(), p.how).to_lowercase();
            for w in ["decrypt", "crack", "bypass", "circumvent", "key"] {
                assert!(!t.contains(w), "{t}");
            }
        }
    }
}
