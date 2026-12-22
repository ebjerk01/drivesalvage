// SPDX-License-Identifier: GPL-3.0-or-later
//! MFT file record segments, update sequence arrays (fixups), attributes and
//! data runs.
//!
//! Provenance: written from public format documentation only: the Linux-NTFS
//! project's "NTFS Documentation" (R. Russon, Y. Fledel), chapters "FILE
//! record", "Attribute header", "Data runs", "$ATTRIBUTE_LIST",
//! "$FILE_NAME", "$STANDARD_INFORMATION", "$REPARSE_POINT" and "Fixup";
//! J. Metz, "New Technologies File System (NTFS)" (libyal documentation,
//! sections "MFT entry", "Fix-up values", "MFT attribute", "Data runs");
//! Microsoft Learn: "Master File Table (Local File Systems)", "FILE_RECORD_SEGMENT_HEADER
//! structure", "ATTRIBUTE_RECORD_HEADER structure", "MULTI_SECTOR_HEADER
//! structure", "Reparse Point Tags", "File Attribute Constants"; B. Carrier,
//! *File System Forensic Analysis* (2005), ch. 13. No file system
//! implementation was read.
//!
//! A record starts with `FILE`, the offset and count of its update sequence
//! array (USA) at 4 and 6, the sequence number at 0x10, the hard-link count
//! at 0x12, the first attribute's offset at 0x14, the flags (1 = in use,
//! 2 = directory) at 0x16, the used and allocated sizes at 0x18/0x1C, the base
//! record reference at 0x20 and, from NTFS 3.1, its own number at 0x2C. The
//! last two bytes of every 512-byte stride hold the update sequence number
//! (the USA's first word); the real bytes are in the USA. A stride whose last
//! word does not match was not written with the rest: a torn record.

use crate::ntfs::util::{le16, le32, le64, utf16};

/// Attribute types (Linux-NTFS documentation, "$AttrDef").
pub mod ty {
    /// $STANDARD_INFORMATION.
    pub const STANDARD_INFORMATION: u32 = 0x10;
    /// $ATTRIBUTE_LIST.
    pub const ATTRIBUTE_LIST: u32 = 0x20;
    /// $FILE_NAME.
    pub const FILE_NAME: u32 = 0x30;
    /// $VOLUME_NAME.
    pub const VOLUME_NAME: u32 = 0x60;
    /// $VOLUME_INFORMATION.
    pub const VOLUME_INFORMATION: u32 = 0x70;
    /// $DATA.
    pub const DATA: u32 = 0x80;
    /// $INDEX_ROOT.
    pub const INDEX_ROOT: u32 = 0x90;
    /// $INDEX_ALLOCATION.
    pub const INDEX_ALLOCATION: u32 = 0xA0;
    /// $BITMAP.
    pub const BITMAP: u32 = 0xB0;
    /// $REPARSE_POINT.
    pub const REPARSE_POINT: u32 = 0xC0;
    /// End marker.
    pub const END: u32 = 0xFFFF_FFFF;
}

/// Attribute flags.
pub const ATTR_COMPRESSED: u16 = 0x00FF;
/// Encrypted attribute.
pub const ATTR_ENCRYPTED: u16 = 0x4000;
/// Sparse attribute.
pub const ATTR_SPARSE: u16 = 0x8000;

/// Record header flag: in use.
pub const REC_IN_USE: u16 = 1;
/// Record header flag: a directory (has a file name index).
pub const REC_DIRECTORY: u16 = 2;

/// Most attributes accepted in one record (a 64 KiB record holds fewer).
const MAX_ATTRS: usize = 4096;
/// Most runs accepted in one mapping-pairs array.
const MAX_RUNS: usize = 1 << 20;

/// Low 48 bits of an MFT reference: the record number.
pub fn ref_num(r: u64) -> u64 {
    r & 0xFFFF_FFFF_FFFF
}

/// High 16 bits of an MFT reference: the sequence number.
pub fn ref_seq(r: u64) -> u16 {
    (r >> 48) as u16
}

/// Why a record buffer is not a usable record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecError {
    /// Not `FILE` (never written, or overwritten).
    NoSignature,
    /// `BAAD`: Windows marked it bad during a multi-sector transfer.
    Baad,
    /// Header fields out of range.
    BadHeader,
}

/// Apply the update sequence array of a multi-sector structure (`FILE` or
/// `INDX`) in place. Returns `Ok(true)` when every stride matched, `Ok(false)`
/// when some did not (a torn write: the bytes are still replaced).
pub fn fixup(b: &mut [u8]) -> Result<bool, RecError> {
    let off = usize::from(le16(b, 4).ok_or(RecError::BadHeader)?);
    let cnt = usize::from(le16(b, 6).ok_or(RecError::BadHeader)?);
    if cnt < 2 || off < 8 || !off.is_multiple_of(2) || off + 2 * cnt > b.len() {
        return Err(RecError::BadHeader);
    }
    let strides = cnt - 1;
    if !b.len().is_multiple_of(strides) {
        return Err(RecError::BadHeader);
    }
    let stride = b.len() / strides;
    if stride < 256 || !stride.is_multiple_of(2) || off + 2 * cnt > stride {
        return Err(RecError::BadHeader);
    }
    let usn = [b[off], b[off + 1]];
    let mut ok = true;
    for i in 0..strides {
        let e = (i + 1) * stride - 2;
        if b[e..e + 2] != usn {
            ok = false;
        }
        let s = off + 2 + 2 * i;
        let v = [b[s], b[s + 1]];
        b[e..e + 2].copy_from_slice(&v);
    }
    Ok(ok)
}

/// One run of clusters: `len` clusters from `vcn`, at `lcn` (None = sparse).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    /// First virtual cluster (within the attribute).
    pub vcn: u64,
    /// Clusters.
    pub len: u64,
    /// First logical cluster on the volume; `None` for a sparse run.
    pub lcn: Option<u64>,
}

/// Decode a mapping-pairs array starting at `start_vcn`. Each run is a header
/// byte (low nibble: bytes of the length, high nibble: bytes of the signed
/// LCN delta, 0 = sparse), the length and the delta; a 0 byte ends the list.
/// `clusters` bounds the LCNs. Returns the runs and whether the list was
/// well formed (on a bad run, the runs before it).
pub fn decode_runs(b: &[u8], start_vcn: u64, clusters: u64) -> (Vec<Run>, bool) {
    let mut out = Vec::new();
    let mut p = 0usize;
    let mut vcn = start_vcn;
    let mut lcn: i64 = 0;
    loop {
        let Some(&h) = b.get(p) else {
            return (out, false);
        };
        if h == 0 {
            return (out, true);
        }
        let ln = usize::from(h & 0x0F);
        let on = usize::from(h >> 4);
        if ln == 0 || ln > 8 || on > 8 || p + 1 + ln + on > b.len() || out.len() >= MAX_RUNS {
            return (out, false);
        }
        let mut len = 0u64;
        for i in 0..ln {
            len |= u64::from(b[p + 1 + i]) << (8 * i);
        }
        let run_lcn = if on == 0 {
            None
        } else {
            let mut d = 0u64;
            for i in 0..on {
                d |= u64::from(b[p + 1 + ln + i]) << (8 * i);
            }
            // Sign-extend.
            let shift = 64 - 8 * on as u32;
            let d = if shift == 0 {
                d as i64
            } else {
                ((d << shift) as i64) >> shift
            };
            lcn = match lcn.checked_add(d) {
                Some(v) => v,
                None => return (out, false),
            };
            if lcn < 0 || (lcn as u64).saturating_add(len) > clusters {
                return (out, false);
            }
            Some(lcn as u64)
        };
        if len == 0 || len > clusters.max(1) * 64 {
            return (out, false);
        }
        out.push(Run {
            vcn,
            len,
            lcn: run_lcn,
        });
        vcn = match vcn.checked_add(len) {
            Some(v) => v,
            None => return (out, false),
        };
        p += 1 + ln + on;
    }
}

/// A non-resident attribute's header fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NonResident {
    /// First VCN this fragment maps.
    pub start_vcn: u64,
    /// Last VCN this fragment maps.
    pub last_vcn: u64,
    /// log2 of the compression unit in clusters (0 = not compressed).
    pub comp_unit: u8,
    /// Allocated bytes (valid in the fragment with `start_vcn` 0).
    pub alloc: u64,
    /// Data size in bytes.
    pub size: u64,
    /// Initialized size in bytes (bytes beyond read as zeros).
    pub init: u64,
    /// The runs.
    pub runs: Vec<Run>,
    /// Whether the mapping pairs decoded cleanly.
    pub runs_ok: bool,
}

/// An attribute's value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Body {
    /// In the record: the bytes (kept only for the types we read) and their
    /// length and position within the record.
    Resident {
        /// Value bytes (empty for types this reader does not use).
        value: Vec<u8>,
        /// Value length.
        len: u64,
        /// Offset of the value within the record.
        at: u64,
    },
    /// In clusters.
    NonResident(NonResident),
}

/// One attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attr {
    /// Type code.
    pub ty: u32,
    /// Name (empty for unnamed).
    pub name: String,
    /// Flags (compressed, encrypted, sparse).
    pub flags: u16,
    /// Attribute id within its record.
    pub id: u16,
    /// The value.
    pub body: Body,
}

impl Attr {
    /// The resident value, if resident.
    pub fn value(&self) -> Option<&[u8]> {
        match &self.body {
            Body::Resident { value, .. } => Some(value),
            Body::NonResident(_) => None,
        }
    }
}

/// A parsed MFT record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// Sequence number.
    pub seq: u16,
    /// Hard links.
    pub links: u16,
    /// Header flags.
    pub flags: u16,
    /// Base record reference (0 for a base record).
    pub base: u64,
    /// Its own number, when the header records it (NTFS 3.1).
    pub number: Option<u64>,
    /// Some 512-byte stride failed its update-sequence check.
    pub torn: bool,
    /// The attribute list ended early (garbage inside the record).
    pub truncated: bool,
    /// Attributes in record order.
    pub attrs: Vec<Attr>,
}

impl Record {
    /// In use.
    pub fn in_use(&self) -> bool {
        self.flags & REC_IN_USE != 0
    }

    /// Marked as a directory.
    pub fn is_dir(&self) -> bool {
        self.flags & REC_DIRECTORY != 0
    }
}

/// Whether attribute values of this type are kept in memory.
fn keep_value(t: u32) -> bool {
    matches!(
        t,
        ty::STANDARD_INFORMATION
            | ty::ATTRIBUTE_LIST
            | ty::FILE_NAME
            | ty::DATA
            | ty::VOLUME_NAME
            | ty::VOLUME_INFORMATION
            | ty::INDEX_ROOT
            | ty::BITMAP
            | ty::REPARSE_POINT
    )
}

/// Parse a record buffer (exactly one record), applying its fixups.
/// `clusters` bounds data runs.
pub fn parse(b: &mut [u8], clusters: u64) -> Result<Record, RecError> {
    match b.get(0..4) {
        Some(b"FILE") => {}
        Some(b"BAAD") => return Err(RecError::Baad),
        _ => return Err(RecError::NoSignature),
    }
    let torn = !fixup(b)?;
    let usa_off = le16(b, 4).ok_or(RecError::BadHeader)?;
    let first = usize::from(le16(b, 0x14).ok_or(RecError::BadHeader)?);
    let used = le32(b, 0x18).ok_or(RecError::BadHeader)? as usize;
    let flags = le16(b, 0x16).ok_or(RecError::BadHeader)?;
    if first < 0x2A || first >= b.len() || used > b.len() {
        return Err(RecError::BadHeader);
    }
    let number = if usa_off >= 0x30 {
        le32(b, 0x2C).map(u64::from)
    } else {
        None
    };
    let mut rec = Record {
        seq: le16(b, 0x10).ok_or(RecError::BadHeader)?,
        links: le16(b, 0x12).ok_or(RecError::BadHeader)?,
        flags,
        base: le64(b, 0x20).ok_or(RecError::BadHeader)?,
        number,
        torn,
        truncated: false,
        attrs: Vec::new(),
    };
    // Attributes end at the END marker; `used` bounds them unless it is
    // garbage (deleted records keep their old value).
    let limit = if used >= first + 4 { used } else { b.len() };
    let mut p = first;
    loop {
        let Some(t) = le32(b, p) else {
            rec.truncated = true;
            break;
        };
        if t == ty::END {
            break;
        }
        let len = le32(b, p + 4).unwrap_or(0) as usize;
        if len < 0x18 || !len.is_multiple_of(8) || p + len > limit || rec.attrs.len() >= MAX_ATTRS {
            rec.truncated = true;
            break;
        }
        match parse_attr(&b[p..p + len], p as u64, clusters) {
            Some(a) => rec.attrs.push(a),
            None => {
                rec.truncated = true;
                break;
            }
        }
        p += len;
    }
    Ok(rec)
}

/// One attribute record (`a` is exactly its bytes, at record offset `at`).
fn parse_attr(a: &[u8], at: u64, clusters: u64) -> Option<Attr> {
    let t = le32(a, 0)?;
    let nonres = *a.get(8)?;
    let name_len = usize::from(*a.get(9)?);
    let name_off = usize::from(le16(a, 0x0A)?);
    let flags = le16(a, 0x0C)?;
    let id = le16(a, 0x0E)?;
    let name = if name_len == 0 {
        String::new()
    } else {
        utf16(a, name_off, name_len)?
    };
    let body = match nonres {
        0 => {
            let vlen = le32(a, 0x10)? as usize;
            let voff = usize::from(le16(a, 0x14)?);
            let v = a.get(voff..voff.checked_add(vlen)?)?;
            Body::Resident {
                value: if keep_value(t) {
                    v.to_vec()
                } else {
                    Vec::new()
                },
                len: vlen as u64,
                at: at + voff as u64,
            }
        }
        1 => {
            let start_vcn = le64(a, 0x10)?;
            let last_vcn = le64(a, 0x18)?;
            let mp = usize::from(le16(a, 0x20)?);
            let comp_unit = (le16(a, 0x22)? & 0xFF) as u8;
            let (runs, runs_ok) = decode_runs(a.get(mp..)?, start_vcn, clusters);
            Body::NonResident(NonResident {
                start_vcn,
                last_vcn,
                comp_unit,
                alloc: le64(a, 0x28)?,
                size: le64(a, 0x30)?,
                init: le64(a, 0x38)?,
                runs,
                runs_ok,
            })
        }
        _ => return None,
    };
    Some(Attr {
        ty: t,
        name,
        flags,
        id,
        body,
    })
}

/// A $FILE_NAME value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileName {
    /// Parent directory reference.
    pub parent: u64,
    /// Modification time.
    pub mtime: u64,
    /// Real size, as of the last name update (not always current).
    pub size: u64,
    /// File attribute flags (0x10000000: directory).
    pub flags: u32,
    /// 0 POSIX, 1 Win32, 2 DOS, 3 Win32 and DOS.
    pub namespace: u8,
    /// The name.
    pub name: String,
}

/// $FILE_NAME flag: the entry is a directory.
pub const FN_DIRECTORY: u32 = 0x1000_0000;

/// Parse a $FILE_NAME value.
pub fn file_name(v: &[u8]) -> Option<FileName> {
    let n = usize::from(*v.get(0x40)?);
    Some(FileName {
        parent: le64(v, 0)?,
        mtime: le64(v, 0x10)?,
        size: le64(v, 0x30)?,
        flags: le32(v, 0x38)?,
        namespace: *v.get(0x41)?,
        name: utf16(v, 0x42, n)?,
    })
}

/// From $STANDARD_INFORMATION: (modification time, file attribute flags).
pub fn std_info(v: &[u8]) -> Option<(u64, u32)> {
    Some((le64(v, 0x08)?, le32(v, 0x20)?))
}

/// One $ATTRIBUTE_LIST entry: (type, starting VCN, record reference, name).
pub fn attr_list(v: &[u8]) -> Vec<(u32, u64, u64, String)> {
    let mut out = Vec::new();
    let mut p = 0usize;
    while let (Some(t), Some(len)) = (le32(v, p), le16(v, p + 4)) {
        let len = usize::from(len);
        if len < 0x1A || p + len > v.len() {
            break;
        }
        let nl = usize::from(v[p + 6]);
        let no = usize::from(v[p + 7]);
        let name = if nl == 0 {
            String::new()
        } else {
            utf16(&v[p..p + len], no, nl).unwrap_or_default()
        };
        if let (Some(vcn), Some(r)) = (le64(v, p + 8), le64(v, p + 0x10)) {
            out.push((t, vcn, r, name));
        }
        p += len;
    }
    out
}

/// A reparse point: its tag and, for symbolic links and junctions, the
/// target as Windows prints it.
pub fn reparse(v: &[u8]) -> Option<(u32, Option<String>)> {
    let tag = le32(v, 0)?;
    let data = v.get(8..)?;
    let target = match tag {
        // IO_REPARSE_TAG_SYMLINK: four u16 (substitute offset/length, print
        // offset/length), u32 flags, then the path buffer.
        0xA000_000C => name_pair(data, 12),
        // IO_REPARSE_TAG_MOUNT_POINT: the same without the flags.
        0xA000_0003 => name_pair(data, 8),
        _ => None,
    };
    Some((tag, target))
}

fn name_pair(d: &[u8], buf: usize) -> Option<String> {
    let (so, sl, po, pl) = (le16(d, 0)?, le16(d, 2)?, le16(d, 4)?, le16(d, 6)?);
    let pick = |o: u16, l: u16| utf16(d, buf + usize::from(o), usize::from(l) / 2);
    match pick(po, pl) {
        Some(s) if !s.is_empty() => Some(s),
        _ => pick(so, sl),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_decode() {
        // 0x21: 1-byte length 0x18, 2-byte LCN 0x5634; then 0x11: len 0x10,
        // LCN delta -0x10 (0xF0); then a sparse run (0x01) of 0x20; end.
        let b = [0x21, 0x18, 0x34, 0x56, 0x11, 0x10, 0xF0, 0x01, 0x20, 0x00];
        let (r, ok) = decode_runs(&b, 0, 1 << 20);
        assert!(ok);
        assert_eq!(
            r,
            vec![
                Run {
                    vcn: 0,
                    len: 0x18,
                    lcn: Some(0x5634)
                },
                Run {
                    vcn: 0x18,
                    len: 0x10,
                    lcn: Some(0x5624)
                },
                Run {
                    vcn: 0x28,
                    len: 0x20,
                    lcn: None
                },
            ]
        );
        // LCN beyond the volume.
        let (r, ok) = decode_runs(&b, 0, 0x5000);
        assert!(!ok && r.is_empty());
        // Missing terminator.
        assert!(!decode_runs(&b[..9], 0, 1 << 20).1);
    }

    #[test]
    fn fixups_apply_and_detect_tears() {
        let mut b = vec![0u8; 1024];
        b[0..4].copy_from_slice(b"FILE");
        b[4..6].copy_from_slice(&0x30u16.to_le_bytes());
        b[6..8].copy_from_slice(&3u16.to_le_bytes());
        b[0x30..0x36].copy_from_slice(&[7, 0, 0xAA, 0xBB, 0xCC, 0xDD]);
        b[510..512].copy_from_slice(&[7, 0]);
        b[1022..1024].copy_from_slice(&[7, 0]);
        let mut c = b.clone();
        assert_eq!(fixup(&mut c), Ok(true));
        assert_eq!(&c[510..512], &[0xAA, 0xBB]);
        assert_eq!(&c[1022..1024], &[0xCC, 0xDD]);
        let mut c = b.clone();
        c[1022] = 8;
        assert_eq!(fixup(&mut c), Ok(false));
        let mut c = b.clone();
        c[6] = 9;
        assert_eq!(fixup(&mut c), Err(RecError::BadHeader));
    }

    #[test]
    fn garbage_records_never_panic() {
        let mut x = 0x9E37_79B9_u32;
        for i in 0..3000 {
            let mut b = vec![0u8; 1024];
            for v in b.iter_mut() {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                *v = x as u8;
            }
            b[0..4].copy_from_slice(b"FILE");
            b[4..6].copy_from_slice(&0x30u16.to_le_bytes());
            b[6..8].copy_from_slice(&3u16.to_le_bytes());
            b[0x14..0x16].copy_from_slice(&(0x38u16 + (i % 64) as u16).to_le_bytes());
            let _ = parse(&mut b, 1 << 20);
            let _ = attr_list(&b);
            let _ = reparse(&b);
            let _ = file_name(&b[i % 900..]);
            let _ = decode_runs(&b[i % 1000..], 0, 1 << 30);
        }
    }
}
