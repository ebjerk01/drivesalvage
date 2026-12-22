// SPDX-License-Identifier: GPL-3.0-or-later
//! Test only: a tiny exFAT writer that builds volumes in memory (boot region
//! with checksum and backup, FAT, allocation bitmap, up-case table, entry
//! sets with SetChecksum, contiguous and FAT-chained files, deletion).
//!
//! Provenance: original code, from the same specification as the reader
//! (Microsoft exFAT file system specification, 2019). Used only to make test
//! volumes.

use std::collections::BTreeMap;

use super::{boot_checksum, set_checksum};

/// An entry set's place.
#[derive(Debug, Clone)]
pub struct Handle {
    pub dir: u32,
    pub slot: usize,
    pub count: usize,
    pub clusters: Vec<u32>,
}

/// An in-memory exFAT volume.
pub struct ExImage {
    pub spc_shift: u8,
    pub total: u64,
    pub fat_offset: u64,
    pub fat_length: u64,
    pub heap_offset: u64,
    pub cc: u64,
    pub data: Vec<u8>,
    fat: Vec<u32>,
    alloc: Vec<bool>,
    dirs: BTreeMap<u32, Vec<[u8; 32]>>,
    pub root: u32,
    bitmap: (u32, u64),
    upcase: (u32, u64, u32),
    label: Option<String>,
}

fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}

impl ExImage {
    /// A blank volume of `total` 512-byte sectors.
    pub fn new(total: u64, spc_shift: u8) -> Self {
        let fat_offset = 128;
        let mut fat_length = 1;
        for _ in 0..4 {
            let heap = fat_offset + fat_length;
            let cc = (total - heap) >> spc_shift;
            fat_length = ((cc + 2) * 4).div_ceil(512);
        }
        let heap_offset = fat_offset + fat_length;
        let cc = (total - heap_offset) >> spc_shift;
        let mut x = ExImage {
            spc_shift,
            total,
            fat_offset,
            fat_length,
            heap_offset,
            cc,
            data: vec![0; (total * 512) as usize],
            fat: vec![0; cc as usize + 2],
            alloc: vec![false; cc as usize + 2],
            dirs: BTreeMap::new(),
            root: 0,
            bitmap: (0, 0),
            upcase: (0, 0, 0),
            label: None,
        };
        x.fat[0] = 0xFFFF_FFF8;
        x.fat[1] = 0xFFFF_FFFF;
        let blen = cc.div_ceil(8);
        let bcl = x.alloc_chain(blen.div_ceil(x.cb()));
        x.bitmap = (bcl[0], blen);
        // Up-case table: identity, a-z to A-Z.
        let table: Vec<u8> = (0u16..128)
            .flat_map(|c| {
                let u = if (0x61..=0x7A).contains(&c) {
                    c - 32
                } else {
                    c
                };
                u.to_le_bytes()
            })
            .collect();
        let ucl = x.alloc_chain(1);
        let off = x.offset(ucl[0]) as usize;
        x.data[off..off + table.len()].copy_from_slice(&table);
        let sum = table
            .iter()
            .fold(0u32, |c, &b| c.rotate_right(1).wrapping_add(u32::from(b)));
        x.upcase = (ucl[0], table.len() as u64, sum);
        let r = x.alloc_chain(1);
        x.root = r[0];
        x.dirs.insert(x.root, Vec::new());
        x
    }

    pub fn cb(&self) -> u64 {
        512 << self.spc_shift
    }

    pub fn offset(&self, c: u32) -> u64 {
        self.heap_offset * 512 + u64::from(c - 2) * self.cb()
    }

    /// First-free clusters, chained in the FAT.
    pub fn alloc_chain(&mut self, n: u64) -> Vec<u32> {
        let mut out = Vec::new();
        for c in 2..self.alloc.len() as u32 {
            if out.len() as u64 == n {
                break;
            }
            if !self.alloc[c as usize] {
                self.alloc[c as usize] = true;
                out.push(c);
            }
        }
        assert_eq!(out.len() as u64, n, "volume full");
        for w in out.windows(2) {
            self.fat[w[0] as usize] = w[1];
        }
        if let Some(&l) = out.last() {
            self.fat[l as usize] = 0xFFFF_FFFF;
        }
        out
    }

    /// The first run of `n` free clusters (no FAT entries).
    pub fn alloc_run(&mut self, n: u64) -> Vec<u32> {
        let mut start = 2u32;
        loop {
            assert!(
                u64::from(start) + n <= self.alloc.len() as u64,
                "volume full"
            );
            match (start..start + n as u32).find(|&c| self.alloc[c as usize]) {
                Some(used) => start = used + 1,
                None => break,
            }
        }
        let v: Vec<u32> = (start..start + n as u32).collect();
        for &c in &v {
            self.alloc[c as usize] = true;
        }
        v
    }

    fn set(
        &self,
        name: &str,
        attr: u16,
        first: u32,
        size: u64,
        valid: u64,
        contiguous: bool,
    ) -> Vec<[u8; 32]> {
        let units: Vec<u16> = name.encode_utf16().collect();
        let n_names = units.len().div_ceil(15);
        let mut f = [0u8; 32];
        f[0] = 0x85;
        f[1] = (1 + n_names) as u8;
        put16(&mut f, 4, attr);
        // 2024-05-17 10:20:30, UTC+01:00.
        let ts: u32 = (44 << 25) | (5 << 21) | (17 << 16) | (10 << 11) | (20 << 5) | 15;
        put32(&mut f, 8, ts);
        put32(&mut f, 12, ts);
        put32(&mut f, 16, ts);
        f[23] = 0x80 | 4;
        let mut s = [0u8; 32];
        s[0] = 0xC0;
        s[1] = 1 | if contiguous { 2 } else { 0 };
        s[3] = units.len() as u8;
        let hash = units.iter().fold(0u16, |h, &u| {
            let u = if (0x61..=0x7A).contains(&u) {
                u - 32
            } else {
                u
            };
            let [a, b] = u.to_le_bytes();
            let h = h.rotate_right(1).wrapping_add(u16::from(a));
            h.rotate_right(1).wrapping_add(u16::from(b))
        });
        put16(&mut s, 4, hash);
        put64(&mut s, 8, valid);
        put32(&mut s, 20, first);
        put64(&mut s, 24, size);
        let mut out = vec![f, s];
        for k in 0..n_names {
            let mut e = [0u8; 32];
            e[0] = 0xC1;
            for i in 0..15 {
                let u = units.get(k * 15 + i).copied().unwrap_or(0);
                put16(&mut e, 2 + 2 * i, u);
            }
            out.push(e);
        }
        let ck = set_checksum(&out);
        put16(&mut out[0], 2, ck);
        out
    }

    fn add(&mut self, dir: u32, set: Vec<[u8; 32]>, clusters: Vec<u32>) -> Handle {
        let d = self.dirs.get_mut(&dir).expect("no such dir");
        let slot = d.len();
        let count = set.len();
        d.extend(set);
        Handle {
            dir,
            slot,
            count,
            clusters,
        }
    }

    fn write(&mut self, clusters: &[u32], data: &[u8]) {
        let cb = self.cb() as usize;
        for (i, &c) in clusters.iter().enumerate() {
            let off = self.offset(c) as usize;
            let chunk = &data[(i * cb).min(data.len())..((i + 1) * cb).min(data.len())];
            self.data[off..off + chunk.len()].copy_from_slice(chunk);
        }
    }

    /// Write a file: contiguous (NoFatChain) or through the FAT.
    pub fn file(&mut self, dir: u32, name: &str, data: &[u8], contiguous: bool) -> Handle {
        self.file_valid(dir, name, data, data.len() as u64, contiguous)
    }

    /// A file whose valid data length is `valid` (bytes after it are zero).
    pub fn file_valid(
        &mut self,
        dir: u32,
        name: &str,
        data: &[u8],
        valid: u64,
        contiguous: bool,
    ) -> Handle {
        let n = (data.len() as u64).div_ceil(self.cb());
        let cl = if n == 0 {
            Vec::new()
        } else if contiguous {
            self.alloc_run(n)
        } else {
            self.alloc_chain(n)
        };
        self.write(&cl, &data[..valid as usize]);
        let first = cl.first().copied().unwrap_or(0);
        let set = self.set(name, 0x20, first, data.len() as u64, valid, contiguous);
        self.add(dir, set, cl)
    }

    /// Make a directory (one cluster, contiguous).
    pub fn mkdir(&mut self, dir: u32, name: &str) -> (u32, Handle) {
        let c = self.alloc_run(1)[0];
        self.dirs.insert(c, Vec::new());
        let cb = self.cb();
        let set = self.set(name, 0x10, c, cb, cb, true);
        (c, self.add(dir, set, vec![c]))
    }

    /// Delete: clear InUse in the set and the bitmap bits; `clear_fat` also
    /// zeroes the FAT chain.
    pub fn delete(&mut self, h: &Handle, clear_fat: bool) {
        let d = self.dirs.get_mut(&h.dir).unwrap();
        for e in &mut d[h.slot..h.slot + h.count] {
            e[0] &= 0x7F;
        }
        for &c in &h.clusters {
            self.alloc[c as usize] = false;
            if clear_fat {
                self.fat[c as usize] = 0;
            }
        }
    }

    pub fn label(&mut self, l: &str) {
        self.label = Some(l.to_string());
    }

    pub fn finish(mut self) -> Vec<u8> {
        let cb = self.cb() as usize;
        let mut root = Vec::new();
        if let Some(l) = &self.label {
            let mut e = [0u8; 32];
            e[0] = 0x83;
            let u: Vec<u16> = l.encode_utf16().collect();
            e[1] = u.len() as u8;
            for (i, x) in u.iter().enumerate() {
                put16(&mut e, 2 + 2 * i, *x);
            }
            root.push(e);
        }
        let mut e = [0u8; 32];
        e[0] = 0x81;
        put32(&mut e, 20, self.bitmap.0);
        put64(&mut e, 24, self.bitmap.1);
        root.push(e);
        let mut e = [0u8; 32];
        e[0] = 0x82;
        put32(&mut e, 4, self.upcase.2);
        put32(&mut e, 20, self.upcase.0);
        put64(&mut e, 24, self.upcase.1);
        root.push(e);
        let r = self.root;
        root.extend(self.dirs[&r].iter().copied());
        self.dirs.insert(r, root);
        let keys: Vec<u32> = self.dirs.keys().copied().collect();
        for k in keys {
            let bytes: Vec<u8> = self.dirs[&k].iter().flatten().copied().collect();
            assert!(bytes.len() <= cb, "directory too large for the test writer");
            let off = self.offset(k) as usize;
            self.data[off..off + cb].fill(0);
            self.data[off..off + bytes.len()].copy_from_slice(&bytes);
        }
        // Bitmap.
        let mut bm = vec![0u8; self.bitmap.1 as usize];
        for c in 2..self.alloc.len() {
            if self.alloc[c] {
                bm[(c - 2) / 8] |= 1 << ((c - 2) % 8);
            }
        }
        let boff = self.offset(self.bitmap.0) as usize;
        self.data[boff..boff + bm.len()].copy_from_slice(&bm);
        // FAT.
        let foff = (self.fat_offset * 512) as usize;
        for (i, &v) in self.fat.iter().enumerate() {
            put32(&mut self.data, foff + i * 4, v);
        }
        // Boot region.
        let mut region = vec![0u8; 12 * 512];
        {
            let b = &mut region[..512];
            b[0] = 0xEB;
            b[1] = 0x76;
            b[2] = 0x90;
            b[3..11].copy_from_slice(b"EXFAT   ");
            put64(b, 72, self.total);
            put32(b, 80, self.fat_offset as u32);
            put32(b, 84, self.fat_length as u32);
            put32(b, 88, self.heap_offset as u32);
            put32(b, 92, self.cc as u32);
            put32(b, 96, self.root);
            put32(b, 100, 0xCAFE_F00D);
            put16(b, 104, 0x0100);
            b[108] = 9;
            b[109] = self.spc_shift;
            b[110] = 1;
            b[111] = 0x80;
            b[112] = 0xFF;
            b[510] = 0x55;
            b[511] = 0xAA;
        }
        for s in 1..=8 {
            region[s * 512 + 510] = 0x55;
            region[s * 512 + 511] = 0xAA;
        }
        let ck = boot_checksum(&region, 512);
        for i in 0..128 {
            put32(&mut region, 11 * 512 + i * 4, ck);
        }
        self.data[..12 * 512].copy_from_slice(&region);
        self.data[12 * 512..24 * 512].copy_from_slice(&region);
        self.data
    }
}
