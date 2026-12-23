// SPDX-License-Identifier: GPL-3.0-or-later
//! Dynamic partitions: the `super` partition's logical-partition (LP)
//! metadata, the logical partitions it lists, and reading them in place.
//!
//! Provenance: written from source.android.com "Dynamic partitions"
//! (the super partition, partition groups, metadata slots per A/B slot,
//! the reserved first 4 KiB, the geometry and its backup, the primary and
//! backup metadata copies, 512-byte sectors, linear and zero extents) and
//! from public format write-ups of the LP metadata structures (geometry
//! magic "gDla" 0x616C4467, header magic "0PLA" 0x414C5030, version
//! 10.x, SHA-256 checksums over the geometry, the header and the tables,
//! the four table descriptors, the 52-byte partition, 24-byte extent,
//! 48-byte group and 64-byte block-device entries). Every field was
//! confirmed against super images made by `lpmake` and listed by
//! `lpdump` / `lpunpack` run as black boxes where available; see
//! `docs/ANDROID.md` for what could not be observed. No liblp code was
//! read.

use std::io::{self, Read, Seek, SeekFrom};

use drivesalvage_discfs::{BadRanges, ByteRange};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::bytes::{cstr, hex, le16, le32, le64};

/// Geometry magic ("gDla").
pub const GEOMETRY_MAGIC: u32 = 0x616C_4467;
/// Metadata header magic ("0PLA").
pub const HEADER_MAGIC: u32 = 0x414C_5030;
/// Bytes reserved at the start of the super partition.
pub const RESERVED: u64 = 4096;
/// Bytes of each geometry copy.
pub const GEOMETRY_SIZE: u64 = 4096;
/// LP sector size.
pub const SECTOR: u64 = 512;
/// Largest metadata copy accepted.
const MAX_METADATA: u32 = 1 << 20;
/// Most metadata slots accepted.
const MAX_SLOTS: u32 = 16;

/// The geometry block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Geometry {
    /// Byte offset the geometry was read from.
    pub at: u64,
    /// Bytes of one metadata copy.
    pub metadata_max_size: u32,
    /// Metadata slots (one per A/B slot).
    pub metadata_slot_count: u32,
    /// Logical block size of the device.
    pub logical_block_size: u32,
}

/// One extent of a logical partition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Extent {
    /// Bytes.
    pub bytes: u64,
    /// `None`: reads as zeros. `Some((device index, byte offset))`: on
    /// that block device.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub linear: Option<(u32, u64)>,
}

/// A logical partition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LogicalPartition {
    /// Name as recorded (with the `_a` / `_b` suffix on A/B devices).
    pub name: String,
    /// Attribute bits.
    pub attributes: u32,
    /// Attribute names (`readonly`, `slot_suffixed`, `updated`, `disabled`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub flags: Vec<&'static str>,
    /// Group name.
    pub group: String,
    /// Size in bytes (sum of the extents).
    pub size: u64,
    /// Extents, in partition order.
    pub extents: Vec<Extent>,
    /// File system or image recognised at its start (filled by callers).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
}

/// A partition group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Group {
    /// Name.
    pub name: String,
    /// Flags.
    pub flags: u32,
    /// Most bytes its partitions may use (0: no limit).
    pub maximum_size: u64,
}

/// A block device holding the super partition (one, except on retrofit
/// devices that spread it over several).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlockDevice {
    /// Partition name of the device.
    pub partition_name: String,
    /// First sector usable for logical partitions.
    pub first_logical_sector: u64,
    /// Alignment in bytes.
    pub alignment: u32,
    /// Alignment offset in bytes.
    pub alignment_offset: u32,
    /// Size in bytes.
    pub size: u64,
    /// Flags.
    pub flags: u32,
}

/// One metadata copy, as found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SlotCopy {
    /// Metadata slot.
    pub slot: u32,
    /// `primary` or `backup`.
    pub copy: &'static str,
    /// Byte offset.
    pub offset: u64,
    /// `ok`, or why it was rejected.
    pub state: String,
}

/// The metadata of one slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Metadata {
    /// Metadata slot it came from.
    pub slot: u32,
    /// `primary` or `backup` copy.
    pub copy: &'static str,
    /// Format version, `major.minor`.
    pub version: String,
    /// Header flags (v10.2: bit 0 virtual A/B device, bit 1 overlays active).
    pub header_flags: u32,
    /// Logical partitions.
    pub partitions: Vec<LogicalPartition>,
    /// Groups.
    pub groups: Vec<Group>,
    /// Block devices.
    pub block_devices: Vec<BlockDevice>,
}

/// The super partition, read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Super {
    /// The geometry used.
    pub geometry: Geometry,
    /// Every metadata copy and whether it is usable.
    pub copies: Vec<SlotCopy>,
    /// The chosen metadata.
    pub metadata: Metadata,
    /// Problems.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<String>,
}

fn read_exact_at<R: Read + Seek>(r: &mut R, pos: u64, len: usize) -> io::Result<Vec<u8>> {
    let mut v = vec![0u8; len];
    r.seek(SeekFrom::Start(pos))?;
    r.read_exact(&mut v)?;
    Ok(v)
}

fn sha_ok(data: &[u8], sum_at: usize, want: &[u8]) -> bool {
    let mut d = data.to_vec();
    if let Some(s) = d.get_mut(sum_at..sum_at + 32) {
        s.fill(0);
    }
    Sha256::digest(&d).as_slice() == want
}

fn geometry_at<R: Read + Seek>(r: &mut R, at: u64, bad: &BadRanges) -> Result<Geometry, String> {
    if bad.overlaps(at, at + 52) {
        return Err("not rescued".into());
    }
    let g = read_exact_at(r, at, 52).map_err(|e| e.to_string())?;
    if le32(&g, 0) != GEOMETRY_MAGIC {
        return Err("no geometry magic".into());
    }
    let size = le32(&g, 4);
    if size != 52 {
        return Err(format!("geometry struct size {size} (expected 52)"));
    }
    if !sha_ok(&g, 8, &g[8..40]) {
        return Err("geometry checksum mismatch".into());
    }
    let geo = Geometry {
        at,
        metadata_max_size: le32(&g, 40),
        metadata_slot_count: le32(&g, 44),
        logical_block_size: le32(&g, 48),
    };
    if geo.metadata_max_size < 128
        || geo.metadata_max_size > MAX_METADATA
        || !geo.metadata_max_size.is_multiple_of(SECTOR as u32)
        || geo.metadata_slot_count == 0
        || geo.metadata_slot_count > MAX_SLOTS
    {
        return Err(format!(
            "implausible geometry: {} slots of {} bytes",
            geo.metadata_slot_count, geo.metadata_max_size
        ));
    }
    Ok(geo)
}

/// Whether `head` (at least 4096 + 4 bytes of the start) looks like a super
/// partition (the geometry magic at 4096).
pub fn is_super(head: &[u8]) -> bool {
    le32(head, RESERVED as usize) == GEOMETRY_MAGIC || le32(head, 0) == GEOMETRY_MAGIC
}

fn attr_names(a: u32) -> Vec<&'static str> {
    let mut v = Vec::new();
    for (bit, n) in [
        (1, "readonly"),
        (2, "slot_suffixed"),
        (4, "updated"),
        (8, "disabled"),
    ] {
        if a & bit != 0 {
            v.push(n);
        }
    }
    v
}

/// Parse one metadata copy of `max` bytes at `pos`.
fn metadata_at<R: Read + Seek>(
    r: &mut R,
    pos: u64,
    max: u32,
    bad: &BadRanges,
) -> Result<Metadata, String> {
    let h = read_exact_at(r, pos, 128).map_err(|e| format!("cannot read: {e}"))?;
    if le32(&h, 0) != HEADER_MAGIC {
        return Err("no header magic".into());
    }
    let major = le16(&h, 4);
    let minor = le16(&h, 6);
    let hsize = le32(&h, 8);
    if major != 10 {
        return Err(format!(
            "metadata version {major}.{minor} (10.x is supported)"
        ));
    }
    if !(128..=1024).contains(&hsize) || hsize > max {
        return Err(format!("header size {hsize}"));
    }
    let tables = le32(&h, 44);
    if (hsize as u64 + tables as u64) > max as u64 {
        return Err(format!(
            "tables of {tables} bytes do not fit the {max}-byte copy"
        ));
    }
    let all_len = hsize as u64 + tables as u64;
    if bad.overlaps(pos, pos + all_len) {
        return Err("not rescued".into());
    }
    let all = read_exact_at(r, pos, all_len as usize).map_err(|e| format!("cannot read: {e}"))?;
    let hdr = &all[..hsize as usize];
    if !sha_ok(hdr, 12, &h[12..44]) {
        return Err("header checksum mismatch".into());
    }
    let t = &all[hsize as usize..];
    if Sha256::digest(t).as_slice() != &h[48..80] {
        return Err("tables checksum mismatch".into());
    }
    let desc = |o: usize| (le32(&h, o), le32(&h, o + 4), le32(&h, o + 8));
    let table = |(off, n, size): (u32, u32, u32), want: u32| -> Result<Vec<&[u8]>, String> {
        if size < want {
            return Err(format!("table entry size {size} (at least {want})"));
        }
        let end = off as u64 + n as u64 * size as u64;
        if end > t.len() as u64 {
            return Err("a table runs past the tables".into());
        }
        Ok((0..n as usize)
            .map(|i| &t[off as usize + i * size as usize..off as usize + (i + 1) * size as usize])
            .collect())
    };
    let parts = table(desc(80), 52)?;
    let exts = table(desc(92), 24)?;
    let groups = table(desc(104), 48)?;
    let devs = table(desc(116), 64)?;
    let header_flags = if hsize >= 132 { le32(hdr, 128) } else { 0 };
    let groups: Vec<Group> = groups
        .iter()
        .map(|g| Group {
            name: cstr(g, 0, 36),
            flags: le32(g, 36),
            maximum_size: le64(g, 40),
        })
        .collect();
    let block_devices: Vec<BlockDevice> = devs
        .iter()
        .map(|d| BlockDevice {
            first_logical_sector: le64(d, 0),
            alignment: le32(d, 8),
            alignment_offset: le32(d, 12),
            size: le64(d, 16),
            partition_name: cstr(d, 24, 36),
            flags: le32(d, 60),
        })
        .collect();
    let mut partitions = Vec::new();
    for p in parts {
        let first = le32(p, 40) as usize;
        let n = le32(p, 44) as usize;
        let gi = le32(p, 48) as usize;
        if first.saturating_add(n) > exts.len() {
            return Err(format!(
                "partition {} lists extents past the table",
                cstr(p, 0, 36)
            ));
        }
        let mut extents = Vec::new();
        for e in &exts[first..first + n] {
            let bytes = le64(e, 0).saturating_mul(SECTOR);
            let linear = match le32(e, 8) {
                0 => Some((le32(e, 20), le64(e, 12).saturating_mul(SECTOR))),
                1 => None,
                t => return Err(format!("extent target type {t}")),
            };
            extents.push(Extent { bytes, linear });
        }
        let attributes = le32(p, 36);
        partitions.push(LogicalPartition {
            name: cstr(p, 0, 36),
            attributes,
            flags: attr_names(attributes),
            group: groups
                .get(gi)
                .map_or_else(|| format!("#{gi}"), |g| g.name.clone()),
            size: extents
                .iter()
                .map(|e| e.bytes)
                .fold(0u64, u64::saturating_add),
            extents,
            content: None,
        });
    }
    Ok(Metadata {
        slot: 0,
        copy: "primary",
        version: format!("{major}.{minor}"),
        header_flags,
        partitions,
        groups,
        block_devices,
    })
}

/// Read the super partition in `r` (`size` bytes; `bad` its unrescued
/// ranges): the geometry (primary, else backup), then metadata slot
/// `slot` (primary copy, else backup), else any other usable slot.
pub fn read<R: Read + Seek>(
    r: &mut R,
    size: u64,
    bad: &BadRanges,
    slot: u32,
) -> Result<Super, String> {
    let mut issues = Vec::new();
    let mut geo = None;
    for at in [RESERVED, RESERVED + GEOMETRY_SIZE] {
        if at + 52 > size {
            continue;
        }
        match geometry_at(r, at, bad) {
            Ok(g) => {
                geo = Some(g);
                break;
            }
            Err(e) => issues.push(format!("geometry at byte {at}: {e}")),
        }
    }
    let geo = geo.ok_or_else(|| {
        format!(
            "no usable LP geometry (not a super partition, or both copies damaged: {})",
            issues.join("; ")
        )
    })?;
    let base = RESERVED + 2 * GEOMETRY_SIZE;
    let max = geo.metadata_max_size as u64;
    let n = geo.metadata_slot_count;
    let mut copies = Vec::new();
    let mut found: Vec<Metadata> = Vec::new();
    for s in 0..n {
        for (copy, off) in [
            ("primary", base + s as u64 * max),
            ("backup", base + (n as u64 + s as u64) * max),
        ] {
            let state = if off + max > size {
                "past the end of the image".to_string()
            } else {
                match metadata_at(r, off, geo.metadata_max_size, bad) {
                    Ok(mut m) => {
                        m.slot = s;
                        m.copy = copy;
                        found.push(m);
                        "ok".to_string()
                    }
                    Err(e) => e,
                }
            };
            copies.push(SlotCopy {
                slot: s,
                copy,
                offset: off,
                state,
            });
        }
    }
    for c in &copies {
        if c.state != "ok" && c.slot == slot {
            issues.push(format!("slot {} {} copy: {}", c.slot, c.copy, c.state));
        }
    }
    let pick = found
        .iter()
        .position(|m| m.slot == slot)
        .or_else(|| (!found.is_empty()).then_some(0))
        .ok_or_else(|| "no usable LP metadata copy in any slot".to_string())?;
    let metadata = found.swap_remove(pick);
    if metadata.slot != slot {
        issues.push(format!(
            "metadata slot {slot} is unusable; using slot {} instead",
            metadata.slot
        ));
    }
    Ok(Super {
        geometry: geo,
        copies,
        metadata,
        issues,
    })
}

/// A logical partition as a byte-addressed reader over the super image
/// (extents on block device 0 only; others and zero extents read as zeros).
#[derive(Debug)]
pub struct LogicalReader<R> {
    inner: R,
    /// (logical start, length, Some(byte offset on device 0) or None).
    map: Vec<(u64, u64, Option<u64>)>,
    size: u64,
    pos: u64,
}

impl<R: Read + Seek> LogicalReader<R> {
    /// Partition `p` of the super image `inner`.
    pub fn new(inner: R, p: &LogicalPartition) -> Self {
        let mut map = Vec::new();
        let mut at = 0u64;
        for e in &p.extents {
            let target = match e.linear {
                Some((0, off)) => Some(off),
                _ => None,
            };
            map.push((at, e.bytes, target));
            at = at.saturating_add(e.bytes);
        }
        LogicalReader {
            inner,
            map,
            size: at,
            pos: 0,
        }
    }

    /// Bytes.
    pub fn size(&self) -> u64 {
        self.size
    }
}

/// The byte ranges of partition `p` that are not readable: extents on
/// other block devices, and the super image's own unrescued ranges `bad`
/// mapped through its extents.
pub fn partition_bad(p: &LogicalPartition, bad: &BadRanges) -> BadRanges {
    let mut out = Vec::new();
    let mut at = 0u64;
    for e in &p.extents {
        match e.linear {
            Some((0, off)) => {
                for b in bad.intersect(off, off.saturating_add(e.bytes)) {
                    out.push(ByteRange::new(at + (b.start - off), at + (b.end - off)));
                }
            }
            Some(_) => out.push(ByteRange::new(at, at.saturating_add(e.bytes))),
            None => {}
        }
        at = at.saturating_add(e.bytes);
    }
    BadRanges::from_ranges(out)
}

impl<R: Read + Seek> Read for LogicalReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.size {
            return Ok(0);
        }
        let i = self.map.partition_point(|m| m.0 + m.1 <= self.pos);
        let Some(&(start, len, target)) = self.map.get(i) else {
            return Ok(0);
        };
        let off = self.pos - start;
        let n = (buf.len() as u64).min(len - off) as usize;
        match target {
            None => buf[..n].fill(0),
            Some(t) => {
                self.inner.seek(SeekFrom::Start(t + off))?;
                let mut got = 0;
                while got < n {
                    match self.inner.read(&mut buf[got..n]) {
                        Ok(0) => break,
                        Ok(k) => got += k,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(e) => return Err(e),
                    }
                }
                buf[got..n].fill(0);
            }
        }
        self.pos += n as u64;
        Ok(n)
    }
}

impl<R: Read + Seek> Seek for LogicalReader<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let p = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => self.size.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        };
        let p =
            p.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek out of range"))?;
        self.pos = p;
        Ok(p)
    }
}

/// Hex of a geometry or header checksum field (for reports).
pub fn checksum_hex(b: &[u8]) -> String {
    hex(b)
}

#[doc(hidden)]
pub mod testimg {
    //! A generated super image: geometry, metadata with two partitions.
    use super::*;

    fn sha_into(buf: &mut [u8], sum_at: usize) {
        buf[sum_at..sum_at + 32].fill(0);
        let d = Sha256::digest(&*buf);
        buf[sum_at..sum_at + 32].copy_from_slice(&d);
    }

    /// Partitions (name, sectors) laid out from sector 2048; returns the
    /// image and each partition's byte offset.
    pub fn build(parts: &[(&str, u64)], slots: u32) -> (Vec<u8>, Vec<u64>) {
        let max = 4096u32;
        let mut tables = Vec::new();
        let mut pt = Vec::new();
        let mut et = Vec::new();
        let mut offs = Vec::new();
        let mut sector = 2048u64;
        for (i, (name, secs)) in parts.iter().enumerate() {
            let mut p = [0u8; 52];
            p[..name.len()].copy_from_slice(name.as_bytes());
            p[36..40].copy_from_slice(&1u32.to_le_bytes());
            p[40..44].copy_from_slice(&(i as u32).to_le_bytes());
            p[44..48].copy_from_slice(&1u32.to_le_bytes());
            p[48..52].copy_from_slice(&0u32.to_le_bytes());
            pt.extend_from_slice(&p);
            let mut e = [0u8; 24];
            e[0..8].copy_from_slice(&secs.to_le_bytes());
            e[12..20].copy_from_slice(&sector.to_le_bytes());
            et.extend_from_slice(&e);
            offs.push(sector * SECTOR);
            sector += secs;
        }
        let mut gt = [0u8; 48];
        gt[..7].copy_from_slice(b"default");
        let mut dt = [0u8; 64];
        dt[0..8].copy_from_slice(&2048u64.to_le_bytes());
        dt[16..24].copy_from_slice(&(sector * SECTOR).to_le_bytes());
        dt[24..29].copy_from_slice(b"super");
        let po = 0u32;
        tables.extend_from_slice(&pt);
        let eo = tables.len() as u32;
        tables.extend_from_slice(&et);
        let go = tables.len() as u32;
        tables.extend_from_slice(&gt);
        let bo = tables.len() as u32;
        tables.extend_from_slice(&dt);
        let mut h = vec![0u8; 128];
        h[0..4].copy_from_slice(&HEADER_MAGIC.to_le_bytes());
        h[4..6].copy_from_slice(&10u16.to_le_bytes());
        h[8..12].copy_from_slice(&128u32.to_le_bytes());
        h[44..48].copy_from_slice(&(tables.len() as u32).to_le_bytes());
        h[48..80].copy_from_slice(&Sha256::digest(&tables));
        for (at, (o, n, s)) in [
            (80, (po, parts.len() as u32, 52u32)),
            (92, (eo, parts.len() as u32, 24)),
            (104, (go, 1, 48)),
            (116, (bo, 1, 64)),
        ] {
            h[at..at + 4].copy_from_slice(&o.to_le_bytes());
            h[at + 4..at + 8].copy_from_slice(&n.to_le_bytes());
            h[at + 8..at + 12].copy_from_slice(&s.to_le_bytes());
        }
        sha_into(&mut h, 12);
        let mut img = vec![0u8; (sector * SECTOR) as usize];
        let mut g = [0u8; 52];
        g[0..4].copy_from_slice(&GEOMETRY_MAGIC.to_le_bytes());
        g[4..8].copy_from_slice(&52u32.to_le_bytes());
        g[40..44].copy_from_slice(&max.to_le_bytes());
        g[44..48].copy_from_slice(&slots.to_le_bytes());
        g[48..52].copy_from_slice(&4096u32.to_le_bytes());
        sha_into(&mut g, 8);
        img[4096..4148].copy_from_slice(&g);
        img[8192..8244].copy_from_slice(&g);
        let base = 12288usize;
        for s in 0..(2 * slots as usize) {
            let at = base + s * max as usize;
            img[at..at + 128].copy_from_slice(&h);
            img[at + 128..at + 128 + tables.len()].copy_from_slice(&tables);
        }
        (img, offs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn reads_generated_super_and_partitions() {
        let (mut img, offs) = testimg::build(&[("system_a", 8), ("vendor_a", 16)], 2);
        img[offs[1] as usize..offs[1] as usize + 4].copy_from_slice(b"VEND");
        let len = img.len() as u64;
        let mut c = Cursor::new(img.clone());
        let s = read(&mut c, len, &BadRanges::new(), 0).unwrap();
        assert_eq!(s.metadata.partitions.len(), 2);
        assert_eq!(s.metadata.partitions[1].name, "vendor_a");
        assert_eq!(s.metadata.partitions[1].size, 16 * 512);
        assert_eq!(s.metadata.partitions[0].flags, vec!["readonly"]);
        let mut lr = LogicalReader::new(Cursor::new(img.clone()), &s.metadata.partitions[1]);
        let mut b = [0u8; 4];
        lr.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"VEND");
        // Damage the primary copy of slot 0: the backup is used.
        img[12288 + 200] ^= 0xFF;
        let s = read(&mut Cursor::new(img.clone()), len, &BadRanges::new(), 0).unwrap();
        assert_eq!(s.metadata.copy, "backup");
        // Damage the primary geometry: the backup geometry is used.
        img[4096 + 45] ^= 1;
        let s = read(&mut Cursor::new(img), len, &BadRanges::new(), 0).unwrap();
        assert_eq!(s.geometry.at, 8192);
    }

    #[test]
    fn bad_ranges_map_through_extents() {
        let (img, offs) = testimg::build(&[("a", 8), ("b", 8)], 1);
        let len = img.len() as u64;
        let s = read(&mut Cursor::new(img), len, &BadRanges::new(), 0).unwrap();
        let bad = BadRanges::from_ranges([ByteRange::new(offs[1] + 100, offs[1] + 200)]);
        let pb = partition_bad(&s.metadata.partitions[1], &bad);
        assert_eq!(pb.ranges(), &[ByteRange::new(100, 200)]);
        assert!(partition_bad(&s.metadata.partitions[0], &bad)
            .ranges()
            .is_empty());
    }

    #[test]
    fn fuzz_never_panics() {
        let (img, _) = testimg::build(&[("system_a", 8), ("vendor_a", 16)], 2);
        let mut seed = 99u32;
        for i in 0u32..2000 {
            let mut v = img.clone();
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            // Flip bits in the geometry and metadata area, recomputing nothing.
            let p = 4096 + (seed as usize % 12000);
            v[p] ^= 1 << (seed % 8);
            if i.is_multiple_of(3) {
                v.truncate(seed as usize % v.len());
            }
            let len = v.len() as u64;
            let _ = read(&mut Cursor::new(v), len, &BadRanges::new(), seed % 3);
        }
    }
}
