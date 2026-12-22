// SPDX-License-Identifier: GPL-3.0-or-later
//! Test only: a tiny FAT12/16/32 writer that builds volumes in memory, with
//! long names, subdirectories, deletion and first-free allocation (so that
//! deleting and writing again fragments files the way a real driver does).
//!
//! Provenance: original code, from the same specification as the reader
//! (fatgen103 v1.03). Used only to make test volumes.

use super::lfn_checksum;
use crate::FsKind;

/// A directory entry slot list of one directory.
struct Dir {
    clusters: Vec<u32>,
    slots: Vec<[u8; 32]>,
    parent: u32,
}

/// An in-memory FAT volume.
pub struct FatImage {
    pub kind: FsKind,
    pub bps: u64,
    pub spc: u64,
    pub reserved: u64,
    pub fats: u64,
    pub root_entries: u64,
    pub fat_sectors: u64,
    pub total: u64,
    pub data: Vec<u8>,
    fat: Vec<u32>,
    /// Directories by first cluster (0: the FAT12/16 root).
    dirs: std::collections::BTreeMap<u32, Dir>,
    seq: u32,
}

/// Where an entry is.
#[derive(Debug, Clone, Copy)]
pub struct Handle {
    pub dir: u32,
    /// First slot (long-name entries included) and count.
    pub slot: usize,
    pub count: usize,
    pub first: u32,
}

fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}

impl FatImage {
    /// A blank volume of `total` 512-byte sectors.
    pub fn new(kind: FsKind, total: u64, spc: u64) -> Self {
        let bps = 512;
        let fats = 2;
        let (reserved, root_entries) = if kind == FsKind::Fat32 {
            (32, 0)
        } else {
            (1, 512)
        };
        let root_secs = root_entries * 32 / bps;
        // Size the FAT for the clusters that fit (iterate once).
        let mut fat_sectors = 1;
        for _ in 0..4 {
            let clusters = (total - reserved - fats * fat_sectors - root_secs) / spc;
            let bytes = match kind {
                FsKind::Fat12 => (clusters + 2) * 3 / 2 + 1,
                FsKind::Fat16 => (clusters + 2) * 2,
                _ => (clusters + 2) * 4,
            };
            fat_sectors = bytes.div_ceil(bps);
        }
        let clusters = (total - reserved - fats * fat_sectors - root_secs) / spc;
        let mut f = FatImage {
            kind,
            bps,
            spc,
            reserved,
            fats,
            root_entries,
            fat_sectors,
            total,
            data: vec![0; (total * bps) as usize],
            fat: vec![0; clusters as usize + 2],
            dirs: Default::default(),
            seq: 0,
        };
        f.fat[0] = 0x0FFF_FFF8;
        f.fat[1] = 0x0FFF_FFFF;
        if kind == FsKind::Fat32 {
            let rc = f.alloc(1)[0];
            f.dirs.insert(
                rc,
                Dir {
                    clusters: vec![rc],
                    slots: Vec::new(),
                    parent: 0,
                },
            );
        } else {
            f.dirs.insert(
                0,
                Dir {
                    clusters: Vec::new(),
                    slots: Vec::new(),
                    parent: 0,
                },
            );
        }
        f
    }

    /// The root directory's key.
    pub fn root(&self) -> u32 {
        if self.kind == FsKind::Fat32 {
            2
        } else {
            0
        }
    }

    fn eoc(&self) -> u32 {
        match self.kind {
            FsKind::Fat12 => 0xFFF,
            FsKind::Fat16 => 0xFFFF,
            _ => 0x0FFF_FFFF,
        }
    }

    pub fn cluster_bytes(&self) -> u64 {
        self.bps * self.spc
    }

    pub fn data_start(&self) -> u64 {
        (self.reserved + self.fats * self.fat_sectors + self.root_entries * 32 / self.bps)
            * self.bps
    }

    pub fn cluster_offset(&self, c: u32) -> u64 {
        self.data_start() + u64::from(c - 2) * self.cluster_bytes()
    }

    /// Allocate `n` clusters, first free first, chained.
    pub fn alloc(&mut self, n: u64) -> Vec<u32> {
        let mut out = Vec::new();
        for c in 2..self.fat.len() as u32 {
            if out.len() as u64 == n {
                break;
            }
            if self.fat[c as usize] == 0 {
                out.push(c);
                self.fat[c as usize] = 1; // reserve
            }
        }
        assert_eq!(out.len() as u64, n, "volume full");
        for w in out.windows(2) {
            self.fat[w[0] as usize] = w[1];
        }
        if let Some(&l) = out.last() {
            self.fat[l as usize] = self.eoc();
        }
        out
    }

    fn short_for(&mut self, name: &str) -> ([u8; 11], bool) {
        let up = name.to_ascii_uppercase();
        let (b, e) = match up.rsplit_once('.') {
            Some((b, e)) if !b.is_empty() => (b.to_string(), e.to_string()),
            _ => (up.clone(), String::new()),
        };
        let ok = |s: &str, n: usize| {
            !s.is_empty()
                && s.len() <= n
                && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        };
        let mut sn = [b' '; 11];
        if name == up && ok(&b, 8) && (e.is_empty() || ok(&e, 3)) {
            sn[..b.len()].copy_from_slice(b.as_bytes());
            sn[8..8 + e.len()].copy_from_slice(e.as_bytes());
            return (sn, false);
        }
        self.seq += 1;
        let clean: Vec<u8> = b
            .bytes()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(4)
            .collect();
        let tail = format!("~{}", self.seq);
        let mut base = clean;
        if base.is_empty() {
            base.push(b'X');
        }
        base.extend_from_slice(tail.as_bytes());
        sn[..base.len().min(8)].copy_from_slice(&base[..base.len().min(8)]);
        let ext: Vec<u8> = e
            .bytes()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(3)
            .collect();
        sn[8..8 + ext.len()].copy_from_slice(&ext);
        (sn, true)
    }

    fn entries_for(&mut self, name: &str, attr: u8, first: u32, size: u32) -> Vec<[u8; 32]> {
        let (sn, long) = self.short_for(name);
        let mut out = Vec::new();
        if long {
            let units: Vec<u16> = name.encode_utf16().collect();
            let n = units.len().div_ceil(13);
            let ck = lfn_checksum(&sn);
            for i in (0..n).rev() {
                let mut e = [0u8; 32];
                e[0] = (i as u8 + 1) | if i == n - 1 { 0x40 } else { 0 };
                e[11] = 0x0F;
                e[13] = ck;
                let offs = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
                for (k, &o) in offs.iter().enumerate() {
                    let idx = i * 13 + k;
                    let u = match idx.cmp(&units.len()) {
                        std::cmp::Ordering::Less => units[idx],
                        std::cmp::Ordering::Equal => 0,
                        std::cmp::Ordering::Greater => 0xFFFF,
                    };
                    put16(&mut e, o, u);
                }
                out.push(e);
            }
        }
        let mut e = [0u8; 32];
        e[..11].copy_from_slice(&sn);
        e[11] = attr;
        // 2024-05-17 10:20:30
        put16(&mut e, 22, (10 << 11) | (20 << 5) | 15);
        put16(&mut e, 24, (44 << 9) | (5 << 5) | 17);
        put16(&mut e, 20, (first >> 16) as u16);
        put16(&mut e, 26, first as u16);
        put32(&mut e, 28, size);
        out.push(e);
        out
    }

    fn add(&mut self, dir: u32, slots: Vec<[u8; 32]>, first: u32) -> Handle {
        let d = self.dirs.get_mut(&dir).expect("no such dir");
        let slot = d.slots.len();
        let count = slots.len();
        d.slots.extend(slots);
        Handle {
            dir,
            slot,
            count,
            first,
        }
    }

    /// Write a file into directory `dir`.
    pub fn file(&mut self, dir: u32, name: &str, data: &[u8]) -> Handle {
        let cb = self.cluster_bytes();
        let cl = if data.is_empty() {
            Vec::new()
        } else {
            self.alloc((data.len() as u64).div_ceil(cb))
        };
        for (i, &c) in cl.iter().enumerate() {
            let off = self.cluster_offset(c) as usize;
            let chunk = &data[i * cb as usize..((i + 1) * cb as usize).min(data.len())];
            self.data[off..off + chunk.len()].copy_from_slice(chunk);
        }
        let first = cl.first().copied().unwrap_or(0);
        let slots = self.entries_for(name, 0x20, first, data.len() as u32);
        self.add(dir, slots, first)
    }

    /// Make a directory in `dir`; returns its key (first cluster) and handle.
    pub fn mkdir(&mut self, dir: u32, name: &str) -> (u32, Handle) {
        let c = self.alloc(1)[0];
        self.dirs.insert(
            c,
            Dir {
                clusters: vec![c],
                slots: Vec::new(),
                parent: dir,
            },
        );
        let slots = self.entries_for(name, 0x10, c, 0);
        (c, self.add(dir, slots, c))
    }

    /// Delete an entry the way a driver does: 0xE5 over the first byte of
    /// every slot, the chain freed (data left in place).
    pub fn delete(&mut self, h: Handle) {
        let d = self.dirs.get_mut(&h.dir).unwrap();
        for s in &mut d.slots[h.slot..h.slot + h.count] {
            s[0] = 0xE5;
        }
        let mut c = h.first;
        while c >= 2 && (c as usize) < self.fat.len() {
            let n = self.fat[c as usize];
            self.fat[c as usize] = 0;
            if n < 2 || n >= self.eoc() - 7 {
                break;
            }
            c = n;
        }
    }

    /// Set the volume label entry in the root.
    pub fn label(&mut self, l: &str) {
        let mut e = [b' '; 32];
        e[..l.len()].copy_from_slice(l.as_bytes());
        e[11..].fill(0);
        e[11] = 0x08;
        let r = self.root();
        self.dirs.get_mut(&r).unwrap().slots.insert(0, e);
    }

    /// Serialize everything into `data` and return the image.
    pub fn finish(mut self) -> Vec<u8> {
        let cb = self.cluster_bytes() as usize;
        let keys: Vec<u32> = self.dirs.keys().copied().collect();
        for k in keys {
            let mut bytes = Vec::new();
            if k != 0 && !(self.kind == FsKind::Fat32 && k == 2) {
                let parent = self.dirs[&k].parent;
                let parent = if parent == self.root() { 0 } else { parent };
                for (n, c) in [(".          ", k), ("..         ", parent)] {
                    let mut e = [0u8; 32];
                    e[..11].copy_from_slice(n.as_bytes());
                    e[11] = 0x10;
                    put16(&mut e, 20, (c >> 16) as u16);
                    put16(&mut e, 26, c as u16);
                    bytes.extend_from_slice(&e);
                }
            }
            for s in &self.dirs[&k].slots {
                bytes.extend_from_slice(s);
            }
            if k == 0 {
                let off = ((self.reserved + self.fats * self.fat_sectors) * self.bps) as usize;
                assert!(bytes.len() <= self.root_entries as usize * 32);
                self.data[off..off + bytes.len()].copy_from_slice(&bytes);
                continue;
            }
            let need = bytes.len().div_ceil(cb).max(1);
            while self.dirs[&k].clusters.len() < need {
                let last = *self.dirs[&k].clusters.last().unwrap();
                let n = self.alloc(1)[0];
                self.fat[last as usize] = n;
                self.dirs.get_mut(&k).unwrap().clusters.push(n);
            }
            let cl = self.dirs[&k].clusters.clone();
            for (i, c) in cl.iter().enumerate() {
                let off = self.cluster_offset(*c) as usize;
                let chunk = bytes
                    .get(i * cb..((i + 1) * cb).min(bytes.len()))
                    .unwrap_or(&[]);
                self.data[off..off + cb].fill(0);
                self.data[off..off + chunk.len()].copy_from_slice(chunk);
            }
        }
        // FAT copies.
        let mut fat = vec![0u8; (self.fat_sectors * self.bps) as usize];
        for (n, &v) in self.fat.iter().enumerate() {
            match self.kind {
                FsKind::Fat12 => {
                    let pos = n + n / 2;
                    let v = (v & 0xFFF) as u16;
                    let cur = u16::from_le_bytes([fat[pos], fat[pos + 1]]);
                    let new = if n % 2 == 1 {
                        (cur & 0x000F) | (v << 4)
                    } else {
                        (cur & 0xF000) | v
                    };
                    put16(&mut fat, pos, new);
                }
                FsKind::Fat16 => put16(&mut fat, n * 2, v as u16),
                _ => put32(&mut fat, n * 4, v & 0x0FFF_FFFF),
            }
        }
        for i in 0..self.fats {
            let off = ((self.reserved + i * self.fat_sectors) * self.bps) as usize;
            self.data[off..off + fat.len()].copy_from_slice(&fat);
        }
        // Boot sector.
        let mut b = [0u8; 512];
        b[0] = 0xEB;
        b[1] = 0x3C;
        b[2] = 0x90;
        b[3..11].copy_from_slice(b"DSTEST  ");
        put16(&mut b, 11, self.bps as u16);
        b[13] = self.spc as u8;
        put16(&mut b, 14, self.reserved as u16);
        b[16] = self.fats as u8;
        put16(&mut b, 17, self.root_entries as u16);
        if self.total < 65536 {
            put16(&mut b, 19, self.total as u16);
        } else {
            put32(&mut b, 32, self.total as u32);
        }
        b[21] = 0xF8;
        let ext = if self.kind == FsKind::Fat32 {
            put32(&mut b, 36, self.fat_sectors as u32);
            put32(&mut b, 44, 2);
            put16(&mut b, 48, 1);
            put16(&mut b, 50, 6);
            64
        } else {
            put16(&mut b, 22, self.fat_sectors as u16);
            36
        };
        b[ext + 2] = 0x29;
        put32(&mut b, ext + 3, 0x1234_ABCD);
        b[ext + 7..ext + 18].copy_from_slice(b"DSTESTVOL  ");
        b[ext + 18..ext + 26].copy_from_slice(match self.kind {
            FsKind::Fat12 => b"FAT12   ",
            FsKind::Fat16 => b"FAT16   ",
            _ => b"FAT32   ",
        });
        b[510] = 0x55;
        b[511] = 0xAA;
        self.data[..512].copy_from_slice(&b);
        if self.kind == FsKind::Fat32 {
            self.data[6 * 512..7 * 512].copy_from_slice(&b);
            let mut fi = [0u8; 512];
            put32(&mut fi, 0, 0x4161_5252);
            put32(&mut fi, 484, 0x6141_7272);
            put32(&mut fi, 488, 0xFFFF_FFFF);
            put32(&mut fi, 492, 0xFFFF_FFFF);
            put32(&mut fi, 508, 0xAA55_0000);
            self.data[512..1024].copy_from_slice(&fi);
        }
        self.data
    }
}

/// Deterministic pseudo-random bytes.
pub fn noise(seed: u64, n: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}
