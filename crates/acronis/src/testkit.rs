// SPDX-License-Identifier: GPL-3.0-or-later
//! Synthetic Acronis backups for tests, written by this code only (the layout
//! the reader expects, see the module docs of `tibx` and `tib`).
//!
//! Provenance: original code writing the layout this crate reads (see the `tibx` and `tib` module notes).

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use md5::{Digest as _, Md5};
use sha1::Sha1;

use crate::tibx::crypt::{key_len, testenc};
use crate::util::crc32c;

const PAGE: usize = 4096;
const BODY: usize = PAGE - 8;

/// One envelope-wrapped page.
pub fn page(ty: u8, body: &[u8]) -> Vec<u8> {
    assert!(body.len() <= BODY);
    let mut p = vec![0u8; PAGE];
    p[0] = 0x41;
    p[1] = ty;
    p[8..8 + body.len()].copy_from_slice(body);
    let c = crc32c(&p);
    p[4..8].copy_from_slice(&c.to_be_bytes());
    p
}

/// Recompute a page's checksum (after a deliberate edit that should pass).
pub fn reseal(p: &mut [u8]) {
    p[4..8].fill(0);
    let c = crc32c(p);
    p[4..8].copy_from_slice(&c.to_be_bytes());
}

fn leb(n: usize, out: &mut Vec<u8>) {
    let mut n = n;
    loop {
        let b = (n & 0x7F) as u8;
        n >>= 7;
        if n == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

/// A leaf cell area: groups of up to 24 cells (`None` value: deleted).
pub fn cell_area(cells: &[(Vec<u8>, Option<Vec<u8>>)], fixed: bool) -> Vec<u8> {
    let mut out = Vec::new();
    for g in cells.chunks(24) {
        let mut bm = 0u32;
        for (k, c) in g.iter().enumerate() {
            if c.1.is_some() {
                bm |= 1 << k;
            }
        }
        out.extend_from_slice(&[g.len() as u8, (bm >> 16) as u8, (bm >> 8) as u8, bm as u8]);
        for (k, v) in g {
            if fixed {
                out.extend_from_slice(k);
                if let Some(v) = v {
                    out.extend_from_slice(v);
                }
            } else {
                leb(k.len(), &mut out);
                leb(v.as_ref().map(|v| v.len()).unwrap_or(0), &mut out);
                out.extend_from_slice(k);
                if let Some(v) = v {
                    out.extend_from_slice(v);
                }
            }
        }
    }
    out
}

/// A tree superblock holding every cell in its mem part.
pub fn superblock(
    klen: usize,
    vlen: usize,
    cells: &[(Vec<u8>, Option<Vec<u8>>)],
    seal_key: Option<&[u8]>,
) -> Vec<u8> {
    let mut v = vec![0u8; 0x178];
    v[0..4].copy_from_slice(b"L-SB");
    v[4] = 1;
    v[5] = 10;
    v[0x10..0x14].copy_from_slice(&(klen as u32).to_be_bytes());
    v[0x14..0x18].copy_from_slice(&(vlen as u32).to_be_bytes());
    for k in 0..10 {
        v[0x18 + 32 * k..0x20 + 32 * k].copy_from_slice(&u64::MAX.to_be_bytes());
    }
    let d = cell_area(cells, klen != 0);
    let (enc, stored) = match seal_key {
        Some(k) if !cells.is_empty() => (0x80u8, testenc::seal(k, [7u8; 16], &d)),
        _ => (0u8, d.clone()),
    };
    v[0x158] = enc;
    v[0x15A..0x15C].copy_from_slice(&(cells.len() as u16).to_be_bytes());
    v[0x15C..0x160].copy_from_slice(&(stored.len() as u32).to_be_bytes());
    v[0x160..0x164].copy_from_slice(&(d.len() as u32).to_be_bytes());
    v.extend_from_slice(&stored);
    v
}

/// A descriptor item.
pub fn tlv(tag: u16, val: &[u8]) -> Vec<u8> {
    let mut o = tag.to_le_bytes().to_vec();
    if val.len() < 0x80 {
        o.push(val.len() as u8);
    } else {
        o.extend_from_slice(&((val.len() as u16) | 0x8000).to_be_bytes());
    }
    o.extend_from_slice(val);
    o
}

/// Encryption of a synthetic archive.
#[derive(Clone)]
pub struct Enc {
    /// Algorithm id (1, 2, 3).
    pub alg: u8,
    /// Password.
    pub password: Vec<u8>,
}

/// How the pages are cut into files.
#[derive(Clone, Default)]
pub struct Layout {
    /// Global page numbers where a new file starts.
    pub cuts: Vec<u64>,
    /// The last file's header copy declares its first page.
    pub declare_first: bool,
}

/// A synthetic `.tibx` archive under construction.
pub struct Tx {
    enc: Option<Enc>,
    data_key: Vec<u8>,
    /// Data pages (global numbers start after the first header).
    data: Vec<Vec<u8>>,
    /// Chunk id -> (data page index, pages, sha1).
    segs: BTreeMap<u64, (u64, u32, [u8; 20])>,
    extents: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    names: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    versions: Vec<(Vec<u8>, Option<Vec<u8>>)>,
    next_seg: u64,
    next_ext: BTreeMap<u32, u64>,
    next_stream: u64,
    /// Compress chunks with Zstandard (else stored).
    pub zstd: bool,
    /// Write the data map and chunk map as on-disk trees (leaves of 30
    /// cells under one directory page each, after the data) instead of in
    /// the header.
    pub disk_maps: bool,
}

/// On-disk tree pages: `(pages, root page of the data map, of the chunk map)`.
type TreePages = (Vec<Vec<u8>>, u64, u64);

/// Header pages reserved at the start.
pub const HEADER_PAGES: u64 = 60;

impl Tx {
    /// A new archive.
    pub fn new(enc: Option<Enc>) -> Tx {
        let data_key = enc
            .as_ref()
            .map(|e| {
                (0..key_len(e.alg).unwrap())
                    .map(|i| (i * 37 + 11) as u8)
                    .collect()
            })
            .unwrap_or_default();
        Tx {
            enc,
            data_key,
            data: Vec::new(),
            segs: BTreeMap::new(),
            extents: Vec::new(),
            names: Vec::new(),
            versions: Vec::new(),
            next_seg: 1,
            next_ext: BTreeMap::new(),
            next_stream: 100,
            zstd: true,
            disk_maps: false,
        }
    }

    /// A new stream id.
    pub fn stream(&mut self) -> u64 {
        self.next_stream += 1;
        self.next_stream
    }

    /// Store a chunk; its id.
    pub fn chunk(&mut self, data: &[u8]) -> u64 {
        let (comp, mut stored) = if self.zstd {
            (
                0x0301u16,
                ruzstd::encoding::compress_to_vec(
                    data,
                    ruzstd::encoding::CompressionLevel::Fastest,
                ),
            )
        } else {
            (0u16, data.to_vec())
        };
        let magic: &[u8] = if self.enc.is_some() {
            stored = testenc::seal(&self.data_key, [3u8; 16], &stored);
            b"SE\0\x01"
        } else {
            b"SG\0\x01"
        };
        let mut raw = vec![0u8; 0x24];
        raw[0..4].copy_from_slice(magic);
        raw[4..8].copy_from_slice(&(data.len() as u32).to_be_bytes());
        raw[8..12].copy_from_slice(&(stored.len() as u32).to_be_bytes());
        raw[16..18].copy_from_slice(&comp.to_be_bytes());
        raw.extend_from_slice(&stored);
        let first = self.data.len() as u64;
        for b in raw.chunks(BODY) {
            self.data.push(page(0xFF, b));
        }
        let id = self.next_seg;
        self.next_seg += 1;
        let sha: [u8; 20] = Sha1::digest(data).into();
        self.segs
            .insert(id, (first, (self.data.len() as u64 - first) as u32, sha));
        id
    }

    /// A data-map extent.
    pub fn extent(&mut self, stream: u64, off: u64, len: u64, version: u32, seg: u64, idx: u16) {
        let n = self.next_ext.entry(version).or_insert(0);
        *n += 1;
        let mut k = Vec::new();
        k.extend_from_slice(&stream.to_be_bytes());
        k.extend_from_slice(&off.to_be_bytes());
        k.extend_from_slice(&(len as u32).to_be_bytes()[1..]);
        k.extend_from_slice(&version.to_be_bytes());
        k.extend_from_slice(&n.to_be_bytes());
        let mut v = seg.to_be_bytes().to_vec();
        v.extend_from_slice(&idx.to_be_bytes());
        self.extents.push((k, Some(v)));
    }

    /// Write `data` at `off` of `stream` in `version`, in chunks of `chunk`
    /// bytes (all-zero pieces as zero extents).
    pub fn put(&mut self, stream: u64, version: u32, off: u64, data: &[u8], chunk: usize) {
        for (i, piece) in data.chunks(chunk).enumerate() {
            let at = off + (i * chunk) as u64;
            if piece.iter().all(|&b| b == 0) {
                self.extent(stream, at, piece.len() as u64, version, 0, 0xFFFF);
            } else {
                let s = self.chunk(piece);
                self.extent(stream, at, piece.len() as u64, version, s, 0xFFFF);
            }
        }
    }

    /// A name record.
    pub fn name(&mut self, version: u32, kind: u16, name: &str, streams: &[(u8, u64, u64)]) {
        let mut k = version.to_be_bytes().to_vec();
        k.extend_from_slice(&kind.to_be_bytes());
        k.push(0);
        k.extend_from_slice(name.as_bytes());
        let mut v = vec![0u8];
        for &(i, s, b) in streams {
            v.push(i);
            v.push(3);
            v.extend_from_slice(&s.to_be_bytes());
            v.extend_from_slice(&b.to_be_bytes());
        }
        self.names.push((k, Some(v)));
    }

    /// A version record.
    pub fn version(&mut self, id: u32, flags: u8, start_ms: u64) {
        let mut v = vec![0u8; 132];
        v[0..16].copy_from_slice(&[id as u8; 16]);
        v[0x10..0x18].copy_from_slice(&start_ms.to_be_bytes());
        v[0x18..0x20].copy_from_slice(&(start_ms + 60_000).to_be_bytes());
        v[0x44] = flags;
        self.versions.push((id.to_be_bytes().to_vec(), Some(v)));
    }

    /// A descriptor stream for `version`; its reference.
    pub fn desc(&mut self, version: u32, items: &[u8]) -> (u8, u64, u64) {
        let s = self.stream();
        self.put(s, version, 0, items, 1 << 20);
        (1, s, items.len() as u64)
    }

    /// Add a disk of `head` (its first bytes as stored) with partitions
    /// `(index, first sector, bytes, type byte)` holding `parts[i]`, in
    /// `version`; returns the partition streams.
    pub fn disk(
        &mut self,
        version: u32,
        sectors: u64,
        head: &[u8],
        parts: &[(u32, u64, &[u8], u8)],
        chunk: usize,
    ) -> Vec<u64> {
        let mut d = tlv(0x07, &((head.len() / 512) as u32).to_le_bytes());
        d.extend(tlv(0x12, &sectors.to_le_bytes()));
        d.extend(tlv(0x58, b"SYNTHETIC DISK"));
        let dref = self.desc(version, &d);
        let hs = self.stream();
        self.put(hs, version, 0, head, chunk);
        self.name(version, 1, "disk1", &[(0, hs, head.len() as u64), dref]);
        let mut out = Vec::new();
        for &(i, first, data, ty) in parts {
            let mut p = tlv(0x11, &first.to_le_bytes());
            p.extend(tlv(0x12, &((data.len() / 512) as u64).to_le_bytes()));
            p.extend(tlv(0x20, &512u32.to_le_bytes()));
            p.extend(tlv(0x3C, &[ty]));
            p.extend(tlv(0x45, &i.to_le_bytes()));
            let pref = self.desc(version, &p);
            let s = self.stream();
            self.put(s, version, 0, data, chunk);
            self.name(
                version,
                3,
                &format!("disk1/part{i}"),
                &[(0, s, data.len() as u64), pref],
            );
            out.push(s);
        }
        out
    }

    /// Re-reference existing streams in a later version (no data change).
    pub fn carry_names(&mut self, from: u32, to: u32) {
        let mine: Vec<_> = self
            .names
            .iter()
            .filter(|(k, _)| k[0..4] == from.to_be_bytes())
            .cloned()
            .collect();
        for (mut k, v) in mine {
            k[0..4].copy_from_slice(&to.to_be_bytes());
            self.names.push((k, v));
        }
    }

    fn segmap(&self) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
        let mut segmap = Vec::new();
        for (&id, &(first_data, pages, sha)) in &self.segs {
            let mut v = (pages).to_le_bytes().to_vec();
            v.extend_from_slice(&((HEADER_PAGES + first_data) as u32).to_be_bytes());
            v.extend_from_slice(&0x4000_0001u32.to_be_bytes());
            v.extend_from_slice(&sha);
            segmap.push((id.to_be_bytes().to_vec(), Some(v)));
        }
        segmap
    }

    /// One tree: leaves then a directory page, from global page `at`.
    fn tree(cells: &[(Vec<u8>, Option<Vec<u8>>)], at: u64, out: &mut Vec<Vec<u8>>) -> u64 {
        let tree_page = |magic: &[u8; 4], ty: u8, count: usize, area: &[u8]| {
            let mut b = vec![0u8; 0x34];
            b[0..4].copy_from_slice(magic);
            b[6..8].copy_from_slice(&(count as u16).to_be_bytes());
            b[8..12].copy_from_slice(&(area.len() as u32).to_be_bytes());
            b[0xC..0x10].copy_from_slice(&(area.len() as u32).to_be_bytes());
            b.extend_from_slice(area);
            page(ty, &b)
        };
        let mut dir = Vec::new();
        let leaves = cells.chunks(30).count();
        for (i, c) in cells.chunks(30).enumerate() {
            out.push(tree_page(b"LEAF", 0x03, c.len(), &cell_area(c, true)));
            dir.extend_from_slice(&c.last().unwrap().0);
            dir.extend_from_slice(&((at + i as u64) * PAGE as u64).to_be_bytes());
        }
        out.push(tree_page(b"LDIR", 0x04, leaves, &dir));
        at + leaves as u64
    }

    /// The on-disk map trees (empty unless `disk_maps`).
    fn tree_pages(&self) -> TreePages {
        let mut out = Vec::new();
        if !self.disk_maps {
            return (out, 0, 0);
        }
        let mut ext = self.extents.clone();
        ext.sort();
        let mut seg = self.segmap();
        seg.sort();
        let base = HEADER_PAGES + self.data.len() as u64;
        let dm = Tx::tree(&ext, base, &mut out);
        let sm = Tx::tree(&seg, base + out.len() as u64, &mut out);
        (out, dm, sm)
    }

    /// Global page numbers of the on-disk data map and chunk map roots.
    pub fn map_roots(&self) -> (u64, u64) {
        let (_, dm, sm) = self.tree_pages();
        (dm, sm)
    }

    fn header_body(&self, seq: u64, first: u64) -> Vec<u8> {
        let seal = self.enc.as_ref().map(|_| self.data_key.as_slice());
        let sorted = |mut c: Vec<(Vec<u8>, Option<Vec<u8>>)>| {
            c.sort();
            c
        };
        let segmap = self.segmap();
        let mut keys = Vec::new();
        if let Some(e) = &self.enc {
            keys.push((
                vec![1u8],
                Some(testenc::record(
                    e.alg,
                    &e.password,
                    [5u8; 16],
                    &self.data_key,
                )),
            ));
        }
        let mut slots: Vec<Vec<u8>> = vec![Vec::new(); 19];
        slots[0] = superblock(0, 0, &sorted(self.names.clone()), seal);
        if self.disk_maps {
            let (_, dm, sm) = self.tree_pages();
            let on_disk = |klen: usize, vlen: usize, root: u64| {
                let mut v = superblock(klen, vlen, &[], None);
                v[0x18..0x20].copy_from_slice(&(root * PAGE as u64).to_be_bytes());
                v[0x20..0x28].copy_from_slice(&(PAGE as u64).to_be_bytes());
                v
            };
            slots[1] = on_disk(31, 10, dm);
            slots[2] = on_disk(8, 32, sm);
        } else {
            slots[1] = superblock(31, 10, &sorted(self.extents.clone()), None);
            slots[2] = superblock(8, 32, &sorted(segmap), None);
        }
        slots[5] = superblock(4, 132, &sorted(self.versions.clone()), None);
        slots[7] = superblock(0, 0, &keys, None);
        slots[9] = b"disk\0\0\0{0000-synthetic}\0SYNTH\0drivesalvage test kit\0".to_vec();
        let mut h = vec![0u8; 0x400];
        h[0..4].copy_from_slice(b"ARCH");
        h[8..10].copy_from_slice(&8u16.to_be_bytes());
        h[0x0B] = self.enc.as_ref().map(|e| e.alg).unwrap_or(0);
        h[0x188..0x190].copy_from_slice(&seq.to_be_bytes());
        h[0x210..0x218].copy_from_slice(&first.to_be_bytes());
        for s in &slots {
            h.extend_from_slice(&(s.len() as u32).to_be_bytes());
            h.extend_from_slice(s);
            while h.len() % 4 != 0 {
                h.push(0);
            }
        }
        let n = h.len() as u32;
        h[4..8].copy_from_slice(&n.to_be_bytes());
        h
    }

    fn header_pages(&self, seq: u64, first: u64) -> Vec<Vec<u8>> {
        let h = self.header_body(seq, first);
        let pages: Vec<Vec<u8>> = h.chunks(BODY).map(|b| page(0x01, b)).collect();
        assert!(
            pages.len() as u64 <= HEADER_PAGES,
            "synthetic header too large"
        );
        pages
    }

    /// All global pages: a header copy (sequence 10) at page 0, the data,
    /// and a header copy (sequence 8) at the end.
    pub fn pages(&self, layout: &Layout) -> Vec<Vec<u8>> {
        let mut out = self.header_pages(10, 0);
        while (out.len() as u64) < HEADER_PAGES {
            out.push(page(0xFF, &[]));
        }
        out.extend(self.data.iter().cloned());
        out.extend(self.tree_pages().0);
        let last_first = layout.cuts.last().copied().unwrap_or(0);
        let first = if layout.declare_first { last_first } else { 0 };
        out.extend(self.header_pages(8, first));
        out
    }

    /// Write the archive as `dir/name.tibx` (and `name-000N.tibx` per cut).
    pub fn write(&self, dir: &Path, name: &str, layout: &Layout) -> Vec<PathBuf> {
        let pages = self.pages(layout);
        let mut bounds = vec![0u64];
        bounds.extend(layout.cuts.iter().copied());
        bounds.push(pages.len() as u64);
        let mut paths = Vec::new();
        for (i, w) in bounds.windows(2).enumerate() {
            let p = if i == 0 {
                dir.join(format!("{name}.tibx"))
            } else {
                dir.join(format!("{name}-{i:04}.tibx"))
            };
            let mut f = std::fs::File::create(&p).unwrap();
            for pg in &pages[w[0] as usize..w[1] as usize] {
                f.write_all(pg).unwrap();
            }
            paths.push(p);
        }
        paths
    }

    /// Global page of chunk `id`'s first page.
    pub fn chunk_page(&self, id: u64) -> u64 {
        HEADER_PAGES + self.segs[&id].0
    }
}

/// A small FAT-less "file system": recognisable bytes for a partition.
pub fn pattern(len: usize, seed: u8) -> Vec<u8> {
    let mut x = 0x9E37_79B9u32 ^ u32::from(seed);
    (0..len)
        .map(|i| {
            if (i / 4096) % 5 == 3 {
                0
            } else {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x >> 11) as u8
            }
        })
        .collect()
}

// ---------------------------------------------------------------- .tib

fn deflate_rec(ty: u8, payload: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::DeflateEncoder::new(vec![ty], flate2::Compression::fast());
    e.write_all(payload).unwrap();
    let mut v = e.finish().unwrap();
    let mut c = flate2::Crc::new();
    c.update(payload);
    v.extend_from_slice(&c.sum().to_le_bytes());
    v
}

fn zlib_rec(ty: u8, payload: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::ZlibEncoder::new(vec![ty], flate2::Compression::fast());
    e.write_all(payload).unwrap();
    e.finish().unwrap()
}

fn utf16(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
}

/// A synthetic `.tib` entry.
#[derive(Clone)]
pub struct TibEntry {
    /// Path (`N:/dir/file`).
    pub path: String,
    /// Kind code (0 file, 0x80 dir, 0x83 root, 0x96 junction).
    pub kind: u32,
    /// Data (files).
    pub data: Vec<u8>,
    /// Junction target.
    pub link: Option<String>,
    /// Modified (ms).
    pub mtime_ms: u64,
}

/// A synthetic `.tib` backup: slices written as `dir/NAME_kind_b1_sN_v1.tib`.
pub struct Tb {
    /// Bytes of every slice so far (archive offsets).
    pub base: u64,
    /// Where each path's metadata lives (carried to later slices).
    pub meta: BTreeMap<String, (u64, TibEntry)>,
    /// Settings encryption value.
    pub encryption: String,
    /// Data block size.
    pub block: usize,
    /// Archive offsets of every data record written (for damage tests).
    pub blocks: Vec<u64>,
}

impl Default for Tb {
    fn default() -> Self {
        Tb {
            base: 0,
            meta: BTreeMap::new(),
            encryption: "none".into(),
            block: 4096,
            blocks: Vec::new(),
        }
    }
}

impl Tb {
    /// Write slice `n` with `changed` entries (new or changed) and `removed`
    /// paths; everything else carries over. Returns the file path.
    pub fn slice(
        &mut self,
        dir: &Path,
        name: &str,
        n: u32,
        changed: &[TibEntry],
        removed: &[&str],
    ) -> PathBuf {
        let mut d: Vec<u8> = Vec::new();
        let at = |d: &Vec<u8>, base: u64| base + d.len() as u64;
        let mut fresh = BTreeMap::new();
        for e in changed {
            let mut handles = Vec::new();
            if e.kind == 0 {
                for (i, b) in e.data.chunks(self.block).enumerate() {
                    let off = at(&d, self.base);
                    self.blocks.push(off);
                    d.extend(zlib_rec(109, b));
                    let h: [u8; 16] = Md5::digest(b).into();
                    handles.push(((i * self.block) as u64, off, h));
                }
            }
            let meta = at(&d, self.base);
            d.extend(deflate_rec(102, &[0u8; 5]));
            d.extend(deflate_rec(1, &[0x20, 0, 0, 0]));
            if e.kind == 0 {
                let mut idx = vec![1u8, 2, 0, 0x10, 1, 0, 0, 0];
                idx.extend_from_slice(&(e.data.len() as u64).to_le_bytes());
                idx.extend_from_slice(&(handles.len() as u32).to_le_bytes());
                for (fo, ao, h) in &handles {
                    idx.extend_from_slice(&fo.to_le_bytes());
                    idx.extend_from_slice(&ao.to_le_bytes());
                    idx.extend_from_slice(h);
                }
                idx.extend_from_slice(&[1, 0, 4, 0x80]);
                d.extend(zlib_rec(108, &idx));
            } else {
                d.extend(deflate_rec(2, &[0u8; 8]));
            }
            let mut t = e.mtime_ms.to_le_bytes().to_vec();
            t.extend_from_slice(&e.mtime_ms.to_le_bytes());
            d.extend(deflate_rec(5, &t));
            fresh.insert(e.path.clone(), (meta, e.clone()));
        }
        for r in removed {
            self.meta.remove(*r);
        }
        let mut view: BTreeMap<String, (u64, TibEntry, bool)> = self
            .meta
            .iter()
            .map(|(k, (m, e))| (k.clone(), (*m, e.clone(), false)))
            .collect();
        for (k, (m, e)) in &fresh {
            view.insert(k.clone(), (*m, e.clone(), true));
            self.meta.insert(k.clone(), (*m, e.clone()));
        }
        // Settings.
        let meta_off = at(&d, self.base);
        let mut cfg = vec![0u8; 0x80];
        cfg[68..76].copy_from_slice(&1_798_154_135_980u64.to_le_bytes());
        cfg.extend(utf16(&format!(
            "<metainfo><encryption value=\"{}\"/><compression value=\"normal\"/>\
             <productinfo name=\"Synthetic\"/><version major=\"1\" minor=\"0\"/>\
             <build number=\"7\"/></metainfo>",
            self.encryption
        )));
        d.extend(deflate_rec(101, &cfg));
        if n > 1 {
            // Incremental slices carry a second settings record.
            d.extend(deflate_rec(101, &cfg));
        }
        // Listing.
        let mut l = (view.len() as u32).to_le_bytes().to_vec();
        for (path, (m, e, new)) in &view {
            let mut p16 = utf16(path);
            p16.extend_from_slice(&[0, 0]);
            l.extend_from_slice(&((p16.len() / 2) as u32).to_le_bytes());
            l.extend_from_slice(&p16);
            let leaf = path.rsplit('/').next().unwrap_or(path);
            let n16 = utf16(leaf);
            let mut r = Vec::new();
            r.extend_from_slice(&((n16.len() / 2) as u32).to_le_bytes());
            r.extend_from_slice(&n16);
            r.extend_from_slice(&((n16.len() / 2) as u32).to_le_bytes());
            r.extend_from_slice(&n16);
            r.extend_from_slice(&e.mtime_ms.to_le_bytes());
            r.extend_from_slice(&0u32.to_le_bytes());
            r.extend_from_slice(&(e.data.len() as u64).to_le_bytes());
            r.extend_from_slice(&(e.data.len() as u64).to_le_bytes());
            r.extend_from_slice(&m.to_le_bytes());
            r.extend_from_slice(&e.kind.to_le_bytes());
            r.extend_from_slice(&m.to_le_bytes());
            r.extend_from_slice(&u32::from(*new).to_le_bytes());
            r.extend_from_slice(&0u32.to_le_bytes());
            r.extend_from_slice(&[0u8; 4]);
            if let Some(t) = &e.link {
                let t16 = utf16(t);
                r.extend_from_slice(&((t16.len() / 2) as u32).to_le_bytes());
                r.extend_from_slice(&t16);
            }
            l.extend_from_slice(&((r.len() / 2) as u32).to_le_bytes());
            l.extend_from_slice(&r);
        }
        d.extend(deflate_rec(103, &l));
        d.push(104);
        d.extend_from_slice(&(view.len() as u64).to_le_bytes());
        d.extend_from_slice(&meta_off.to_le_bytes());
        d.extend_from_slice(&crate::tib::FILES_TRAILER);
        // File.
        let mut h = crate::tib::MAGIC.to_vec();
        h.extend_from_slice(&0x20u16.to_le_bytes());
        h.extend_from_slice(&0u16.to_le_bytes());
        h.extend_from_slice(&[0xA5, 0x5A, 1, 2, 3, 4, 5, 6, n as u8, 0, 0, 0]);
        h.extend_from_slice(&n.to_le_bytes());
        h.extend_from_slice(&0u32.to_le_bytes());
        h.extend_from_slice(&0x20u32.to_le_bytes());
        let kind = if n == 1 { "full" } else { "inc" };
        let p = dir.join(format!("{name}_{kind}_b1_s{n}_v1.tib"));
        let mut f = Vec::new();
        f.extend_from_slice(&h);
        f.extend_from_slice(&d);
        f.extend_from_slice(&[0u8; 8]);
        f.extend_from_slice(&(d.len() as u64).to_le_bytes());
        f.extend(h.iter().rev());
        std::fs::write(&p, f).unwrap();
        self.base += d.len() as u64;
        p
    }
}

/// A file entry.
pub fn file(path: &str, data: Vec<u8>) -> TibEntry {
    TibEntry {
        path: path.into(),
        kind: 0,
        data,
        link: None,
        mtime_ms: 1_700_000_000_000,
    }
}

/// A folder entry.
pub fn folder(path: &str, kind: u32) -> TibEntry {
    TibEntry {
        path: path.into(),
        kind,
        data: Vec::new(),
        link: None,
        mtime_ms: 1_700_000_000_000,
    }
}
