// SPDX-License-Identifier: GPL-3.0-or-later
//! UDF file entries and allocation descriptors.
//!
//! # Provenance
//!
//! Written from ECMA-167 3rd edition and OSTA UDF 2.60:
//! - 4/14.6 ICB tag (strategy type, file type, flags bits 0-2 = allocation
//!   descriptor type: 0 short_ad, 1 long_ad, 2 ext_ad, 3 data embedded in the
//!   entry), 4/14.6.2 strategy 4 (UDF 2.3.5: the only strategy UDF writes besides
//!   4096), 4/14.6.6 file types;
//! - 4/14.9 File Entry and 4/14.17 Extended File Entry field positions;
//! - 4/14.14.1 short_ad, 4/14.14.2 long_ad, 4/14.14.3 ext_ad; 4/14.14.1.1 extent
//!   types (0 recorded, 1 allocated not recorded, 2 not allocated, 3 next extent
//!   of allocation descriptors); 4/12 an extent length of 0 ends the list;
//! - 4/14.5 Allocation Extent Descriptor;
//! - 4/14.9.5 permissions; UDF 3.3.3.3 (permission bits).
//!
//! No UDF implementation's source code was read.

use std::io::{Read, Seek};

use crate::bytes::{le16, le32, le64, slice, u8_at};
use crate::image::DiscImage;
use crate::report::Extent;

use super::desc::{check_tag, timestamp, TagError, TAG_AED, TAG_EFE, TAG_FE, TAG_IE};
use super::part::Partitions;

/// Most continuation (AED) blocks followed for one file.
const MAX_AED: usize = 4096;
/// Most extents for one file.
const MAX_EXTENTS: usize = 1 << 20;

/// File type: directory (4/14.6.6).
pub(crate) const FT_DIR: u8 = 4;
/// File type: random-access byte sequence.
pub(crate) const FT_FILE: u8 = 5;
/// File type: symbolic link.
pub(crate) const FT_SYMLINK: u8 = 12;
/// File type: VAT (UDF 2.00+, 2.2.11).
pub(crate) const FT_VAT: u8 = 248;
/// File type: real-time file (UDF 2.01+).
pub(crate) const FT_REALTIME: u8 = 249;

/// A parsed (extended) file entry.
#[derive(Debug, Clone)]
pub(crate) struct Icb {
    pub file_type: u8,
    pub ad_type: u8,
    pub info_len: u64,
    pub perms: u32,
    pub mtime: Option<String>,
    pub tag_location: u32,
    pub ad_off: usize,
    pub ad_len: usize,
    pub raw: Vec<u8>,
}

impl Icb {
    /// POSIX permission bits from the ECMA-167 permissions (4/14.9.5).
    pub fn posix_mode(&self) -> u32 {
        let p = self.perms;
        let ty = match self.file_type {
            FT_DIR => 0o040000,
            FT_SYMLINK => 0o120000,
            _ => 0o100000,
        };
        ty | ((p >> 10) & 7) << 6 | ((p >> 5) & 7) << 3 | (p & 7)
    }

    /// The allocation descriptor area.
    pub fn ads(&self) -> &[u8] {
        slice(&self.raw, self.ad_off, self.ad_len).unwrap_or(&[])
    }
}

/// Parse a File Entry or Extended File Entry from one logical block.
pub(crate) fn parse_icb(b: &[u8]) -> Result<Icb, String> {
    let tag = match check_tag(b, &[TAG_FE, TAG_EFE]) {
        Ok(t) => t,
        Err(TagError::Absent(TAG_IE)) => {
            return Err("indirect entry (ICB strategy 4096) is not supported".into())
        }
        Err(TagError::Absent(0)) => return Err("blank block where a file entry should be".into()),
        Err(TagError::Absent(id)) => return Err(format!("tag {id} where a file entry should be")),
        Err(TagError::Corrupt(m)) => return Err(format!("file entry is damaged: {m}")),
    };
    let efe = tag.id == TAG_EFE;
    let bad = || "file entry is truncated".to_string();
    let strategy = le16(b, 16 + 4).ok_or_else(bad)?;
    let file_type = u8_at(b, 16 + 11).ok_or_else(bad)?;
    let flags = le16(b, 16 + 18).ok_or_else(bad)?;
    if strategy != 4 {
        return Err(format!("ICB strategy {strategy} is not supported (only 4)"));
    }
    let (mtime_off, lea_off, base) = if efe { (92, 208, 216) } else { (84, 168, 176) };
    let l_ea = le32(b, lea_off).ok_or_else(bad)? as usize;
    let l_ad = le32(b, lea_off + 4).ok_or_else(bad)? as usize;
    let ad_off = base + l_ea;
    if ad_off.checked_add(l_ad).is_none_or(|e| e > b.len()) {
        return Err(format!(
            "file entry claims {l_ea} bytes of extended attributes and {l_ad} of allocation \
             descriptors, more than the block holds"
        ));
    }
    Ok(Icb {
        file_type,
        ad_type: (flags & 7) as u8,
        info_len: le64(b, 56).ok_or_else(bad)?,
        perms: le32(b, 44).ok_or_else(bad)?,
        mtime: slice(b, mtime_off, 12).and_then(timestamp),
        tag_location: tag.location,
        ad_off,
        ad_len: l_ad,
        raw: b.to_vec(),
    })
}

/// A file's extents and remarks.
#[derive(Debug, Clone, Default)]
pub(crate) struct FileMap {
    pub extents: Vec<Extent>,
    pub notes: Vec<String>,
}

/// Resolve the allocation descriptors of `icb`, which was read from partition
/// reference `icb_pref` and whose block starts at disc position `icb_abs`.
pub(crate) fn file_map<R: Read + Seek>(
    img: &mut DiscImage<R>,
    parts: &Partitions,
    icb: &Icb,
    icb_pref: u16,
    icb_abs: u64,
) -> Result<FileMap, String> {
    let mut fm = FileMap::default();
    let size = icb.info_len;
    if icb.ad_type == 3 {
        let n = size.min(icb.ad_len as u64);
        if n < size {
            return Err(format!(
                "embedded data holds {} bytes but the file is {size}",
                icb.ad_len
            ));
        }
        if n > 0 {
            fm.extents
                .push(Extent::embedded(0, icb_abs + icb.ad_off as u64, n));
        }
        fm.notes.push("data embedded in the file entry".into());
        return Ok(fm);
    }
    let ad_size = match icb.ad_type {
        0 => 8,
        1 => 16,
        2 => 20,
        t => return Err(format!("allocation descriptor type {t} is invalid")),
    };
    let mut area = icb.ads().to_vec();
    let mut file_off = 0u64;
    let mut hops = 0;
    let mut beyond = false;
    'areas: loop {
        let mut o = 0;
        while o + ad_size <= area.len() {
            let a = &area[o..o + ad_size];
            o += ad_size;
            let raw_len = le32(a, 0).unwrap_or(0);
            let len = u64::from(raw_len & 0x3FFF_FFFF);
            let typ = raw_len >> 30;
            let (lbn, pref, recorded) = match ad_size {
                8 => (le32(a, 4).unwrap_or(0), icb_pref, len),
                16 => (le32(a, 4).unwrap_or(0), le16(a, 8).unwrap_or(0), len),
                _ => (
                    le32(a, 12).unwrap_or(0),
                    le16(a, 16).unwrap_or(0),
                    u64::from(le32(a, 4).unwrap_or(0) & 0x3FFF_FFFF).min(len),
                ),
            };
            if len == 0 {
                break 'areas;
            }
            if typ == 3 {
                hops += 1;
                if hops > MAX_AED {
                    return Err("too many allocation extent descriptors (loop?)".into());
                }
                let (b, _) = parts
                    .read(img, pref, lbn, len.min(parts.bs))
                    .map_err(|e| format!("allocation descriptor continuation {e}"))?;
                check_tag(&b, &[TAG_AED])
                    .map_err(|e| format!("allocation descriptor continuation: {e}"))?;
                let l_ad = le32(&b, 20).unwrap_or(0) as usize;
                area = slice(&b, 24, l_ad)
                    .ok_or("allocation extent descriptor length exceeds its block")?
                    .to_vec();
                continue 'areas;
            }
            if file_off >= size {
                beyond = true;
                continue;
            }
            if fm.extents.len() >= MAX_EXTENTS {
                return Err("file has too many extents".into());
            }
            let n = len.min(size - file_off);
            if typ == 0 {
                let rec = recorded.min(n);
                let runs = parts.locate(pref, lbn, rec)?;
                let mut acc = 0;
                for (abs, l) in runs {
                    fm.extents.push(Extent::data(file_off + acc, abs, l));
                    acc += l;
                }
                if rec < n {
                    fm.extents.push(Extent::sparse(file_off + rec, n - rec));
                }
            } else {
                fm.extents.push(Extent::sparse(file_off, n));
            }
            file_off += n;
        }
        break;
    }
    if file_off < size {
        return Err(format!(
            "allocation descriptors cover {file_off} of {size} bytes"
        ));
    }
    if beyond {
        fm.notes
            .push("extents past the end of the file (preallocated) ignored".into());
    }
    if fm
        .extents
        .iter()
        .any(|x| x.kind == crate::report::ExtentKind::Sparse)
    {
        fm.notes
            .push("sparse (unrecorded extents read as zeros)".into());
    }
    Ok(fm)
}
