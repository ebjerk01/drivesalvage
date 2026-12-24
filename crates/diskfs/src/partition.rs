// SPDX-License-Identifier: GPL-3.0-or-later
//! Partition tables (MBR with extended partitions, GPT), whole-disk volumes,
//! and a search for lost partitions by their volume signatures.
//!
//! Provenance: written from the UEFI Specification 2.10 (2022), chapter 5
//! "GUID Partition Table (GPT) Disk Layout" (protective MBR, GPT header and
//! partition entry layout, CRC32 checks, the backup header in the disk's
//! last LBA, the partition type GUIDs of table 5-7); the MBR layout and the
//! extended boot record chain from the public descriptions in the Wikipedia
//! articles "Master boot record" and "Extended boot record" and the UEFI
//! specification section 5.2.1 (legacy MBR); the MBR partition type bytes
//! from the Wikipedia article "Partition type" (Andries Brouwer's public
//! list). The CRC32 is the IEEE 802.3 polynomial named in UEFI appendix
//! "CRC32". Volume sizes for the search come from each file system's boot
//! record: fatgen103 (FAT), the Microsoft exFAT specification (exFAT), the
//! Wikipedia article "NTFS" (the NTFS boot sector's total sector count at
//! byte 0x28) and the Linux kernel's ext4 documentation
//! (Documentation/filesystems/ext4/super.rst: s_blocks_count_lo/hi,
//! s_log_block_size, the 64bit feature). No partitioning tool's code (fdisk,
//! sfdisk, gdisk, parted, TestDisk, ...) was read; sfdisk and sgdisk were used
//! only as black-box oracles to make test images.
//!
//! A [`Window`] gives one partition of a [`DiscImage`] its own byte 0, so
//! the file system readers read it in place ([`volume`]).

use std::collections::HashSet;
use std::io::{self, Read, Seek, SeekFrom};

use drivesalvage_discfs::{BadRanges, ByteRange, DiscImage, Issue, Severity};
use serde::Serialize;

use crate::fat::common::{u16le, u32le, u64le, utf16_name};
use crate::{probe_volume, FsKind};

/// MBR sector size. (Disks with 4096-byte logical sectors use GPT in
/// practice; their GPT is found by trying both sizes.)
const MBR_SECTOR: u64 = 512;
/// Most logical partitions followed in an extended partition chain.
const MAX_LOGICAL: usize = 128;
/// Most GPT entries read.
const MAX_GPT_ENTRIES: u64 = 4096;

/// One partition (or a whole-disk volume when there is no table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Partition {
    /// 1-based number in its table (0: a volume without a table, or found by
    /// searching). MBR logical partitions count from 5.
    pub number: u32,
    /// Byte offset in the image.
    pub offset: u64,
    /// Length in bytes.
    pub length: u64,
    /// Type as the table records it (MBR type byte or GPT type GUID).
    pub type_id: String,
    /// Human name of the type, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub type_name: Option<String>,
    /// GPT partition name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Not in any table: found by searching for volume signatures.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub found_by_search: bool,
    /// GPT unique partition GUID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guid: Option<String>,
    /// MBR: marked active (bootable).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub bootable: bool,
    /// MBR: a logical partition inside an extended partition.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub logical: bool,
    /// The file system found in it, when one is recognised.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fs: Option<FsKind>,
    /// Remarks (extends past the image, overlaps, backup boot sector, ...).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// The partitions of a disk image.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PartitionTable {
    /// `mbr`, `gpt`, `none` (a volume starts at byte 0) or `unknown`.
    pub scheme: String,
    /// Partitions, by offset.
    pub partitions: Vec<Partition>,
    /// Bytes per logical sector the table uses.
    pub sector_size: u64,
    /// GPT disk GUID or MBR disk signature.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_id: Option<String>,
    /// Problems with the table, worst first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<Issue>,
}

/// A byte range of a reader, seen as a reader of its own (byte 0 = `start`).
#[derive(Debug)]
pub struct Window<R> {
    inner: R,
    start: u64,
    len: u64,
    pos: u64,
    inner_pos: Option<u64>,
}

impl<R: Read + Seek> Window<R> {
    /// `len` bytes of `inner` from `start` (clamped to the end of `inner`).
    pub fn new(mut inner: R, start: u64, len: u64) -> io::Result<Self> {
        let end = inner.seek(SeekFrom::End(0))?;
        Ok(Window {
            inner,
            start,
            len: len.min(end.saturating_sub(start)),
            pos: 0,
            inner_pos: Some(end),
        })
    }
}

impl<R: Read + Seek> Read for Window<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let want = self.start + self.pos;
        if self.inner_pos != Some(want) {
            self.inner.seek(SeekFrom::Start(want))?;
        }
        let n = (buf.len() as u64).min(self.len - self.pos) as usize;
        let got = self.inner.read(&mut buf[..n]);
        match got {
            Ok(k) => {
                self.pos += k as u64;
                self.inner_pos = Some(want + k as u64);
                Ok(k)
            }
            Err(e) => {
                self.inner_pos = None;
                Err(e)
            }
        }
    }
}

impl<R: Read + Seek> Seek for Window<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let p = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => self.len.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"))?;
        self.pos = p;
        Ok(p)
    }
}

/// The volume of `length` bytes at byte `offset` of `img`, as an image of
/// its own (its bad areas shifted along).
pub fn volume<R: Read + Seek>(
    img: &mut DiscImage<R>,
    offset: u64,
    length: u64,
) -> io::Result<DiscImage<Window<&mut R>>> {
    let base = img.offset();
    let bad = BadRanges::from_ranges(
        img.bad()
            .ranges()
            .iter()
            .filter(|r| r.end > offset)
            .map(|r| ByteRange::new(r.start.saturating_sub(offset), r.end - offset)),
    );
    let start = base
        .checked_add(offset)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "offset overflow"))?;
    let w = Window::new(img.inner_mut(), start, length)?;
    DiscImage::new(w, 0, bad)
}

/// The size in bytes the file system at byte 0 of `img` records for itself
/// (FAT, exFAT, NTFS, ext2/3/4), when it can be read.
pub fn volume_size<R: Read + Seek>(img: &mut DiscImage<R>) -> Option<u64> {
    if let Some((b, _)) = crate::fat::boot(img) {
        return Some(b.volume_bytes());
    }
    if let Some((b, _)) = crate::exfat::boot(img) {
        return Some(b.volume_bytes());
    }
    if let Ok(b) = img.read_meta(0, 512) {
        if &b[3..11] == b"NTFS    " {
            let bps = u64::from(u16le(&b, 11));
            let total = u64le(&b, 0x28);
            if bps.is_power_of_two() && (256..=4096).contains(&bps) {
                return total.checked_add(1)?.checked_mul(bps);
            }
        }
    }
    if let Ok(sb) = img.read_meta(1024, 1024) {
        if u16le(&sb, 56) == 0xEF53 {
            let log = u32le(&sb, 24);
            if log <= 6 {
                let block = 1024u64 << log;
                let mut blocks = u64::from(u32le(&sb, 4));
                if u32le(&sb, 96) & 0x80 != 0 {
                    blocks |= u64::from(u32le(&sb, 0x150)) << 32;
                }
                return blocks.checked_mul(block);
            }
        }
        // HFS+ / HFSX volume header: blockSize and totalBlocks (big-endian).
        if matches!(&sb[0..2], b"H+" | b"HX") {
            let bs = u64::from(u32be(&sb, 40));
            if bs.is_power_of_two() && (512..=1 << 20).contains(&bs) {
                return u64::from(u32be(&sb, 44)).checked_mul(bs);
            }
        }
        // F2FS: log_blocksize and block_count.
        if u32le(&sb, 0) == crate::f2fs::MAGIC {
            let log = u32le(&sb, 16);
            if (9..=16).contains(&log) {
                return u64le(&sb, 36).checked_mul(1u64 << log);
            }
        }
        // EROFS: blkszbits and blocks.
        if u32le(&sb, 0) == crate::erofs::MAGIC {
            let log = u32::from(sb[12]);
            if (9..=16).contains(&log) {
                return u64::from(u32le(&sb, 36)).checked_mul(1u64 << log);
            }
        }
    }
    if let Ok(b) = img.read_meta(0, 512) {
        // XFS superblock: blocksize and dblocks (big-endian).
        if &b[0..4] == b"XFSB" {
            let bs = u64::from(u32be(&b, 4));
            if bs.is_power_of_two() && (512..=65536).contains(&bs) {
                return u64be(&b, 8).checked_mul(bs);
            }
        }
        // APFS container superblock: block size and count.
        if &b[32..36] == b"NXSB" {
            let bs = u64::from(u32le(&b, 36));
            if bs.is_power_of_two() && (4096..=65536).contains(&bs) {
                return u64le(&b, 40).checked_mul(bs);
            }
        }
    }
    // btrfs: this device's size from the superblock's dev_item.
    if let Ok(b) = img.read_meta(BTRFS_SB, 512) {
        if &b[0x40..0x48] == b"_BHRfS_M" {
            let n = u64le(&b, 0xd1);
            if n > 0 {
                return Some(n);
            }
        }
    }
    None
}

/// Byte offset of the primary btrfs superblock in its volume.
const BTRFS_SB: u64 = 0x1_0000;

fn u32be(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn u64be(b: &[u8], o: usize) -> u64 {
    (u64::from(u32be(b, o)) << 32) | u64::from(u32be(b, o + 4))
}

/// IEEE 802.3 CRC32 (reflected, polynomial 0xEDB88320), as GPT uses it.
pub fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            };
        }
    }
    !c
}

/// A GUID in its usual text form (the first three fields little-endian).
pub fn guid(b: &[u8]) -> String {
    if b.len() < 16 {
        return String::new();
    }
    format!(
        "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        u32le(b, 0),
        u16le(b, 4),
        u16le(b, 6),
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

/// Name of an MBR partition type byte.
pub fn mbr_type_name(t: u8) -> Option<&'static str> {
    Some(match t {
        0x01 => "FAT12",
        0x04 => "FAT16 (under 32 MiB)",
        0x05 => "Extended",
        0x06 => "FAT16",
        0x07 => "NTFS / exFAT / HPFS",
        0x0B => "FAT32 (CHS)",
        0x0C => "FAT32 (LBA)",
        0x0E => "FAT16 (LBA)",
        0x0F => "Extended (LBA)",
        0x11 => "Hidden FAT12",
        0x12 => "Vendor diagnostics / recovery",
        0x14 => "Hidden FAT16 (under 32 MiB)",
        0x16 => "Hidden FAT16",
        0x17 => "Hidden NTFS / exFAT",
        0x1B => "Hidden FAT32",
        0x1C => "Hidden FAT32 (LBA)",
        0x1E => "Hidden FAT16 (LBA)",
        0x27 => "Windows recovery environment",
        0x42 => "Windows dynamic disk",
        0x82 => "Linux swap",
        0x83 => "Linux",
        0x85 => "Linux extended",
        0x8E => "Linux LVM",
        0xA5 => "FreeBSD",
        0xA6 => "OpenBSD",
        0xA8 => "Apple UFS",
        0xA9 => "NetBSD",
        0xAB => "Apple boot",
        0xAF => "Apple HFS / HFS+",
        0xDE => "Dell utility",
        0xEE => "GPT protective",
        0xEF => "EFI system",
        0xFB => "VMware VMFS",
        0xFD => "Linux RAID",
        _ => return None,
    })
}

/// Name of a GPT partition type GUID (UEFI table 5-7 and the public lists of
/// operating system types).
pub fn gpt_type_name(g: &str) -> Option<&'static str> {
    Some(match g {
        "C12A7328-F81F-11D2-BA4B-00A0C93EC93B" => "EFI system",
        "024DEE41-33E7-11D3-9D69-0008C781F39F" => "MBR partition scheme",
        "21686148-6449-6E6F-744E-656564454649" => "BIOS boot",
        "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7" => "Microsoft basic data",
        "E3C9E316-0B5C-4DB8-817D-F92DF00215AE" => "Microsoft reserved",
        "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC" => "Windows recovery environment",
        "5808C8AA-7E8F-42E0-85D2-E1E90434CFB3" => "Windows LDM metadata",
        "AF9B60A0-1431-4F62-BC68-3311714A69AD" => "Windows LDM data",
        "E75CAF8F-F680-4CEE-AFA3-B001E56EFC2D" => "Windows Storage Spaces",
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4" => "Linux filesystem",
        "4F68BCE3-E8CD-4DB1-96E7-FBCAF984B709" => "Linux root (x86-64)",
        "44479540-F297-41B2-9AF7-D131D5F0458A" => "Linux root (x86)",
        "B921B045-1DF0-41C3-AF44-4C6F280D3FAE" => "Linux root (ARM64)",
        "933AC7E1-2EB4-4F13-B844-0E14E2AEF915" => "Linux home",
        "BC13C2FF-59E6-4262-A352-B275FD6F7172" => "Linux extended boot",
        "0657FD6D-A4AB-43C4-84E5-0933C84B4F4F" => "Linux swap",
        "E6D6D379-F507-44C2-A23C-238F2A3DF928" => "Linux LVM",
        "A19D880F-05FC-4D3B-A006-743F0F84911E" => "Linux RAID",
        "CA7D7CCB-63ED-4C53-861C-1742536059CC" => "Linux LUKS",
        "48465300-0000-11AA-AA11-00306543ECAC" => "Apple HFS+",
        "7C3457EF-0000-11AA-AA11-00306543ECAC" => "Apple APFS",
        "426F6F74-0000-11AA-AA11-00306543ECAC" => "Apple boot",
        "516E7CB4-6ECF-11D6-8FF8-00022D09712B" => "FreeBSD data",
        "516E7CBA-6ECF-11D6-8FF8-00022D09712B" => "FreeBSD ZFS",
        "6A898CC3-1DD2-11B2-99A6-080020736631" => "ZFS",
        "3B8F8425-20E0-4F3B-907F-1A25A76F98E8" => "Linux /srv",
        _ => return None,
    })
}

fn is_extended(t: u8) -> bool {
    matches!(t, 0x05 | 0x0F | 0x85)
}

/// One raw MBR entry: (status, type, first LBA, sectors).
fn mbr_entries(s: &[u8]) -> [(u8, u8, u64, u64); 4] {
    let mut out = [(0, 0, 0, 0); 4];
    for (i, o) in out.iter_mut().enumerate() {
        let e = 446 + 16 * i;
        *o = (
            s[e],
            s[e + 4],
            u64::from(u32le(s, e + 8)),
            u64::from(u32le(s, e + 12)),
        );
    }
    out
}

/// Whether sector 0 holds a plausible MBR: signature, status bytes 0x00 or
/// 0x80, used entries with a start and a length.
fn mbr_valid(s: &[u8]) -> bool {
    s.len() >= 512
        && s[510] == 0x55
        && s[511] == 0xAA
        && mbr_entries(s)
            .iter()
            .all(|&(st, t, lba, n)| t == 0 || ((st == 0 || st == 0x80) && lba > 0 && n > 0))
        && mbr_entries(s).iter().any(|e| e.1 != 0)
}

fn new_part(number: u32, offset: u64, length: u64, type_id: String) -> Partition {
    Partition {
        number,
        offset,
        length,
        type_id,
        type_name: None,
        name: None,
        found_by_search: false,
        guid: None,
        bootable: false,
        logical: false,
        fs: None,
        notes: Vec::new(),
    }
}

struct Gpt {
    disk_guid: String,
    parts: Vec<Partition>,
    alt_lba: u64,
}

/// Read a GPT header at `lba` (sector size `ss`) and its entry array.
fn gpt_at<R: Read + Seek>(img: &mut DiscImage<R>, lba: u64, ss: u64) -> Result<Gpt, String> {
    let pos = lba.checked_mul(ss).ok_or("position overflow")?;
    let h = img
        .read_meta(pos, ss)
        .map_err(|e| format!("GPT header at LBA {lba}: {e}"))?;
    if &h[0..8] != b"EFI PART" {
        return Err(format!("no GPT header at LBA {lba}"));
    }
    let hsize = u32le(&h, 12) as usize;
    if !(92..=ss as usize).contains(&hsize) {
        return Err(format!(
            "GPT header at LBA {lba}: invalid header size {hsize}"
        ));
    }
    let mut hc = h[..hsize].to_vec();
    hc[16..20].fill(0);
    if crc32(&hc) != u32le(&h, 16) {
        return Err(format!("GPT header at LBA {lba}: CRC32 mismatch"));
    }
    if u64le(&h, 24) != lba {
        return Err(format!(
            "GPT header at LBA {lba}: it says it is at LBA {}",
            u64le(&h, 24)
        ));
    }
    let entries_lba = u64le(&h, 72);
    let n = u64::from(u32le(&h, 80));
    let esize = u64::from(u32le(&h, 84));
    if n > MAX_GPT_ENTRIES || esize < 128 || esize % 128 != 0 || esize > 4096 {
        return Err(format!(
            "GPT header at LBA {lba}: implausible entry array ({n} x {esize})"
        ));
    }
    let arr = img
        .read_meta(
            entries_lba.checked_mul(ss).ok_or("position overflow")?,
            n * esize,
        )
        .map_err(|e| format!("GPT entry array at LBA {entries_lba}: {e}"))?;
    if crc32(&arr) != u32le(&h, 88) {
        return Err(format!(
            "GPT entry array at LBA {entries_lba}: CRC32 mismatch"
        ));
    }
    let mut parts = Vec::new();
    for i in 0..n as usize {
        let e = &arr[i * esize as usize..(i + 1) * esize as usize];
        if e[0..16].iter().all(|&b| b == 0) {
            continue;
        }
        let first = u64le(e, 32);
        let last = u64le(e, 40);
        if last < first {
            continue;
        }
        let tg = guid(&e[0..16]);
        let units: Vec<u16> = (0..36).map(|k| u16le(e, 56 + 2 * k)).collect();
        let mut p = new_part(
            i as u32 + 1,
            first.saturating_mul(ss),
            (last - first + 1).saturating_mul(ss),
            tg.clone(),
        );
        p.type_name = gpt_type_name(&tg).map(str::to_string);
        p.guid = Some(guid(&e[16..32]));
        let name = utf16_name(&units);
        p.name = (!name.is_empty()).then_some(name);
        parts.push(p);
    }
    Ok(Gpt {
        disk_guid: guid(&h[56..72]),
        parts,
        alt_lba: u64le(&h, 32),
    })
}

/// Find the GPT: the primary header at LBA 1, else the backup in the last
/// LBA (or where the primary says it is), for 512- and 4096-byte sectors.
fn gpt<R: Read + Seek>(img: &mut DiscImage<R>, issues: &mut Vec<Issue>) -> Option<(Gpt, u64)> {
    let mut errors = Vec::new();
    for ss in [512u64, 4096] {
        let last = (img.size() / ss).checked_sub(1)?;
        match gpt_at(img, 1, ss) {
            Ok(g) => {
                if g.alt_lba != 1 {
                    if let Err(e) = gpt_at(img, g.alt_lba, ss) {
                        issues.push(Issue::new(
                            Severity::Info,
                            "partition",
                            None,
                            format!("the backup GPT is not usable ({e}); the primary is fine"),
                        ));
                    }
                }
                return Some((g, ss));
            }
            Err(e) => errors.push(e),
        }
        let alt = img
            .read_meta(ss, ss)
            .ok()
            .filter(|h| &h[0..8] == b"EFI PART")
            .map(|h| u64le(&h, 32));
        for lba in alt.into_iter().chain([last]) {
            if lba <= 1 {
                continue;
            }
            if let Ok(g) = gpt_at(img, lba, ss) {
                issues.push(Issue::new(
                    Severity::Error,
                    "partition",
                    Some(1),
                    format!(
                        "the primary GPT is not usable ({}); using the backup GPT at LBA {lba}",
                        errors.last().cloned().unwrap_or_default()
                    ),
                ));
                return Some((g, ss));
            }
        }
    }
    None
}

/// Primary MBR partitions plus the logical ones of the extended chain.
fn mbr<R: Read + Seek>(
    img: &mut DiscImage<R>,
    s0: &[u8],
    issues: &mut Vec<Issue>,
) -> Vec<Partition> {
    let mut out = Vec::new();
    for (i, &(st, t, lba, n)) in mbr_entries(s0).iter().enumerate() {
        if t == 0 || t == 0xEE {
            continue;
        }
        if is_extended(t) {
            logical(img, lba, &mut out, issues);
            continue;
        }
        let mut p = new_part(
            i as u32 + 1,
            lba * MBR_SECTOR,
            n * MBR_SECTOR,
            format!("0x{t:02X}"),
        );
        p.type_name = mbr_type_name(t).map(str::to_string);
        p.bootable = st == 0x80;
        out.push(p);
    }
    out
}

fn logical<R: Read + Seek>(
    img: &mut DiscImage<R>,
    ext_start: u64,
    out: &mut Vec<Partition>,
    issues: &mut Vec<Issue>,
) {
    let mut seen = HashSet::new();
    let mut ebr = ext_start;
    let mut number = 5;
    while seen.insert(ebr) && seen.len() <= MAX_LOGICAL {
        let s = match img.read_meta(ebr * MBR_SECTOR, MBR_SECTOR) {
            Ok(s) if s[510] == 0x55 && s[511] == 0xAA => s,
            Ok(_) => {
                issues.push(Issue::new(
                    Severity::Error,
                    "partition",
                    Some(ebr),
                    format!("the extended boot record at LBA {ebr} has no signature; logical partitions after it are not listed (try --search)"),
                ));
                return;
            }
            Err(e) => {
                issues.push(Issue::new(
                    Severity::Error,
                    "partition",
                    Some(ebr),
                    format!("the extended boot record at LBA {ebr} is {e}; logical partitions after it are not listed (try --search)"),
                ));
                return;
            }
        };
        let e = mbr_entries(&s);
        let (st, t, lba, n) = e[0];
        if t != 0 && n > 0 {
            let mut p = new_part(
                number,
                (ebr + lba) * MBR_SECTOR,
                n * MBR_SECTOR,
                format!("0x{t:02X}"),
            );
            p.type_name = mbr_type_name(t).map(str::to_string);
            p.bootable = st == 0x80;
            p.logical = true;
            out.push(p);
            number += 1;
        }
        let (_, nt, nlba, _) = e[1];
        if !is_extended(nt) || nlba == 0 {
            return;
        }
        ebr = ext_start + nlba;
    }
    issues.push(Issue::new(
        Severity::Warning,
        "partition",
        None,
        "the extended partition chain loops or is too long; stopped following it",
    ));
}

/// Read the partition table of `img` (opened with offset 0) and recognise
/// the file system of each partition.
pub fn read<R: Read + Seek>(img: &mut DiscImage<R>) -> PartitionTable {
    let mut t = PartitionTable {
        scheme: "unknown".into(),
        partitions: Vec::new(),
        sector_size: MBR_SECTOR,
        disk_id: None,
        issues: Vec::new(),
    };
    let s0 = img.read_meta(0, MBR_SECTOR);
    let protective = s0
        .as_ref()
        .ok()
        .is_some_and(|s| mbr_valid(s) && mbr_entries(s).iter().any(|e| e.1 == 0xEE));
    // GPT: behind a protective MBR, or with sector 0 lost.
    let blank0 = s0.as_ref().map_or(true, |s| s.iter().all(|&b| b == 0));
    if protective || blank0 {
        if let Some((g, ss)) = gpt(img, &mut t.issues) {
            if !protective {
                t.issues.push(Issue::new(
                    Severity::Warning,
                    "partition",
                    Some(0),
                    "sector 0 holds no protective MBR, but a GPT was found",
                ));
            }
            t.scheme = "gpt".into();
            t.sector_size = ss;
            t.disk_id = Some(g.disk_guid);
            t.partitions = g.parts;
        } else if protective {
            t.issues.push(Issue::new(
                Severity::Error,
                "partition",
                Some(1),
                "a protective MBR announces a GPT, but neither the primary nor the backup GPT is \
                 usable (try --search)",
            ));
        }
    }
    if t.scheme == "unknown" {
        match &s0 {
            Err(e) => t.issues.push(Issue::new(
                Severity::Error,
                "partition",
                Some(0),
                format!("sector 0 is {e} (try --search)"),
            )),
            Ok(s) => {
                // A volume at byte 0 (a memory card or stick formatted
                // without a table).
                if let Some(kind) = probe_volume(img) {
                    let len = volume_size(img).unwrap_or(img.size());
                    let mut p = new_part(0, 0, len, "none".into());
                    p.type_name = Some("whole disk".into());
                    p.fs = Some(kind);
                    t.scheme = "none".into();
                    t.partitions.push(p);
                } else if mbr_valid(s) {
                    t.scheme = "mbr".into();
                    t.disk_id = Some(format!("{:08X}", u32le(s, 440)));
                    let s = s.clone();
                    t.partitions = mbr(img, &s, &mut t.issues);
                } else if let Some(kind) = crate::hfs::alternate_kind(img) {
                    // No table, nothing at the start, but an HFS+ alternate
                    // header at the end: a volume whose start was overwritten.
                    let mut p = new_part(0, 0, img.size(), "none".into());
                    p.type_name = Some("whole disk".into());
                    p.fs = Some(kind);
                    t.scheme = "none".into();
                    t.partitions.push(p);
                } else {
                    t.issues.push(Issue::new(
                        Severity::Warning,
                        "partition",
                        Some(0),
                        "no partition table and no file system at the start of the disk (try \
                         --search)",
                    ));
                }
            }
        }
    }
    t.partitions.sort_by_key(|p| (p.offset, p.number));
    check(img, &mut t);
    t
}

/// Recognise file systems and note partitions past the image or overlapping.
fn check<R: Read + Seek>(img: &mut DiscImage<R>, t: &mut PartitionTable) {
    let size = img.size();
    let mut prev_end = 0u64;
    for i in 0..t.partitions.len() {
        let (off, len) = (t.partitions[i].offset, t.partitions[i].length);
        if off.saturating_add(len) > size {
            t.partitions[i].notes.push(format!(
                "extends {} bytes past the end of the image (a partial rescue?)",
                off.saturating_add(len) - size
            ));
        }
        if i > 0 && off < prev_end {
            t.partitions[i]
                .notes
                .push("overlaps the previous partition".into());
            t.issues.push(Issue::new(
                Severity::Warning,
                "partition",
                None,
                format!(
                    "partition {} overlaps the one before it",
                    t.partitions[i].number
                ),
            ));
        }
        prev_end = prev_end.max(off.saturating_add(len));
        if t.partitions[i].fs.is_none() && off < size {
            if let Ok(mut v) = volume(img, off, len) {
                t.partitions[i].fs =
                    probe_volume(&mut v).or_else(|| crate::hfs::alternate_kind(&mut v));
                if let Some(FsKind::Fat32) = t.partitions[i].fs {
                    if crate::fat::boot(&mut v)
                        .is_some_and(|b| b.1 != crate::fat::BootFrom::Primary)
                    {
                        t.partitions[i]
                            .notes
                            .push("its boot sector is lost; the backup boot sector is used".into());
                    }
                }
            }
        }
    }
    t.issues.sort_by_key(|i| std::cmp::Reverse(i.severity));
}

/// Byte offsets where a lost volume may start, ascending: every 512 bytes
/// in the first MiB, then every MiB, every cylinder boundary (16065
/// sectors of the classic 255-head, 63-sector geometry) and every cylinder
/// boundary plus one track (63 sectors).
pub fn candidates(size: u64) -> Vec<u64> {
    const MIB: u64 = 1 << 20;
    const CYL: u64 = 16065 * 512;
    let mut v: Vec<u64> = (0..MIB.min(size)).step_by(512).collect();
    let mut m = MIB;
    while m < size {
        v.push(m);
        m += MIB;
    }
    let mut c = CYL;
    while c < size {
        v.push(c);
        if c + 63 * 512 < size {
            v.push(c + 63 * 512);
        }
        c += CYL;
    }
    v.sort_unstable();
    v.dedup();
    v
}

/// Whether the bytes at a candidate start hint at a volume (a cheap filter
/// before the full probe): a FAT/exFAT/NTFS boot sector, a FAT32 or exFAT
/// backup boot sector, or the superblock magic of ext, XFS, HFS+/HFSX,
/// F2FS, EROFS or APFS (btrfs, whose superblock is at 64 KiB, is checked by
/// the caller).
fn hint(w: &[u8]) -> bool {
    let at = |o: usize, m: &[u8]| w.get(o..o + m.len()) == Some(m);
    let le32_at = |o: usize, m: u32| at(o, &m.to_le_bytes());
    if at(0, b"XFSB")
        || at(32, b"NXSB")
        || ((at(1024, b"H+") || at(1024, b"HX")) && matches!(w.get(1027), Some(4 | 5)))
        || le32_at(1024, crate::f2fs::MAGIC)
        || le32_at(1024, crate::erofs::MAGIC)
    {
        return true;
    }
    let boot = |s: &[u8]| {
        s.len() >= 512
            && ((s[510] == 0x55 && s[511] == 0xAA) || s[0] == 0xEB || s[0] == 0xE9)
            && (&s[3..11] == b"EXFAT   "
                || &s[3..11] == b"NTFS    "
                || crate::fat::Bpb::parse(s).is_some())
    };
    boot(w)
        || w.get(1080..1082) == Some(&[0x53, 0xEF][..])
        || w.get(3072..3584).is_some_and(boot)
        || w.get(6144..6656).is_some_and(boot)
}

/// Search the image for volumes the table does not list. `known` volumes
/// (from the table) are skipped over. `progress(done, total)` is called now
/// and then with byte positions; returning `false` stops the search.
pub fn search<R: Read + Seek>(
    img: &mut DiscImage<R>,
    known: &[Partition],
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Vec<Partition> {
    let size = img.size();
    let mut found: Vec<Partition> = Vec::new();
    let mut skip_to = 0u64;
    let cands = candidates(size);
    for (i, &p) in cands.iter().enumerate() {
        if i % 256 == 0 && !progress(p, size) {
            break;
        }
        // A volume inside a known partition is its own file system's
        // business (an image file stored in it, for example).
        if p < skip_to
            || known
                .iter()
                .any(|k| p >= k.offset && p < k.offset.saturating_add(k.length.max(1)))
        {
            continue;
        }
        let n = 8192.min(size - p);
        let w = match img.read_meta(p, n) {
            Ok(w) => w,
            Err(_) => {
                // Some of it unreadable: assemble what was rescued.
                let mut w = vec![0u8; n as usize];
                for s in (0..n).step_by(512) {
                    if let Ok(b) = img.read_meta(p + s, 512.min(n - s)) {
                        w[s as usize..s as usize + b.len()].copy_from_slice(&b);
                    }
                }
                w
            }
        };
        if !hint(&w)
            && !img
                .read_meta(p.saturating_add(BTRFS_SB + 0x40), 8)
                .is_ok_and(|m| m == b"_BHRfS_M")
        {
            continue;
        }
        let Ok(mut v) = volume(img, p, size - p) else {
            continue;
        };
        let Some(kind) = probe_volume(&mut v) else {
            continue;
        };
        let len = volume_size(&mut v).unwrap_or(size - p);
        drop(v);
        let mut part = new_part(0, p, len, "search".into());
        part.found_by_search = true;
        part.fs = Some(kind);
        part.type_name = Some(format!("{} (found by search)", kind.name()));
        if let Ok(mut v) = volume(img, p, len) {
            if kind == FsKind::Fat32
                && crate::fat::boot(&mut v).is_some_and(|b| b.1 != crate::fat::BootFrom::Primary)
            {
                part.notes
                    .push("found by its backup boot sector (the boot sector is lost)".into());
            }
            if kind == FsKind::ExFat
                && crate::exfat::boot(&mut v).is_some_and(|b| {
                    matches!(
                        b.1,
                        crate::exfat::BootFrom::Backup | crate::exfat::BootFrom::BackupBadChecksum
                    )
                })
            {
                part.notes
                    .push("found by its backup boot region (the main boot region is lost)".into());
            }
        }
        if p.saturating_add(len) > size {
            part.notes.push(format!(
                "extends {} bytes past the end of the image",
                p.saturating_add(len) - size
            ));
        }
        if len > 0 {
            skip_to = p.saturating_add(len);
        }
        found.push(part);
    }
    progress(size, size);
    found
}

/// [`read`], then (with `search`) the volumes the table misses, merged in
/// by offset.
pub fn read_with<R: Read + Seek>(
    img: &mut DiscImage<R>,
    search_lost: bool,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> PartitionTable {
    let mut t = read(img);
    if search_lost {
        let extra = search(img, &t.partitions, progress);
        if !extra.is_empty() {
            t.issues.push(Issue::new(
                Severity::Warning,
                "partition",
                None,
                format!(
                    "{} volume(s) found by searching that the partition table does not list",
                    extra.len()
                ),
            ));
        }
        t.partitions.extend(extra);
        t.partitions.sort_by_key(|p| (p.offset, p.number));
        t.issues.sort_by_key(|i| std::cmp::Reverse(i.severity));
    }
    t
}

#[cfg(test)]
mod tests;
