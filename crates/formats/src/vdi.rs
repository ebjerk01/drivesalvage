// SPDX-License-Identifier: GPL-3.0-or-later
//! VirtualBox VDI (format version 1.1), read only: dynamic and fixed images,
//! differencing images when their parent is beside them.
//!
//! Layout (little-endian):
//! - 0: a 64-byte text line (`<<< Oracle VM VirtualBox Disk Image >>>` or an
//!   older product name), then at 0x40 the signature `0xBEDA107F` and at 0x44
//!   the version (major in the high 16 bits);
//! - the 1.1 header from 0x48: header size, image type (1 dynamic, 2 fixed,
//!   3 undo, 4 differencing), flags, a 256-byte comment, the block map offset
//!   (0x154), the data offset (0x158), the legacy geometry (0x15C, 16 bytes),
//!   the disk size in bytes (0x170), the block size (0x178), the extra bytes
//!   before each block's data (0x17C), the block count (0x180), the allocated
//!   block count (0x184), then the UUIDs: this image (0x188), last modification
//!   (0x198), the parent ("linkage", 0x1A8) and the parent's modification
//!   (0x1B8);
//! - the block map: one 32-bit entry per block, the index of the block in the
//!   data area, `0xFFFFFFFF` not allocated (zeros, or the parent's data in a
//!   differencing image) and `0xFFFFFFFE` a zero block. Block `i` stored as `k`
//!   sits at `data offset + k * (block size + extra)`, its data after the extra
//!   bytes.
//!
//! A differencing image does not name its parent's file: the parent is the
//! `.vdi` beside it whose image UUID equals the linkage UUID.
//!
//! Provenance: public descriptions of the VDI format (the Forensics Wiki /
//! ForensicsWiki successor page "Virtual Disk Image (VDI)" and the VirtualBox
//! user manual chapter "Virtual Storage" for image types). Documentation only;
//! original code; validated against `qemu-img` (black box).

use std::fs::File;
use std::io;
use std::path::Path;

use crate::container::{
    bad, guid_le, le32, le64, pread, pread_lax, pread_vec, Backing, ContainerInfo, ContainerKind,
    Decoder, MAX_TABLE,
};

/// The signature at 0x40.
pub const SIGNATURE: u32 = 0xBEDA_107F;
const UNALLOCATED: u32 = u32::MAX;
const ZERO: u32 = u32::MAX - 1;

/// Whether `head` (the file's first bytes) is a VDI.
pub fn is_vdi(head: &[u8]) -> bool {
    head.len() >= 0x48 && le32(head, 0x40) == SIGNATURE
}

fn unsupported(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, msg.into())
}

/// An opened VDI.
pub struct Vdi {
    f: File,
    size: u64,
    block: u64,
    extra: u64,
    data_off: u64,
    map: Vec<u32>,
    parent: Option<Backing>,
    variant: String,
    fields: Vec<(String, String)>,
    parents: Vec<String>,
    notes: Vec<String>,
}

struct Head {
    image_type: u32,
    blocks_off: u64,
    data_off: u64,
    size: u64,
    block: u64,
    extra: u64,
    count: u64,
    allocated: u64,
    uuid: [u8; 16],
    linkage: [u8; 16],
    comment: String,
}

fn head(f: &File, len: u64) -> io::Result<Head> {
    if len < 0x200 {
        return Err(bad("shorter than a VDI header"));
    }
    let mut h = [0u8; 0x200];
    pread(f, 0, &mut h)?;
    if le32(&h, 0x40) != SIGNATURE {
        return Err(bad("no VDI signature"));
    }
    let version = le32(&h, 0x44);
    if version >> 16 != 1 {
        return Err(unsupported(format!(
            "VDI version {}.{} (only 1.x is read)",
            version >> 16,
            version & 0xffff
        )));
    }
    let mut uuid = [0u8; 16];
    uuid.copy_from_slice(&h[0x188..0x198]);
    let mut linkage = [0u8; 16];
    linkage.copy_from_slice(&h[0x1A8..0x1B8]);
    let c = &h[0x54..0x154];
    let end = c.iter().position(|&x| x == 0).unwrap_or(c.len());
    Ok(Head {
        image_type: le32(&h, 0x4C),
        blocks_off: u64::from(le32(&h, 0x154)),
        data_off: u64::from(le32(&h, 0x158)),
        size: le64(&h, 0x170),
        block: u64::from(le32(&h, 0x178)),
        extra: u64::from(le32(&h, 0x17C)),
        count: u64::from(le32(&h, 0x180)),
        allocated: u64::from(le32(&h, 0x184)),
        uuid,
        linkage,
        comment: String::from_utf8_lossy(&c[..end]).into_owned(),
    })
}

impl Vdi {
    /// Opens a VDI; `depth` counts the parent levels above it.
    pub fn open(path: &Path, f: File, len: u64, depth: usize) -> io::Result<Vdi> {
        let h = head(&f, len)?;
        let variant = match h.image_type {
            1 => "dynamic",
            2 => "fixed",
            3 => "undo",
            4 => "differencing",
            t => return Err(unsupported(format!("VDI image type {t}"))),
        };
        if h.block < 512 || !h.block.is_power_of_two() || h.block > 256 << 20 {
            return Err(bad(format!("block size {} is not valid", h.block)));
        }
        if h.extra > 1 << 20 {
            return Err(bad(format!("{} extra bytes per block", h.extra)));
        }
        if h.count.saturating_mul(h.block) < h.size {
            return Err(bad(format!(
                "{} blocks of {} bytes do not cover the size {}",
                h.count, h.block, h.size
            )));
        }
        if h.blocks_off.saturating_add(h.count * 4) > len {
            return Err(bad("the block map lies outside the file"));
        }
        let raw = pread_vec(&f, h.blocks_off, h.count * 4, MAX_TABLE, "block map")?;
        let map: Vec<u32> = raw.as_chunks::<4>().0.iter().map(|c| le32(c, 0)).collect();
        let mut notes = Vec::new();
        let stride = h.block + h.extra;
        for (i, &e) in map.iter().enumerate() {
            if e < ZERO
                && (h.data_off + u64::from(e) * stride)
                    .checked_add(stride)
                    .is_none_or(|x| x > len)
            {
                notes.push(format!(
                    "block {i} lies past the end of the file (truncated?): the missing part \
                     reads as zeros"
                ));
                if notes.len() > 8 {
                    break;
                }
            }
        }
        let mut fields = vec![
            ("image type".to_string(), variant.to_string()),
            ("virtual size".into(), h.size.to_string()),
            ("block size".into(), h.block.to_string()),
            (
                "blocks allocated".into(),
                format!(
                    "{} of {}",
                    map.iter().filter(|&&e| e < ZERO).count(),
                    h.count
                ),
            ),
            ("image uuid".into(), guid_le(&h.uuid)),
        ];
        if !h.comment.is_empty() {
            fields.push(("comment".into(), h.comment.clone()));
        }
        if h.allocated != map.iter().filter(|&&e| e < ZERO).count() as u64 {
            notes.push(format!(
                "the header counts {} allocated blocks; the map has {}",
                h.allocated,
                map.iter().filter(|&&e| e < ZERO).count()
            ));
        }
        let mut v = Vdi {
            f,
            size: h.size,
            block: h.block,
            extra: h.extra,
            data_off: h.data_off,
            map,
            parent: None,
            variant: variant.to_string(),
            fields,
            parents: Vec::new(),
            notes,
        };
        if h.image_type == 4 || h.image_type == 3 {
            v.fields.push(("parent uuid".into(), guid_le(&h.linkage)));
            match find_parent(path, &h.linkage) {
                Some(pp) => {
                    let b = Backing::open(&pp, depth + 1)?;
                    v.parents = b.chain.clone();
                    v.parent = Some(b);
                }
                None => v.notes.push(format!(
                    "differencing image: no .vdi beside it has the parent's UUID {}; blocks it \
                     does not hold read as zeros",
                    guid_le(&h.linkage)
                )),
            }
        }
        Ok(v)
    }

    /// The description for `inspect`.
    pub fn info(&self) -> ContainerInfo {
        ContainerInfo {
            kind: ContainerKind::Vdi,
            path: String::new(),
            file_bytes: 0,
            size: self.size,
            variant: self.variant.clone(),
            fields: self.fields.clone(),
            parents: self.parents.clone(),
            notes: self.notes.clone(),
        }
    }
}

/// The `.vdi` beside `child` whose image UUID is `uuid`.
fn find_parent(child: &Path, uuid: &[u8; 16]) -> Option<std::path::PathBuf> {
    if uuid.iter().all(|&b| b == 0) {
        return None;
    }
    let dir = child.parent().unwrap_or(Path::new("."));
    let rd = std::fs::read_dir(dir).ok()?;
    for e in rd.flatten().take(10_000) {
        let p = e.path();
        if p == child || !p.extension().is_some_and(|x| x.eq_ignore_ascii_case("vdi")) {
            continue;
        }
        let Ok(m) = std::fs::metadata(&p) else {
            continue;
        };
        if !m.is_file() {
            continue;
        }
        let Ok(f) = File::open(&p) else { continue };
        if head(&f, m.len()).is_ok_and(|h| &h.uuid == uuid) {
            return Some(p);
        }
    }
    None
}

impl Decoder for Vdi {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        let want = self.size.saturating_sub(off).min(buf.len() as u64) as usize;
        if want == 0 {
            return Ok(0);
        }
        let bi = off / self.block;
        let inner = off % self.block;
        let n = ((self.block - inner) as usize).min(want);
        let out = &mut buf[..n];
        match self.map.get(bi as usize).copied().unwrap_or(UNALLOCATED) {
            UNALLOCATED => match self.parent.as_mut() {
                Some(p) => p.read_at(off, out)?,
                None => out.fill(0),
            },
            ZERO => out.fill(0),
            k => {
                let at = self.data_off + u64::from(k) * (self.block + self.extra) + self.extra;
                pread_lax(&self.f, at + inner, out)?;
            }
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::open;
    use crate::container::testutil::mutations;
    use crate::vhd::tests::tmp;
    use std::io::Read;

    fn image(
        kind: u32,
        size: u64,
        blocks: &[(usize, Option<Vec<u8>>)],
        uuid: u8,
        link: u8,
    ) -> Vec<u8> {
        let block = 4096u64;
        let count = size.div_ceil(block);
        let mut h = vec![0u8; 0x200];
        h[..40].copy_from_slice(b"<<< Oracle VM VirtualBox Disk Image >>>\n");
        h[0x40..0x44].copy_from_slice(&SIGNATURE.to_le_bytes());
        h[0x44..0x48].copy_from_slice(&0x0001_0001u32.to_le_bytes());
        h[0x48..0x4C].copy_from_slice(&0x190u32.to_le_bytes());
        h[0x4C..0x50].copy_from_slice(&kind.to_le_bytes());
        h[0x154..0x158].copy_from_slice(&0x200u32.to_le_bytes());
        let data_off = (0x200 + count * 4).div_ceil(512) * 512;
        h[0x158..0x15C].copy_from_slice(&(data_off as u32).to_le_bytes());
        h[0x170..0x178].copy_from_slice(&size.to_le_bytes());
        h[0x178..0x17C].copy_from_slice(&(block as u32).to_le_bytes());
        h[0x180..0x184].copy_from_slice(&(count as u32).to_le_bytes());
        h[0x188..0x198].fill(uuid);
        h[0x1A8..0x1B8].fill(link);
        let mut map = vec![0xFFu8; (count * 4) as usize];
        let mut data = Vec::new();
        let mut k = 0u32;
        for (i, d) in blocks {
            let e = match d {
                Some(d) => {
                    let mut d = d.clone();
                    d.resize(block as usize, 0);
                    data.extend_from_slice(&d);
                    k += 1;
                    k - 1
                }
                None => ZERO,
            };
            map[i * 4..i * 4 + 4].copy_from_slice(&e.to_le_bytes());
        }
        h[0x184..0x188].copy_from_slice(&k.to_le_bytes());
        h.extend_from_slice(&map);
        h.resize(data_off as usize, 0);
        h.extend_from_slice(&data);
        h
    }

    fn pattern(n: usize, seed: u8) -> Vec<u8> {
        (0..n)
            .map(|i| (i as u8).wrapping_mul(5).wrapping_add(seed))
            .collect()
    }

    #[test]
    fn dynamic_and_differencing() {
        let d = tmp("vdi1");
        let a = pattern(4096, 1);
        let base = image(
            1,
            4 * 4096,
            &[(0, Some(a.clone())), (2, Some(a.clone()))],
            1,
            0,
        );
        std::fs::write(d.join("base.vdi"), &base).unwrap();
        let b = pattern(4096, 99);
        let child = image(4, 4 * 4096, &[(1, Some(b.clone())), (2, None)], 2, 1);
        std::fs::write(d.join("child.vdi"), &child).unwrap();
        let (info, mut r) = open(&d.join("child.vdi")).unwrap().unwrap();
        assert_eq!(info.kind, ContainerKind::Vdi);
        assert_eq!(info.parents.len(), 1);
        let mut v = Vec::new();
        r.read_to_end(&mut v).unwrap();
        assert_eq!(&v[..4096], &a[..]);
        assert_eq!(&v[4096..8192], &b[..]);
        assert!(v[8192..].iter().all(|&x| x == 0));
        // Without its parent: a note, zeros.
        std::fs::remove_file(d.join("base.vdi")).unwrap();
        let (info, _) = open(&d.join("child.vdi")).unwrap().unwrap();
        assert!(info.notes.iter().any(|n| n.contains("parent")));
    }

    #[test]
    fn hostile_inputs_do_not_panic() {
        let d = tmp("vdi2");
        let good = image(
            1,
            16 * 4096,
            &[(3, Some(pattern(4096, 4))), (5, None)],
            3,
            0,
        );
        for (i, m) in mutations(&good, 41, 300).into_iter().enumerate() {
            let p = d.join(format!("m{i}.vdi"));
            std::fs::write(&p, &m).unwrap();
            if let Ok(Some((info, mut r))) = open(&p) {
                let mut buf = vec![0u8; 1 << 16];
                let mut left = info.size.min(1 << 20);
                while left > 0 {
                    match r.read(&mut buf[..left.min(1 << 16) as usize]) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => left -= n as u64,
                    }
                }
            }
            let _ = std::fs::remove_file(&p);
        }
    }
}
