// SPDX-License-Identifier: GPL-3.0-or-later
//! Microsoft VHDX, read only: fixed, dynamic and differencing disks.
//!
//! Layout (little-endian; GUIDs in their usual mixed-endian form):
//! - 0: file type identifier `vhdxfile` and the creator (UTF-16LE);
//! - 64 KiB and 128 KiB: two 4 KiB headers (`head`, CRC-32C with the checksum field
//!   zero, sequence number, write GUIDs, log GUID, version 1, log offset/length);
//!   the valid one with the higher sequence number is current;
//! - 192 KiB and 256 KiB: two 64 KiB region tables (`regi`, CRC-32C, entries of
//!   GUID, file offset, length, required flag) naming the BAT and metadata regions;
//! - the metadata region: a table (`metadata`) of items by GUID: file parameters
//!   (block size, has-parent), virtual disk size, logical and physical sector size,
//!   virtual disk ID, parent locator (key/value pairs, UTF-16LE);
//! - the BAT: 64-bit entries, state in bits 0-2 and the file offset in MiB in bits
//!   20-63. After every `chunk ratio` payload entries (2^23 × logical sector size ÷
//!   block size) comes one sector bitmap entry. Payload states: 0 not present, 1
//!   undefined, 2 zero, 3 unmapped, 6 fully present, 7 partially present (then the
//!   chunk's sector bitmap, one bit per logical sector, says which sectors are in
//!   this file and which come from the parent).
//!
//! A non-empty log (a log GUID that is not zero) means the file was not closed
//! cleanly and the log must be replayed first: that is refused (this reader never
//! writes), with advice.
//!
//! Provenance: Microsoft Open Specifications, "[MS-VHDX]: Virtual Hard Disk v2
//! (VHDX) File Format" (published under the Microsoft Open Specification Promise).
//! CRC-32C (Castagnoli, reflected polynomial 0x82F63B78) from RFC 3720 appendix B.4.
//! Original code; validated against `qemu-img` (black box) for fixed and dynamic
//! disks, and against 7-Zip for a differencing disk (sector bitmap, least
//! significant bit first; parent locator).

use std::fs::File;
use std::io;
use std::path::Path;

use crate::container::{
    bad, guid_le, le16, le32, le64, pread, pread_vec, resolve_parent, ContainerInfo, ContainerKind,
    Decoder, MAX_TABLE,
};

/// File type identifier.
pub const MAGIC: &[u8; 8] = b"vhdxfile";
/// Largest virtual disk the specification allows (64 TiB).
pub const MAX_SIZE: u64 = 64 << 40;
/// Deepest chain of differencing disks followed.
pub const MAX_DEPTH: usize = 16;

const KIB: u64 = 1024;
const MIB: u64 = 1 << 20;

const BAT_REGION: &str = "2dc27766-f623-4200-9d64-115e9bfd4a08";
const METADATA_REGION: &str = "8b7ca206-4790-4b9a-b8fe-575f050f886e";
const FILE_PARAMETERS: &str = "caa16737-fa36-4d43-b3b6-33f0aa44e76b";
const VIRTUAL_DISK_SIZE: &str = "2fa54224-cd1b-4876-b211-5dbed83bf4b8";
const VIRTUAL_DISK_ID: &str = "beca12ab-b2e6-4523-93ef-c309e000c746";
const LOGICAL_SECTOR_SIZE: &str = "8141bf1d-a96f-4709-ba47-f233a8faab5f";
const PHYSICAL_SECTOR_SIZE: &str = "cda348c7-445d-4471-9cc9-e9885251c556";
const PARENT_LOCATOR: &str = "a8d35f2d-b30b-454d-abf7-d3d84834ab0c";
const VHDX_PARENT_LOCATOR_TYPE: &str = "b04aefb7-d19e-4a81-b789-25b8e9445913";

const fn crc32c_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0x82F6_3B78
            } else {
                c >> 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}
static CRC32C: [u32; 256] = crc32c_table();

/// CRC-32C of `b` with the 4 bytes at `zero_at` taken as zero.
pub fn crc32c(b: &[u8], zero_at: Option<usize>) -> u32 {
    let mut c = !0u32;
    for (i, &x) in b.iter().enumerate() {
        let x = match zero_at {
            Some(z) if (z..z + 4).contains(&i) => 0,
            _ => x,
        };
        c = CRC32C[((c ^ u32::from(x)) & 0xFF) as usize] ^ (c >> 8);
    }
    !c
}

fn guid_at(b: &[u8], at: usize) -> String {
    let mut g = [0u8; 16];
    g.copy_from_slice(&b[at..at + 16]);
    guid_le(&g)
}

struct Header {
    seq: u64,
    data_write: String,
    log_guid: [u8; 16],
    version: u16,
}

fn header(b: &[u8]) -> Option<Header> {
    if &b[..4] != b"head" || crc32c(&b[..4096], Some(4)) != le32(b, 4) {
        return None;
    }
    let mut log_guid = [0u8; 16];
    log_guid.copy_from_slice(&b[48..64]);
    Some(Header {
        seq: le64(b, 8),
        data_write: guid_at(b, 32),
        log_guid,
        version: le16(b, 66),
    })
}

/// An opened VHDX.
pub struct Vhdx {
    f: File,
    len: u64,
    size: u64,
    block: u64,
    sector: u64,
    chunk_ratio: u64,
    bat: Vec<u64>,
    parent: Option<Box<Vhdx>>,
    /// Cached sector bitmap (chunk index, 1 MiB bitmap).
    bitmap: Option<(u64, Vec<u8>)>,
    fixed: bool,
    fields: Vec<(String, String)>,
    parents: Vec<String>,
    notes: Vec<String>,
    data_write: String,
}

fn unsupported(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, msg)
}

impl Vhdx {
    /// Opens a VHDX. `depth` counts the differencing levels above.
    pub fn open(path: &Path, f: File, len: u64, depth: usize) -> io::Result<Vhdx> {
        if len < 320 * KIB {
            return Err(bad("shorter than the VHDX headers and region tables"));
        }
        let mut ident = [0u8; 8];
        pread(&f, 0, &mut ident)?;
        if &ident != MAGIC {
            return Err(bad("no VHDX file type identifier"));
        }
        let mut hb = vec![0u8; 4096];
        let mut best: Option<Header> = None;
        for at in [64 * KIB, 128 * KIB] {
            pread(&f, at, &mut hb)?;
            if let Some(h) = header(&hb) {
                if best.as_ref().is_none_or(|b| h.seq > b.seq) {
                    best = Some(h);
                }
            }
        }
        let h = best.ok_or_else(|| bad("neither VHDX header is valid (CRC-32C)"))?;
        if h.version != 1 {
            return Err(unsupported(format!(
                "VHDX version {} (only 1 is defined)",
                h.version
            )));
        }
        if h.log_guid != [0; 16] {
            return Err(unsupported(
                "the VHDX log holds entries that were never applied (the file was not \
                 closed cleanly); this read-only reader does not replay logs. Replay it on a \
                 copy first, for example with `qemu-img check -r all COPY.vhdx`"
                    .into(),
            ));
        }
        // Region table.
        let mut rt = vec![0u8; 64 * KIB as usize];
        let mut regions = None;
        for at in [192 * KIB, 256 * KIB] {
            pread(&f, at, &mut rt)?;
            if &rt[..4] == b"regi" && crc32c(&rt, Some(4)) == le32(&rt, 4) {
                regions = Some(rt.clone());
                break;
            }
        }
        let rt = regions.ok_or_else(|| bad("neither VHDX region table is valid (CRC-32C)"))?;
        let count = le32(&rt, 8) as usize;
        if count > 2047 {
            return Err(bad(format!("{count} region table entries (at most 2047)")));
        }
        let (mut bat_r, mut meta_r) = (None, None);
        for i in 0..count {
            let e = &rt[16 + 32 * i..48 + 32 * i];
            let g = guid_at(e, 0);
            let (off, l, req) = (le64(e, 16), u64::from(le32(e, 24)), le32(e, 28) & 1 != 0);
            if off.checked_add(l).is_none_or(|x| x > len) {
                return Err(bad(format!("region {g} lies outside the file")));
            }
            match g.as_str() {
                BAT_REGION => bat_r = Some((off, l)),
                METADATA_REGION => meta_r = Some((off, l)),
                _ if req => return Err(unsupported(format!("required region {g} is unknown"))),
                _ => {}
            }
        }
        let (bat_off, bat_len) = bat_r.ok_or_else(|| bad("no BAT region"))?;
        let (meta_off, meta_len) = meta_r.ok_or_else(|| bad("no metadata region"))?;
        let meta = pread_vec(&f, meta_off, meta_len, MAX_TABLE, "metadata region")?;
        if meta.len() < 32 || &meta[..8] != b"metadata" {
            return Err(bad("no metadata table"));
        }
        let n = le16(&meta, 10) as usize;
        if n > 2047 || 32 + 32 * n > meta.len() {
            return Err(bad(format!("{n} metadata entries do not fit the table")));
        }
        let item = |want: &str| -> io::Result<Option<&[u8]>> {
            for i in 0..n {
                let e = &meta[32 + 32 * i..64 + 32 * i];
                if guid_at(e, 0) == want {
                    let (o, l) = (le32(e, 16) as usize, le32(e, 20) as usize);
                    return meta.get(o..o.saturating_add(l)).map(Some).ok_or_else(|| {
                        bad(format!("metadata item {want} lies outside its region"))
                    });
                }
            }
            Ok(None)
        };
        for i in 0..n {
            let e = &meta[32 + 32 * i..64 + 32 * i];
            let g = guid_at(e, 0);
            let required = le32(e, 24) & 4 != 0;
            let known = [
                FILE_PARAMETERS,
                VIRTUAL_DISK_SIZE,
                VIRTUAL_DISK_ID,
                LOGICAL_SECTOR_SIZE,
                PHYSICAL_SECTOR_SIZE,
                PARENT_LOCATOR,
            ];
            if required && !known.contains(&g.as_str()) {
                return Err(unsupported(format!(
                    "required metadata item {g} is unknown"
                )));
            }
        }
        let need = |g: &str, name: &str, l: usize| -> io::Result<Vec<u8>> {
            match item(g)? {
                Some(b) if b.len() >= l => Ok(b.to_vec()),
                _ => Err(bad(format!("metadata item '{name}' is missing or short"))),
            }
        };
        let fp = need(FILE_PARAMETERS, "file parameters", 8)?;
        let block = u64::from(le32(&fp, 0));
        let leave_allocated = le32(&fp, 4) & 1 != 0;
        let has_parent = le32(&fp, 4) & 2 != 0;
        if !(MIB..=256 * MIB).contains(&block) || !block.is_power_of_two() {
            return Err(bad(format!(
                "block size {block} (1 MiB to 256 MiB, a power of two)"
            )));
        }
        let size = le64(&need(VIRTUAL_DISK_SIZE, "virtual disk size", 8)?, 0);
        let sector = u64::from(le32(
            &need(LOGICAL_SECTOR_SIZE, "logical sector size", 4)?,
            0,
        ));
        let phys = item(PHYSICAL_SECTOR_SIZE)?
            .filter(|b| b.len() >= 4)
            .map(|b| le32(b, 0));
        if sector != 512 && sector != 4096 {
            return Err(bad(format!("logical sector size {sector} (512 or 4096)")));
        }
        if size > MAX_SIZE || !size.is_multiple_of(sector) {
            return Err(bad(format!(
                "virtual size {size} (at most 64 TiB, a multiple of the sector size)"
            )));
        }
        let chunk_ratio = (1u64 << 23) * sector / block;
        let data_blocks = size.div_ceil(block);
        let entries = if has_parent {
            data_blocks.div_ceil(chunk_ratio) * (chunk_ratio + 1)
        } else if data_blocks == 0 {
            0
        } else {
            data_blocks + (data_blocks - 1) / chunk_ratio
        };
        if entries * 8 > bat_len {
            return Err(bad(format!(
                "the BAT region holds {} entries, {entries} needed",
                bat_len / 8
            )));
        }
        let raw = pread_vec(&f, bat_off, entries * 8, MAX_TABLE, "BAT")?;
        let bat: Vec<u64> = raw.as_chunks::<8>().0.iter().map(|c| le64(c, 0)).collect();
        let mut notes = Vec::new();
        let mut present = 0u64;
        for (i, &e) in bat.iter().enumerate() {
            let state = e & 7;
            let off = (e >> 20) * MIB;
            let is_bitmap = (i as u64 + 1).is_multiple_of(chunk_ratio + 1);
            let in_file = if is_bitmap { state == 6 } else { state >= 6 };
            if in_file {
                if !is_bitmap {
                    present += 1;
                }
                let l = if is_bitmap { MIB } else { block };
                if off < 1024 * KIB || off >= len {
                    return Err(bad(format!("BAT entry {i} points outside the file")));
                }
                if off + l > len {
                    notes.push(format!(
                        "BAT entry {i}: its block is cut short by the end of the file"
                    ));
                }
            }
            if !is_bitmap && state == 7 && !has_parent {
                return Err(bad(format!(
                    "BAT entry {i} is partially present in a disk without a parent"
                )));
            }
        }
        notes.truncate(16);
        let mut creator = vec![0u8; 512];
        pread(&f, 8, &mut creator)?;
        let creator: Vec<u16> = creator
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&u| u != 0)
            .collect();
        let mut fields = vec![
            ("virtual size".into(), size.to_string()),
            ("block size".into(), block.to_string()),
            ("logical sector size".into(), sector.to_string()),
            (
                "blocks present".into(),
                format!("{present} of {data_blocks}"),
            ),
            ("creator".into(), String::from_utf16_lossy(&creator)),
        ];
        if let Some(p) = phys {
            fields.insert(3, ("physical sector size".into(), p.to_string()));
        }
        if let Some(id) = item(VIRTUAL_DISK_ID)?.filter(|b| b.len() >= 16) {
            fields.push(("virtual disk id".into(), guid_at(id, 0)));
        }
        let mut v = Vhdx {
            f,
            len,
            size,
            block,
            sector,
            chunk_ratio,
            bat,
            parent: None,
            bitmap: None,
            fixed: leave_allocated && !has_parent,
            fields,
            parents: Vec::new(),
            notes,
            data_write: h.data_write.clone(),
        };
        if has_parent {
            if depth >= MAX_DEPTH {
                return Err(bad(format!(
                    "more than {MAX_DEPTH} levels of differencing disks"
                )));
            }
            let loc = item(PARENT_LOCATOR)?
                .ok_or_else(|| bad("differencing disk without a parent locator"))?;
            let kv = parent_locator(loc)?;
            let get = |k: &str| kv.iter().find(|(a, _)| a == k).map(|(_, b)| b.clone());
            let linkage = get("parent_linkage").unwrap_or_default();
            let names: Vec<String> = ["relative_path", "absolute_win32_path", "volume_path"]
                .iter()
                .filter_map(|k| get(k))
                .collect();
            v.fields.push(("parent linkage".into(), linkage.clone()));
            let pp = names
                .iter()
                .find_map(|n| resolve_parent(path, n))
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!(
                            "the parent disk is not found (tried: {}); put it beside the child",
                            names.join(", ")
                        ),
                    )
                })?;
            let pm = std::fs::metadata(&pp)?;
            if !pm.is_file() {
                return Err(bad(format!(
                    "parent {} is not a regular file",
                    pp.display()
                )));
            }
            let p = Vhdx::open(&pp, File::open(&pp)?, pm.len(), depth + 1)?;
            let norm = |s: &str| {
                s.trim_matches(|c| c == '{' || c == '}')
                    .to_ascii_lowercase()
            };
            if norm(&linkage) != norm(&p.data_write) {
                return Err(bad(format!(
                    "parent {} has data write GUID {}, the child expects {}",
                    pp.display(),
                    p.data_write,
                    linkage
                )));
            }
            if p.sector != sector {
                return Err(bad(
                    "the parent's logical sector size differs from the child's",
                ));
            }
            v.parents.push(pp.display().to_string());
            v.parents.extend(p.parents.iter().cloned());
            v.parent = Some(Box::new(p));
        }
        Ok(v)
    }

    /// The description for `inspect`.
    pub fn info(&self) -> ContainerInfo {
        ContainerInfo {
            kind: ContainerKind::Vhdx,
            path: String::new(),
            file_bytes: 0,
            size: self.size,
            variant: if self.parent.is_some() {
                "differencing".into()
            } else if self.fixed {
                "fixed".into()
            } else {
                "dynamic".into()
            },
            fields: self.fields.clone(),
            parents: self.parents.clone(),
            notes: self.notes.clone(),
        }
    }

    fn file_read(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        let avail = self.len.saturating_sub(off).min(buf.len() as u64) as usize;
        if avail > 0 {
            pread(&self.f, off, &mut buf[..avail])?;
        }
        buf[avail..].fill(0);
        Ok(())
    }
}

fn utf16le(b: &[u8]) -> String {
    let u: Vec<u16> = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&u)
}

/// The key/value pairs of a parent locator item.
fn parent_locator(b: &[u8]) -> io::Result<Vec<(String, String)>> {
    if b.len() < 20 || guid_at(b, 0) != VHDX_PARENT_LOCATOR_TYPE {
        return Err(unsupported("parent locator of an unknown type".into()));
    }
    let n = le16(b, 18) as usize;
    let mut out = Vec::new();
    for i in 0..n {
        let at = 20 + 12 * i;
        let e = b
            .get(at..at + 12)
            .ok_or_else(|| bad("parent locator entries are cut short"))?;
        let (ko, vo) = (le32(e, 0) as usize, le32(e, 4) as usize);
        let (kl, vl) = (le16(e, 8) as usize, le16(e, 10) as usize);
        let k = b
            .get(ko..ko + kl)
            .ok_or_else(|| bad("parent locator key outside the item"))?;
        let v = b
            .get(vo..vo + vl)
            .ok_or_else(|| bad("parent locator value outside the item"))?;
        out.push((utf16le(k), utf16le(v)));
    }
    Ok(out)
}

impl Decoder for Vhdx {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        let want = self.size.saturating_sub(off).min(buf.len() as u64);
        if want == 0 {
            return Ok(0);
        }
        let b = off / self.block;
        let in_block = off % self.block;
        let n = (self.block - in_block).min(want) as usize;
        let buf = &mut buf[..n];
        let idx = (b + b / self.chunk_ratio) as usize;
        let e = self.bat.get(idx).copied().unwrap_or(0);
        let state = e & 7;
        let foff = (e >> 20) * MIB;
        match state {
            6 => {
                self.file_read(foff + in_block, buf)?;
                Ok(n)
            }
            7 => {
                // Sector by sector runs from this file or the parent.
                let chunk = b / self.chunk_ratio;
                let bm_idx = (chunk * (self.chunk_ratio + 1) + self.chunk_ratio) as usize;
                let be = self.bat.get(bm_idx).copied().unwrap_or(0);
                if self.bitmap.as_ref().is_none_or(|(c, _)| *c != chunk) {
                    let mut bm = vec![0u8; MIB as usize];
                    if be & 7 == 6 {
                        self.file_read((be >> 20) * MIB, &mut bm)?;
                    }
                    self.bitmap = Some((chunk, bm));
                }
                let first = off / self.sector;
                let per_chunk = self.chunk_ratio * self.block / self.sector;
                let bm = self.bitmap.as_ref().map_or(&[][..], |(_, v)| v.as_slice());
                let bit = |s: u64| {
                    let s = s % per_chunk;
                    bm.get((s / 8) as usize)
                        .is_some_and(|x| x >> (s % 8) & 1 != 0)
                };
                let mine = bit(first);
                let mut end = (first + 1) * self.sector;
                while end < off + n as u64 && bit(end / self.sector) == mine {
                    end += self.sector;
                }
                let m = (end - off).min(n as u64) as usize;
                if mine {
                    self.file_read(foff + in_block, &mut buf[..m])?;
                } else {
                    self.parent_read(off, &mut buf[..m])?;
                }
                Ok(m)
            }
            0 if self.parent.is_some() => {
                self.parent_read(off, buf)?;
                Ok(n)
            }
            _ => {
                buf.fill(0);
                Ok(n)
            }
        }
    }
}

impl Vhdx {
    fn parent_read(&mut self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        let Some(p) = self.parent.as_mut() else {
            buf.fill(0);
            return Ok(());
        };
        let mut got = 0;
        while got < buf.len() {
            let n = p.read_at(off + got as u64, &mut buf[got..])?;
            if n == 0 {
                buf[got..].fill(0);
                break;
            }
            got += n;
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::container::open;
    use crate::container::testutil::mutations;
    use crate::vhd::tests::tmp;
    use std::io::Read;

    fn guid_bytes(s: &str) -> [u8; 16] {
        let h: Vec<u8> = s
            .replace('-', "")
            .as_bytes()
            .chunks(2)
            .map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 16).unwrap())
            .collect();
        let mut g = [0u8; 16];
        g[..4].copy_from_slice(&[h[3], h[2], h[1], h[0]]);
        g[4..6].copy_from_slice(&[h[5], h[4]]);
        g[6..8].copy_from_slice(&[h[7], h[6]]);
        g[8..].copy_from_slice(&h[8..]);
        g
    }

    /// A VHDX with 1 MiB blocks; `blocks` = (payload block, data, partially
    /// present sector bitmap for its chunk).
    pub fn build(
        size: u64,
        blocks: &[(u64, Vec<u8>)],
        partial: Option<(Vec<u8>, &str, &str)>,
        data_write: &str,
    ) -> Vec<u8> {
        let block = MIB;
        let has_parent = partial.is_some();
        let mut f = vec![0u8; 4 * MIB as usize];
        f[..8].copy_from_slice(MAGIC);
        for (i, u) in "dstest".encode_utf16().enumerate() {
            f[8 + 2 * i..10 + 2 * i].copy_from_slice(&u.to_le_bytes());
        }
        for (k, at) in [64 * KIB, 128 * KIB].into_iter().enumerate() {
            let h = &mut f[at as usize..(at + 4096) as usize];
            h[..4].copy_from_slice(b"head");
            h[8..16].copy_from_slice(&(k as u64 + 1).to_le_bytes());
            h[32..48].copy_from_slice(&guid_bytes(data_write));
            h[66..68].copy_from_slice(&1u16.to_le_bytes());
            h[68..72].copy_from_slice(&(MIB as u32).to_le_bytes());
            h[72..80].copy_from_slice(&MIB.to_le_bytes());
            let c = crc32c(h, Some(4));
            h[4..8].copy_from_slice(&c.to_le_bytes());
        }
        let (meta_off, bat_off) = (2 * MIB, 3 * MIB);
        for at in [192 * KIB, 256 * KIB] {
            let r = &mut f[at as usize..(at + 64 * KIB) as usize];
            r[..4].copy_from_slice(b"regi");
            r[8..12].copy_from_slice(&2u32.to_le_bytes());
            r[16..32].copy_from_slice(&guid_bytes(BAT_REGION));
            r[32..40].copy_from_slice(&bat_off.to_le_bytes());
            r[40..44].copy_from_slice(&(MIB as u32).to_le_bytes());
            r[44..48].copy_from_slice(&1u32.to_le_bytes());
            r[48..64].copy_from_slice(&guid_bytes(METADATA_REGION));
            r[64..72].copy_from_slice(&meta_off.to_le_bytes());
            r[72..76].copy_from_slice(&(MIB as u32).to_le_bytes());
            r[76..80].copy_from_slice(&1u32.to_le_bytes());
            let c = crc32c(r, Some(4));
            r[4..8].copy_from_slice(&c.to_le_bytes());
        }
        // Metadata.
        let m = &mut f[meta_off as usize..(meta_off + MIB) as usize];
        m[..8].copy_from_slice(b"metadata");
        let mut items: Vec<(&str, Vec<u8>)> = vec![
            (FILE_PARAMETERS, {
                let mut v = (block as u32).to_le_bytes().to_vec();
                v.extend_from_slice(&(if has_parent { 2u32 } else { 0 }).to_le_bytes());
                v
            }),
            (VIRTUAL_DISK_SIZE, size.to_le_bytes().to_vec()),
            (LOGICAL_SECTOR_SIZE, 512u32.to_le_bytes().to_vec()),
            (PHYSICAL_SECTOR_SIZE, 4096u32.to_le_bytes().to_vec()),
        ];
        if let Some((_, linkage, rel)) = &partial {
            let mut v = guid_bytes(VHDX_PARENT_LOCATOR_TYPE).to_vec();
            v.extend_from_slice(&[0, 0, 2, 0]);
            let enc =
                |s: &str| -> Vec<u8> { s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect() };
            let kvs = [
                ("parent_linkage", linkage.to_string()),
                ("relative_path", rel.to_string()),
            ];
            let mut strings = Vec::new();
            let base = 20 + 12 * kvs.len();
            for (k, val) in kvs {
                let (k, val) = (enc(k), enc(&val));
                let ko = base + strings.len();
                strings.extend_from_slice(&k);
                let vo = base + strings.len();
                strings.extend_from_slice(&val);
                v.extend_from_slice(&(ko as u32).to_le_bytes());
                v.extend_from_slice(&(vo as u32).to_le_bytes());
                v.extend_from_slice(&(k.len() as u16).to_le_bytes());
                v.extend_from_slice(&(val.len() as u16).to_le_bytes());
            }
            v.extend_from_slice(&strings);
            items.push((PARENT_LOCATOR, v));
        }
        m[10..12].copy_from_slice(&(items.len() as u16).to_le_bytes());
        let mut data_at = 64 * KIB as usize;
        for (i, (g, v)) in items.iter().enumerate() {
            let e = &mut m[32 + 32 * i..64 + 32 * i];
            e[..16].copy_from_slice(&guid_bytes(g));
            e[16..20].copy_from_slice(&(data_at as u32).to_le_bytes());
            e[20..24].copy_from_slice(&(v.len() as u32).to_le_bytes());
            e[24..28].copy_from_slice(&4u32.to_le_bytes());
            m[data_at..data_at + v.len()].copy_from_slice(v);
            data_at += v.len().div_ceil(8) * 8;
        }
        // BAT and blocks.
        let ratio = (1u64 << 23) * 512 / block;
        for (b, d) in blocks {
            let at = f.len() as u64;
            let mut d = d.clone();
            d.resize(block as usize, 0);
            f.extend_from_slice(&d);
            let idx = b + b / ratio;
            let state = if partial.is_some() { 7 } else { 6 };
            let e: u64 = state | ((at / MIB) << 20);
            let o = (bat_off + idx * 8) as usize;
            f[o..o + 8].copy_from_slice(&e.to_le_bytes());
        }
        if let Some((bm, _, _)) = partial {
            let at = f.len() as u64;
            let mut bm = bm;
            bm.resize(MIB as usize, 0);
            f.extend_from_slice(&bm);
            let e: u64 = 6 | ((at / MIB) << 20);
            let o = (bat_off + ratio * 8) as usize;
            f[o..o + 8].copy_from_slice(&e.to_le_bytes());
        }
        f
    }

    fn read_all(p: &Path) -> Vec<u8> {
        let (_, mut r) = open(p).unwrap().unwrap();
        let mut v = Vec::new();
        r.read_to_end(&mut v).unwrap();
        v
    }

    #[test]
    fn crc32c_check_value() {
        assert_eq!(crc32c(b"123456789", None), 0xE306_9283);
    }

    #[test]
    fn dynamic_and_differencing() {
        let d = tmp("vhdx1");
        let blk: Vec<u8> = (0..MIB as usize).map(|i| (i % 251) as u8).collect();
        let parent_guid = "11111111-2222-3333-4444-555555555555";
        let p = build(3 * MIB, &[(1, blk.clone())], None, parent_guid);
        std::fs::write(d.join("p.vhdx"), &p).unwrap();
        let got = read_all(&d.join("p.vhdx"));
        assert_eq!(got.len(), 3 * MIB as usize);
        assert!(got[..MIB as usize].iter().all(|&b| b == 0));
        assert_eq!(&got[MIB as usize..2 * MIB as usize], &blk[..]);

        // Child: block 1 partially present, sectors 0 and 3 of block 1 (global
        // sectors 2048 and 2051) from the child.
        let mut bm = vec![0u8; 2048 / 8 + 1];
        bm[2048 / 8] = 0b0000_1001;
        let c = build(
            3 * MIB,
            &[(1, vec![0xEE; MIB as usize])],
            Some((bm, &format!("{{{parent_guid}}}"), ".\\p.vhdx")),
            "99999999-2222-3333-4444-555555555555",
        );
        std::fs::write(d.join("c.vhdx"), &c).unwrap();
        let got = read_all(&d.join("c.vhdx"));
        let mut want = vec![0u8; 3 * MIB as usize];
        want[MIB as usize..2 * MIB as usize].copy_from_slice(&blk);
        want[MIB as usize..MIB as usize + 512].fill(0xEE);
        want[MIB as usize + 1536..MIB as usize + 2048].fill(0xEE);
        assert_eq!(got, want);
        let (info, _) = open(&d.join("c.vhdx")).unwrap().unwrap();
        assert_eq!(info.variant, "differencing");
    }

    #[test]
    fn hostile_inputs_do_not_panic() {
        let d = tmp("vhdx2");
        let good = build(
            2 * MIB,
            &[(0, vec![7u8; MIB as usize])],
            None,
            "11111111-2222-3333-4444-555555555555",
        );
        // Mutate only the structural first 4 MiB densely; truncations everywhere.
        let head = &good[..4 * MIB as usize];
        for (i, mut m) in mutations(head, 5, 200).into_iter().enumerate() {
            if m.len() == head.len() {
                m.extend_from_slice(&good[4 * MIB as usize..]);
            }
            let p = d.join(format!("m{i}.vhdx"));
            std::fs::write(&p, &m).unwrap();
            if let Ok(Some((info, mut r))) = open(&p) {
                let mut buf = vec![0u8; 1 << 16];
                let mut left = info.size.min(4 << 20);
                while left > 0 {
                    match r.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => left = left.saturating_sub(n as u64),
                    }
                }
            }
            let _ = std::fs::remove_file(&p);
        }
    }
}
