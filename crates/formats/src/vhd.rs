// SPDX-License-Identifier: GPL-3.0-or-later
//! Microsoft Virtual Hard Disk (VHD): fixed, dynamic and differencing disks, read
//! only.
//!
//! Layout (all fields big-endian):
//! - a 512-byte footer at the end of the file (`conectix`, disk type, current size,
//!   checksum = one's complement of the byte sum with the checksum field zero); a
//!   dynamic or differencing disk also has a copy at offset 0;
//! - fixed: the data, then the footer;
//! - dynamic/differencing: a 1024-byte dynamic header (`cxsparse`) at the footer's
//!   data offset, with the block allocation table (BAT, one 32-bit sector number
//!   per block, `FFFFFFFF` = not allocated), the block size, the parent's unique ID
//!   and name and eight parent locators. Each allocated block is a sector bitmap
//!   (one bit per 512-byte sector, most significant bit first, padded to whole
//!   sectors) then the data. In a differencing disk a clear bit (or an unallocated
//!   block) means the sector comes from the parent.
//!
//! Parents are found through the locators (`W2ru` relative, `W2ku` absolute,
//! UTF-16LE; `MacX` file URL, UTF-8) or the parent's name beside the child, and
//! must carry the unique ID the child records.
//!
//! Provenance: Microsoft "Virtual Hard Disk Image Format Specification", version
//! 1.0 (2006, published under the Microsoft Open Specification Promise). Original
//! code; validated against `qemu-img` (black box) for fixed and dynamic disks.

use std::fs::File;
use std::io;
use std::path::Path;

use crate::container::{
    bad, be16, be32, be64, guid_le, hex, pread, pread_vec, resolve_parent, ContainerInfo,
    ContainerKind, Decoder, MAX_TABLE,
};

/// Footer cookie.
pub const COOKIE: &[u8; 8] = b"conectix";
/// Dynamic header cookie.
pub const DYN_COOKIE: &[u8; 8] = b"cxsparse";
/// Largest disk the specification allows (2040 GiB); larger sizes are refused.
pub const MAX_SIZE: u64 = 2040 << 30;
/// Deepest chain of differencing disks followed.
pub const MAX_DEPTH: usize = 16;

const SECTOR: u64 = 512;

fn checksum(b: &[u8], field: usize) -> u32 {
    let sum = b
        .iter()
        .enumerate()
        .filter(|(i, _)| !(field..field + 4).contains(i))
        .fold(0u32, |s, (_, &x)| s.wrapping_add(u32::from(x)));
    !sum
}

/// Whether `b` (512 bytes) is a VHD footer with a valid checksum.
pub fn is_footer(b: &[u8]) -> bool {
    b.len() >= 512 && &b[..8] == COOKIE && checksum(&b[..512], 64) == be32(b, 64)
}

/// The disk type field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskType {
    /// 2.
    Fixed,
    /// 3.
    Dynamic,
    /// 4.
    Differencing,
}

impl DiskType {
    fn name(self) -> &'static str {
        match self {
            DiskType::Fixed => "fixed",
            DiskType::Dynamic => "dynamic",
            DiskType::Differencing => "differencing",
        }
    }
}

struct Sparse {
    bat: Vec<u32>,
    block: u64,
    bitmap_bytes: u64,
    parent: Option<Box<Vhd>>,
    /// Cached bitmap of one block (block index, bitmap).
    bitmap: Option<(u64, Vec<u8>)>,
}

/// An opened VHD.
pub struct Vhd {
    f: File,
    size: u64,
    /// End of the data in the file (a fixed disk's footer starts here).
    data_end: u64,
    disk_type: DiskType,
    sparse: Option<Sparse>,
    fields: Vec<(String, String)>,
    parents: Vec<String>,
    notes: Vec<String>,
}

fn utf16(b: &[u8], big_endian: bool) -> String {
    let units: Vec<u16> = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| {
            if big_endian {
                u16::from_be_bytes([c[0], c[1]])
            } else {
                u16::from_le_bytes([c[0], c[1]])
            }
        })
        .take_while(|&u| u != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

impl Vhd {
    /// Opens a VHD whose footer is the file's last 512 bytes. `depth` counts the
    /// differencing levels above (0 for the disk given by the user).
    pub fn open(path: &Path, f: File, len: u64, depth: usize) -> io::Result<Vhd> {
        if len < 512 {
            return Err(bad("shorter than a VHD footer"));
        }
        let mut footer = [0u8; 512];
        pread(&f, len - 512, &mut footer)?;
        if &footer[..8] != COOKIE {
            return Err(bad("no VHD footer (conectix) at the end of the file"));
        }
        if checksum(&footer, 64) != be32(&footer, 64) {
            return Err(bad("the VHD footer checksum does not match"));
        }
        let version = be32(&footer, 12);
        if version >> 16 != 1 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("VHD file format version {version:#010x} (only 1.x is defined)"),
            ));
        }
        let size = be64(&footer, 48);
        if size > MAX_SIZE {
            return Err(bad(format!(
                "declared size {size} is larger than the 2040 GiB a VHD can hold"
            )));
        }
        let disk_type = match be32(&footer, 60) {
            2 => DiskType::Fixed,
            3 => DiskType::Dynamic,
            4 => DiskType::Differencing,
            t => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!("VHD disk type {t} (2 fixed, 3 dynamic, 4 differencing)"),
                ))
            }
        };
        let geo = be32(&footer, 56);
        let creator = String::from_utf8_lossy(&footer[28..32]).trim().to_string();
        let mut uid = [0u8; 16];
        uid.copy_from_slice(&footer[68..84]);
        let mut fields = vec![
            ("disk type".into(), disk_type.name().to_string()),
            ("virtual size".into(), size.to_string()),
            (
                "geometry (C/H/S)".into(),
                format!("{}/{}/{}", geo >> 16, (geo >> 8) & 0xFF, geo & 0xFF),
            ),
            (
                "creator".into(),
                format!("{creator} {}.{}", be16(&footer, 32), be16(&footer, 34)),
            ),
            ("unique id".into(), hex(&uid)),
        ];
        let mut notes = Vec::new();
        if footer[84] != 0 {
            notes.push("the disk is marked as holding a saved state".into());
        }
        let mut v = Vhd {
            f,
            size,
            data_end: len - 512,
            disk_type,
            sparse: None,
            fields: Vec::new(),
            parents: Vec::new(),
            notes: Vec::new(),
        };
        if disk_type == DiskType::Fixed {
            if len - 512 < size {
                notes.push(format!(
                    "the file holds {} data bytes, less than the declared {size}; the rest \
                     reads as zeros",
                    len - 512
                ));
            }
        } else {
            let dyn_off = be64(&footer, 16);
            if dyn_off.checked_add(1024).is_none_or(|e| e > len) {
                return Err(bad(format!(
                    "the dynamic header offset {dyn_off} is outside the file"
                )));
            }
            let mut h = [0u8; 1024];
            pread(&v.f, dyn_off, &mut h)?;
            if &h[..8] != DYN_COOKIE {
                return Err(bad("no dynamic disk header (cxsparse)"));
            }
            if checksum(&h, 36) != be32(&h, 36) {
                return Err(bad("the dynamic disk header checksum does not match"));
            }
            let bat_off = be64(&h, 16);
            let entries = u64::from(be32(&h, 28));
            let block = u64::from(be32(&h, 32));
            if block < SECTOR || !block.is_power_of_two() || block > 256 << 20 {
                return Err(bad(format!(
                    "block size {block} is not a power of two \
                                         from 512 bytes to 256 MiB"
                )));
            }
            if entries.saturating_mul(block) < size {
                return Err(bad(format!(
                    "{entries} blocks of {block} bytes do not cover the size {size}"
                )));
            }
            let bat_len = entries * 4;
            if bat_off.checked_add(bat_len).is_none_or(|e| e > len) {
                return Err(bad("the block allocation table lies outside the file"));
            }
            let raw = pread_vec(&v.f, bat_off, bat_len, MAX_TABLE, "block allocation table")?;
            let bat: Vec<u32> = raw.as_chunks::<4>().0.iter().map(|c| be32(c, 0)).collect();
            let bitmap_bytes = (block / SECTOR).div_ceil(8).div_ceil(SECTOR) * SECTOR;
            let used = bat.iter().filter(|&&b| b != u32::MAX).count();
            for (i, &b) in bat.iter().enumerate() {
                if b != u32::MAX
                    && (u64::from(b) * SECTOR)
                        .checked_add(bitmap_bytes + block)
                        .is_none_or(|e| e > len)
                {
                    // A block cut short by truncation reads zeros past the end;
                    // one that starts beyond it is an error.
                    if u64::from(b) * SECTOR >= len {
                        return Err(bad(format!("block {i} starts beyond the end of the file")));
                    }
                    notes.push(format!("block {i} is cut short by the end of the file"));
                }
            }
            fields.push(("block size".into(), block.to_string()));
            fields.push((
                "blocks allocated".into(),
                format!("{used} of {}", size.div_ceil(block)),
            ));
            let mut parent = None;
            if disk_type == DiskType::Differencing {
                let mut puid = [0u8; 16];
                puid.copy_from_slice(&h[40..56]);
                let pname = utf16(&h[64..576], true);
                fields.push(("parent name".into(), pname.clone()));
                fields.push(("parent unique id".into(), hex(&puid)));
                if depth >= MAX_DEPTH {
                    return Err(bad(format!(
                        "more than {MAX_DEPTH} levels of differencing disks"
                    )));
                }
                let mut names = Vec::new();
                for k in 0..8 {
                    let e = &h[576 + 24 * k..600 + 24 * k];
                    let code = &e[..4];
                    let dlen = u64::from(be32(e, 8));
                    let doff = be64(e, 16);
                    if code == [0; 4] || dlen == 0 || dlen > 4096 {
                        continue;
                    }
                    if doff.checked_add(dlen).is_none_or(|x| x > len) {
                        notes.push(format!("parent locator {k} points outside the file"));
                        continue;
                    }
                    let mut d = vec![0u8; dlen as usize];
                    pread(&v.f, doff, &mut d)?;
                    let name = match code {
                        b"W2ru" | b"W2ku" => utf16(&d, false),
                        b"MacX" | b"Wi2r" | b"Wi2k" => String::from_utf8_lossy(&d)
                            .trim_end_matches('\0')
                            .to_string(),
                        _ => continue,
                    };
                    names.push(name);
                }
                names.push(pname.clone());
                let found = names.iter().find_map(|n| resolve_parent(path, n));
                let Some(pp) = found else {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!(
                            "the parent disk is not found (tried: {}); put it beside the \
                             child",
                            names.join(", ")
                        ),
                    ));
                };
                let pm = std::fs::metadata(&pp)?;
                if !pm.is_file() {
                    return Err(bad(format!(
                        "parent {} is not a regular file",
                        pp.display()
                    )));
                }
                let pf = File::open(&pp)?;
                let p = Vhd::open(&pp, pf, pm.len(), depth + 1)?;
                let mut tail = [0u8; 512];
                pread(&p.f, pm.len() - 512, &mut tail)?;
                if tail[68..84] != puid {
                    return Err(bad(format!(
                        "parent {} has unique id {}, the child expects {}",
                        pp.display(),
                        hex(&tail[68..84]),
                        hex(&puid)
                    )));
                }
                if p.size < size {
                    notes.push("the parent is smaller than the child".into());
                }
                v.parents.push(pp.display().to_string());
                v.parents.extend(p.parents.iter().cloned());
                parent = Some(Box::new(p));
            }
            v.sparse = Some(Sparse {
                bat,
                block,
                bitmap_bytes,
                parent,
                bitmap: None,
            });
        }
        let _ = guid_le; // VHD IDs are shown as plain hex.
        v.fields = fields;
        v.notes = notes;
        Ok(v)
    }

    /// The description for `inspect`.
    pub fn info(&self) -> ContainerInfo {
        ContainerInfo {
            kind: ContainerKind::Vhd,
            path: String::new(),
            file_bytes: 0,
            size: self.size,
            variant: self.disk_type.name().into(),
            fields: self.fields.clone(),
            parents: self.parents.clone(),
            notes: self.notes.clone(),
        }
    }
}

/// Reads at `off`; bytes past the end of a truncated file read as zeros.
fn file_read(f: &File, off: u64, buf: &mut [u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    let mut got = 0;
    while got < buf.len() {
        match f.read_at(&mut buf[got..], off + got as u64) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    buf[got..].fill(0);
    Ok(())
}

impl Decoder for Vhd {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        let want = (self.size.saturating_sub(off)).min(buf.len() as u64) as usize;
        let buf = &mut buf[..want];
        if want == 0 {
            return Ok(0);
        }
        if self.disk_type == DiskType::Fixed {
            let avail = self.data_end.saturating_sub(off).min(want as u64) as usize;
            file_read(&self.f, off, &mut buf[..avail])?;
            buf[avail..].fill(0);
            return Ok(want);
        }
        let differencing = self.disk_type == DiskType::Differencing;
        let f = &self.f;
        let sp = self.sparse.as_mut().ok_or_else(|| bad("no block table"))?;
        let bi = off / sp.block;
        let in_block = off % sp.block;
        let entry = sp.bat.get(bi as usize).copied().unwrap_or(u32::MAX);
        if entry == u32::MAX {
            // Unallocated: zeros, or the parent's data.
            let n = (sp.block - in_block).min(want as u64) as usize;
            match sp.parent.as_mut() {
                Some(p) if differencing => read_parent(p, off, &mut buf[..n])?,
                _ => buf[..n].fill(0),
            }
            return Ok(n);
        }
        let base = u64::from(entry) * SECTOR;
        if !differencing {
            let n = (sp.block - in_block).min(want as u64) as usize;
            file_read(f, base + sp.bitmap_bytes + in_block, &mut buf[..n])?;
            return Ok(n);
        }
        // Differencing: whole sectors from one source at a time.
        if sp.bitmap.as_ref().is_none_or(|(b, _)| *b != bi) {
            let mut bm = vec![0u8; sp.bitmap_bytes as usize];
            file_read(f, base, &mut bm)?;
            sp.bitmap = Some((bi, bm));
        }
        let (mine, n) = {
            let bm: &[u8] = sp.bitmap.as_ref().map_or(&[], |(_, b)| b.as_slice());
            let bit = |s: u64| {
                bm.get((s / 8) as usize)
                    .is_some_and(|x| x & (0x80 >> (s % 8)) != 0)
            };
            let s0 = in_block / SECTOR;
            let mine = bit(s0);
            let mut end = (s0 + 1) * SECTOR;
            while end < sp.block && end - in_block < want as u64 && bit(end / SECTOR) == mine {
                end += SECTOR;
            }
            (mine, (end - in_block).min(want as u64) as usize)
        };
        if mine {
            file_read(f, base + sp.bitmap_bytes + in_block, &mut buf[..n])?;
        } else {
            match sp.parent.as_mut() {
                Some(p) => read_parent(p, off, &mut buf[..n])?,
                None => buf[..n].fill(0),
            }
        }
        Ok(n)
    }
}

fn read_parent(p: &mut Vhd, off: u64, buf: &mut [u8]) -> io::Result<()> {
    let mut got = 0;
    while got < buf.len() {
        let at = off + got as u64;
        if at >= p.size {
            buf[got..].fill(0);
            break;
        }
        let n = p.read_at(at, &mut buf[got..])?;
        if n == 0 {
            buf[got..].fill(0);
            break;
        }
        got += n;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::container::open;
    use crate::container::testutil::mutations;
    use std::io::{Read, Seek, SeekFrom};
    use std::path::PathBuf;

    pub fn footer(size: u64, disk_type: u32, data_off: u64, uid: [u8; 16]) -> [u8; 512] {
        let mut f = [0u8; 512];
        f[..8].copy_from_slice(COOKIE);
        f[8..12].copy_from_slice(&2u32.to_be_bytes());
        f[12..16].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        f[16..24].copy_from_slice(&data_off.to_be_bytes());
        f[28..32].copy_from_slice(b"dstt");
        f[40..48].copy_from_slice(&size.to_be_bytes());
        f[48..56].copy_from_slice(&size.to_be_bytes());
        f[60..64].copy_from_slice(&disk_type.to_be_bytes());
        f[68..84].copy_from_slice(&uid);
        let c = checksum(&f, 64);
        f[64..68].copy_from_slice(&c.to_be_bytes());
        f
    }

    /// A dynamic (or, with a parent, differencing) VHD of `size` bytes whose
    /// blocks are given as (block index, data, sector bitmap).
    pub fn sparse(
        size: u64,
        block: u32,
        blocks: &[(usize, Vec<u8>, Vec<u8>)],
        parent: Option<([u8; 16], &str)>,
        uid: [u8; 16],
    ) -> Vec<u8> {
        let entries = size.div_ceil(u64::from(block)) as usize;
        let bm_bytes = (u64::from(block) / 512).div_ceil(8).div_ceil(512) * 512;
        let dtype = if parent.is_some() { 4 } else { 3 };
        let mut out = footer(size, dtype, 512, uid).to_vec();
        let mut h = [0u8; 1024];
        h[..8].copy_from_slice(DYN_COOKIE);
        h[8..16].copy_from_slice(&u64::MAX.to_be_bytes());
        let bat_off = 1536u64;
        h[16..24].copy_from_slice(&bat_off.to_be_bytes());
        h[24..28].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        h[28..32].copy_from_slice(&(entries as u32).to_be_bytes());
        h[32..36].copy_from_slice(&block.to_be_bytes());
        let bat_len = (entries * 4).div_ceil(512) * 512;
        let mut loc_data = Vec::new();
        if let Some((puid, pname)) = parent {
            h[40..56].copy_from_slice(&puid);
            for (i, u) in pname.encode_utf16().enumerate().take(255) {
                h[64 + 2 * i..66 + 2 * i].copy_from_slice(&u.to_be_bytes());
            }
            let rel: Vec<u8> = format!(".\\{pname}")
                .encode_utf16()
                .flat_map(|u| u.to_le_bytes())
                .collect();
            let loc_off = bat_off + bat_len as u64;
            let e = &mut h[576..600];
            e[..4].copy_from_slice(b"W2ru");
            e[4..8].copy_from_slice(&1u32.to_be_bytes());
            e[8..12].copy_from_slice(&(rel.len() as u32).to_be_bytes());
            e[16..24].copy_from_slice(&loc_off.to_be_bytes());
            loc_data = rel;
            loc_data.resize(512, 0);
        }
        let c = checksum(&h, 36);
        h[36..40].copy_from_slice(&c.to_be_bytes());
        out.extend_from_slice(&h);
        let mut bat = vec![0xFFu8; bat_len];
        let mut data = Vec::new();
        let first_block = bat_off + bat_len as u64 + loc_data.len() as u64;
        for (i, d, bm) in blocks {
            let at = (first_block + data.len() as u64) / 512;
            bat[i * 4..i * 4 + 4].copy_from_slice(&(at as u32).to_be_bytes());
            let mut b = bm.clone();
            b.resize(bm_bytes as usize, 0);
            data.extend_from_slice(&b);
            let mut d = d.clone();
            d.resize(block as usize, 0);
            data.extend_from_slice(&d);
        }
        out.extend_from_slice(&bat);
        out.extend_from_slice(&loc_data);
        out.extend_from_slice(&data);
        out.extend_from_slice(&footer(size, dtype, 512, uid));
        out
    }

    /// A scratch directory for one test, removed when the test ends (pass or
    /// fail). Some tests write hundreds of MB and /tmp is often RAM.
    pub struct Tmp(PathBuf);

    impl std::ops::Deref for Tmp {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl AsRef<Path> for Tmp {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub fn tmp(name: &str) -> Tmp {
        let d = std::env::temp_dir().join(format!("ds-fb-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Tmp(d)
    }

    fn pattern(n: usize, seed: u8) -> Vec<u8> {
        (0..n)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
            .collect()
    }

    fn read_all(p: &Path) -> Vec<u8> {
        let (_, mut r) = open(p).unwrap().unwrap();
        let mut v = Vec::new();
        r.read_to_end(&mut v).unwrap();
        v
    }

    #[test]
    fn fixed_and_dynamic() {
        let d = tmp("vhd1");
        let data = pattern(8192, 3);
        let mut fixed = data.clone();
        fixed.extend_from_slice(&footer(8192, 2, u64::MAX, [1; 16]));
        std::fs::write(d.join("f.vhd"), &fixed).unwrap();
        assert_eq!(read_all(&d.join("f.vhd")), data);

        let blk = pattern(4096, 9);
        let dynv = sparse(
            16384,
            4096,
            &[(2, blk.clone(), vec![0xFF; 1])],
            None,
            [2; 16],
        );
        std::fs::write(d.join("d.vhd"), &dynv).unwrap();
        let got = read_all(&d.join("d.vhd"));
        assert_eq!(got.len(), 16384);
        assert!(got[..8192].iter().all(|&b| b == 0));
        assert_eq!(&got[8192..12288], &blk[..]);
        assert!(got[12288..].iter().all(|&b| b == 0));
        // Seeking reads the same bytes.
        let (_, mut r) = open(&d.join("d.vhd")).unwrap().unwrap();
        r.seek(SeekFrom::Start(8192 + 100)).unwrap();
        let mut b = [0u8; 10];
        r.read_exact(&mut b).unwrap();
        assert_eq!(&b, &blk[100..110]);
    }

    #[test]
    fn differencing_reads_parent_where_bits_are_clear() {
        let d = tmp("vhd2");
        let base = pattern(8192, 1);
        let mut fixed = base.clone();
        fixed.extend_from_slice(&footer(8192, 2, u64::MAX, [7; 16]));
        std::fs::write(d.join("base.vhd"), &fixed).unwrap();
        let child_blk = vec![0xAB; 4096];
        // Block 0: sectors 0 and 2 from the child (bits 7 and 5 of byte 0).
        let child = sparse(
            8192,
            4096,
            &[(0, child_blk, vec![0b1010_0000])],
            Some(([7; 16], "base.vhd")),
            [8; 16],
        );
        std::fs::write(d.join("child.vhd"), &child).unwrap();
        let got = read_all(&d.join("child.vhd"));
        let mut want = base.clone();
        want[..512].fill(0xAB);
        want[1024..1536].fill(0xAB);
        assert_eq!(got, want);
        let (info, _) = open(&d.join("child.vhd")).unwrap().unwrap();
        assert_eq!(info.variant, "differencing");
        assert_eq!(info.parents.len(), 1);

        // A parent with another unique id is refused.
        let mut other = base.clone();
        other.extend_from_slice(&footer(8192, 2, u64::MAX, [9; 16]));
        std::fs::write(d.join("base.vhd"), &other).unwrap();
        assert!(open(&d.join("child.vhd")).is_err());
    }

    #[test]
    fn hostile_inputs_do_not_panic() {
        let d = tmp("vhd3");
        let good = sparse(
            65536,
            4096,
            &[
                (1, pattern(4096, 5), vec![0xFF; 1]),
                (9, pattern(4096, 6), vec![0xFF; 1]),
            ],
            None,
            [3; 16],
        );
        for (i, m) in mutations(&good, 11, 300).into_iter().enumerate() {
            let p = d.join(format!("m{i}.vhd"));
            std::fs::write(&p, &m).unwrap();
            if let Ok(Some((info, r))) = open(&p) {
                let mut s = r;
                let mut buf = vec![0u8; 1 << 16];
                let mut left = info.size.min(1 << 20);
                while left > 0 {
                    match s.read(&mut buf[..left.min(1 << 16) as usize]) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => left -= n as u64,
                    }
                }
            }
            let _ = std::fs::remove_file(&p);
        }
        // A footer whose checksum fails is not a VHD at all.
        let mut f = footer(4096, 2, u64::MAX, [0; 16]);
        f[50] ^= 1;
        assert!(!is_footer(&f));
    }
}
