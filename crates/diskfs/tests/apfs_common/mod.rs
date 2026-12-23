// SPDX-License-Identifier: GPL-3.0-or-later
//! A small APFS container writer for tests: one volume, a file tree with
//! regular, sparse and empty files, folders and symlinks, laid out as
//! "Apple File System Reference" (2020-06-22) describes (container and
//! volume superblocks, object maps, a one- or two-level file-system tree).
//! No space manager or reaper is written, so `apfsck` rejects these images;
//! libfsapfs' `fsapfsinfo` reads them and is used as the second opinion.
#![allow(dead_code)]

use std::collections::BTreeMap;

pub const BS: usize = 4096;
pub const VOL_OID: u64 = 1026;
const FIRST_NODE_OID: u64 = 1028;
pub const XID: u64 = 7;

/// A tree to write.
#[derive(Debug, Clone)]
pub enum Node {
    Dir(Vec<(String, Node)>),
    File(Vec<u8>),
    /// Size and data islands (offset, bytes); the rest are holes.
    Sparse(u64, Vec<(u64, Vec<u8>)>),
    Link(String),
}

fn crc32c(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0x82f6_3b78
            } else {
                c >> 1
            };
        }
    }
    !c
}

/// The 22-bit name hash of a directory record (ASCII and precomposed-free
/// names: NFD is the identity).
pub fn name_hash(name: &str, case_insensitive: bool) -> u32 {
    let s = if case_insensitive {
        name.to_lowercase()
    } else {
        name.to_string()
    };
    let mut u = Vec::new();
    for ch in s.chars() {
        u.extend_from_slice(&(ch as u32).to_le_bytes());
    }
    (!crc32c(&u)) & 0x3f_ffff
}

fn fletcher64(b: &[u8]) -> u64 {
    const M: u64 = 0xffff_ffff;
    let (mut s1, mut s2) = (0u64, 0u64);
    for w in b[8..].as_chunks::<4>().0 {
        s1 = (s1 + u32::from_le_bytes(*w) as u64) % M;
        s2 = (s2 + s1) % M;
    }
    let c1 = M - (s1 + s2) % M;
    let c2 = M - (s1 + c1) % M;
    (c2 << 32) | c1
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

fn header(b: &mut [u8], oid: u64, ty: u32, sub: u32) {
    put64(b, 8, oid);
    put64(b, 16, XID);
    put32(b, 24, ty);
    put32(b, 28, sub);
}

fn seal(b: &mut [u8]) {
    let c = fletcher64(b);
    put64(b, 0, c);
}

/// A B-tree node with variable (kvloc) or fixed (kvoff, sizes) entries.
#[allow(clippy::too_many_arguments)]
fn node(
    oid: u64,
    ty: u32,
    sub: u32,
    flags: u16,
    level: u16,
    kv: &[(Vec<u8>, Vec<u8>)],
    fixed: Option<(u32, u32)>,
    info: Option<(u32, u64, u64)>,
) -> Vec<u8> {
    let mut b = vec![0u8; BS];
    header(&mut b, oid, ty, sub);
    let root = flags & 1 != 0;
    let esz = if fixed.is_some() { 4 } else { 8 };
    let tlen = (kv.len() * esz).div_ceil(8) * 8;
    let kstart = 56 + tlen;
    let vend = if root { BS - 40 } else { BS };
    let (mut ko, mut vo) = (0usize, 0usize);
    for (i, (k, v)) in kv.iter().enumerate() {
        let e = 56 + esz * i;
        b[kstart + ko..kstart + ko + k.len()].copy_from_slice(k);
        vo += v.len().div_ceil(8) * 8;
        b[vend - vo..vend - vo + v.len()].copy_from_slice(v);
        if fixed.is_some() {
            put16(&mut b, e, ko as u16);
            put16(&mut b, e + 2, vo as u16);
        } else {
            put16(&mut b, e, ko as u16);
            put16(&mut b, e + 2, k.len() as u16);
            put16(&mut b, e + 4, vo as u16);
            put16(&mut b, e + 6, v.len() as u16);
        }
        ko += k.len().div_ceil(8) * 8;
    }
    assert!(kstart + ko <= vend - vo, "node overflow");
    put16(&mut b, 32, flags);
    put16(&mut b, 34, level);
    put32(&mut b, 36, kv.len() as u32);
    put16(&mut b, 40, 0);
    put16(&mut b, 42, tlen as u16);
    put16(&mut b, 44, ko as u16);
    put16(&mut b, 46, (vend - vo - kstart - ko) as u16);
    put16(&mut b, 48, 0xffff);
    put16(&mut b, 52, 0xffff);
    if let Some((bflags, keys, nodes)) = info {
        let i = BS - 40;
        put32(&mut b, i, bflags);
        put32(&mut b, i + 4, BS as u32);
        let (ks, vs) = fixed.unwrap_or((0, 0));
        put32(&mut b, i + 8, ks);
        put32(&mut b, i + 12, vs);
        put32(
            &mut b,
            i + 16,
            kv.iter().map(|x| x.0.len()).max().unwrap_or(0) as u32,
        );
        put32(
            &mut b,
            i + 20,
            kv.iter().map(|x| x.1.len()).max().unwrap_or(0) as u32,
        );
        put64(&mut b, i + 24, keys);
        put64(&mut b, i + 32, nodes);
    }
    seal(&mut b);
    b
}

fn jkey(id: u64, ty: u64) -> Vec<u8> {
    (id | ty << 60).to_le_bytes().to_vec()
}

fn inode(parent: u64, id: u64, mode: u16, nlink: u32, size: Option<u64>, name: &str) -> Vec<u8> {
    let mut v = vec![0u8; 92];
    put64(&mut v, 0, parent);
    put64(&mut v, 8, id);
    for o in [16, 24, 32, 40] {
        put64(&mut v, o, 1_700_000_000_000_000_000 + id);
    }
    put32(&mut v, 56, nlink);
    put32(&mut v, 72, 501);
    put32(&mut v, 76, 20);
    put16(&mut v, 80, mode);
    // Extended fields: the name (INO_EXT_TYPE_NAME) and, for files, the
    // data stream (INO_EXT_TYPE_DSTREAM, a 40-byte j_dstream_t).
    let mut fields: Vec<(u8, u8, Vec<u8>)> = vec![(4, 0x2, [name.as_bytes(), &[0]].concat())];
    if let Some(s) = size {
        let mut d = vec![0u8; 40];
        put64(&mut d, 0, s);
        put64(&mut d, 8, s.div_ceil(BS as u64) * BS as u64);
        fields.push((8, 0x20, d));
    }
    let n = fields.len();
    let mut x = vec![0u8; 4 + 4 * n];
    put16(&mut x, 0, n as u16);
    let mut data = Vec::new();
    for (i, (t, f, d)) in fields.iter().enumerate() {
        x[4 + 4 * i] = *t;
        x[5 + 4 * i] = *f;
        put16(&mut x, 6 + 4 * i, d.len() as u16);
        data.extend_from_slice(d);
        data.resize(data.len().div_ceil(8) * 8, 0);
    }
    put16(&mut x, 2, data.len() as u16);
    v.extend_from_slice(&x);
    v.extend_from_slice(&data);
    v
}

struct W {
    recs: BTreeMap<(u64, u64, Vec<u8>), Vec<u8>>,
    data: Vec<Vec<u8>>,
    next_id: u64,
    first_data: u64,
    ci: bool,
    files: u64,
    dirs: u64,
    links: u64,
}

impl W {
    fn add(&mut self, id: u64, ty: u64, sub: Vec<u8>, key: Vec<u8>, val: Vec<u8>) {
        let mut k = jkey(id, ty);
        k.extend_from_slice(&key);
        self.recs.insert((id, ty, sub), [k, val].concat());
    }

    fn drec(&mut self, parent: u64, name: &str, id: u64, dtype: u16) {
        let h = name_hash(name, self.ci);
        let mut key = Vec::new();
        key.extend_from_slice(&(((h << 10) | (name.len() as u32 + 1)).to_le_bytes()));
        key.extend_from_slice(name.as_bytes());
        key.push(0);
        let mut v = vec![0u8; 18];
        put64(&mut v, 0, id);
        put64(&mut v, 8, 1_700_000_000_000_000_000);
        put16(&mut v, 16, dtype);
        let sub = [h.to_be_bytes().to_vec(), name.as_bytes().to_vec()].concat();
        self.add(parent, 9, sub, key, v);
    }

    fn extent(&mut self, id: u64, off: u64, len: u64, phys: u64) {
        let mut v = vec![0u8; 24];
        put64(&mut v, 0, len);
        put64(&mut v, 8, phys);
        self.add(
            id,
            8,
            off.to_be_bytes().to_vec(),
            off.to_le_bytes().to_vec(),
            v,
        );
    }

    /// Store `bytes` in new blocks; returns the first block number.
    fn store(&mut self, bytes: &[u8]) -> u64 {
        let at = self.first_data + self.data.len() as u64;
        for c in bytes.chunks(BS) {
            let mut b = c.to_vec();
            b.resize(BS, 0);
            self.data.push(b);
        }
        at
    }

    fn put(&mut self, parent: u64, name: &str, n: &Node) {
        let id = self.next_id;
        self.next_id += 1;
        match n {
            Node::Dir(kids) => {
                self.dirs += 1;
                self.drec(parent, name, id, 4);
                self.add(
                    id,
                    3,
                    vec![],
                    vec![],
                    inode(parent, id, 0o040755, kids.len() as u32, None, name),
                );
                for (k, c) in kids {
                    self.put(id, k, c);
                }
            }
            Node::File(d) => {
                self.files += 1;
                self.drec(parent, name, id, 8);
                self.add(
                    id,
                    3,
                    vec![],
                    vec![],
                    inode(parent, id, 0o100644, 1, Some(d.len() as u64), name),
                );
                if !d.is_empty() {
                    self.add(id, 6, vec![], vec![], 1u32.to_le_bytes().to_vec());
                    let at = self.store(d);
                    self.extent(id, 0, (d.len() as u64).div_ceil(BS as u64) * BS as u64, at);
                }
            }
            Node::Sparse(size, islands) => {
                self.files += 1;
                self.drec(parent, name, id, 8);
                self.add(
                    id,
                    3,
                    vec![],
                    vec![],
                    inode(parent, id, 0o100644, 1, Some(*size), name),
                );
                self.add(id, 6, vec![], vec![], 1u32.to_le_bytes().to_vec());
                let mut pos = 0u64;
                for (k, (off, d)) in islands.iter().enumerate() {
                    assert_eq!(off % BS as u64, 0);
                    if *off > pos && k % 2 == 0 {
                        // An explicit hole record (physical block 0).
                        self.extent(id, pos, off - pos, 0);
                    }
                    let at = self.store(d);
                    let len = (d.len() as u64).div_ceil(BS as u64) * BS as u64;
                    self.extent(id, *off, len, at);
                    pos = off + len;
                }
            }
            Node::Link(t) => {
                self.links += 1;
                self.drec(parent, name, id, 10);
                self.add(
                    id,
                    3,
                    vec![],
                    vec![],
                    inode(parent, id, 0o120755, 1, None, name),
                );
                let xname = b"com.apple.fs.symlink\0";
                let mut key = (xname.len() as u16).to_le_bytes().to_vec();
                key.extend_from_slice(xname);
                let mut v = vec![0u8; 4];
                put16(&mut v, 0, 0x2 | 0x4);
                put16(&mut v, 2, t.len() as u16 + 1);
                v.extend_from_slice(t.as_bytes());
                v.push(0);
                self.add(id, 4, xname.to_vec(), key, v);
            }
        }
    }
}

/// Layout: 0 superblock, 1-2 descriptor area (checkpoint map, superblock),
/// 3 data area, 4-5 container object map, 6 volume superblock, 7-8 volume
/// object map, 9.. tree nodes (the root first), then file data.
pub fn build(root: &[(String, Node)], name: &str, case_insensitive: bool) -> Vec<u8> {
    let mut w = W {
        recs: BTreeMap::new(),
        data: Vec::new(),
        next_id: 16,
        first_data: 0,
        ci: case_insensitive,
        files: 0,
        dirs: 0,
        links: 0,
    };
    // Count tree nodes first: write the records into a dry run.
    let mut probe = W {
        recs: BTreeMap::new(),
        data: Vec::new(),
        next_id: 16,
        first_data: 0,
        ci: case_insensitive,
        files: 0,
        dirs: 0,
        links: 0,
    };
    probe.add(
        2,
        3,
        vec![],
        vec![],
        inode(1, 2, 0o040755, root.len() as u32, None, "root"),
    );
    probe.add(
        3,
        3,
        vec![],
        vec![],
        inode(1, 3, 0o040755, 0, None, "private-dir"),
    );
    for (n, c) in root {
        probe.put(2, n, c);
    }
    let leaves = pack(&probe.recs.values().map(split).collect::<Vec<_>>()).len();
    let tree_nodes = if leaves == 1 { 1 } else { leaves + 1 };
    w.first_data = 9 + tree_nodes as u64;
    w.add(
        2,
        3,
        vec![],
        vec![],
        inode(1, 2, 0o040755, root.len() as u32, None, "root"),
    );
    w.add(
        3,
        3,
        vec![],
        vec![],
        inode(1, 3, 0o040755, 0, None, "private-dir"),
    );
    for (n, c) in root {
        w.put(2, n, c);
    }
    let recs: Vec<(Vec<u8>, Vec<u8>)> = w.recs.values().map(split).collect();
    let groups = pack(&recs);
    assert_eq!(groups.len(), leaves);
    let total = w.first_data + w.data.len() as u64 + 16;
    let mut img = vec![0u8; total as usize * BS];
    let mut put_block =
        |n: u64, b: &[u8]| img[n as usize * BS..(n as usize + 1) * BS].copy_from_slice(b);
    // File-system tree.
    let mut omap_kv = Vec::new();
    let nkeys = recs.len() as u64;
    if groups.len() == 1 {
        let b = node(
            FIRST_NODE_OID,
            0x2,
            0xe,
            0x3,
            0,
            &groups[0],
            None,
            Some((0, nkeys, 1)),
        );
        put_block(9, &b);
        omap_kv.push((FIRST_NODE_OID, 9));
    } else {
        let mut index = Vec::new();
        for (i, g) in groups.iter().enumerate() {
            let oid = FIRST_NODE_OID + 1 + i as u64;
            put_block(10 + i as u64, &node(oid, 0x3, 0xe, 0x2, 0, g, None, None));
            omap_kv.push((oid, 10 + i as u64));
            index.push((g[0].0.clone(), oid.to_le_bytes().to_vec()));
        }
        put_block(
            9,
            &node(
                FIRST_NODE_OID,
                0x2,
                0xe,
                0x1,
                1,
                &index,
                None,
                Some((0, nkeys, 1 + groups.len() as u64)),
            ),
        );
        omap_kv.push((FIRST_NODE_OID, 9));
    }
    omap_kv.sort();
    // Volume object map.
    let kv: Vec<_> = omap_kv
        .iter()
        .map(|&(oid, p)| (omap_key(oid), omap_val(p)))
        .collect();
    put_block(
        8,
        &node(
            8,
            0x4000_0002,
            0xb,
            0x7,
            0,
            &kv,
            Some((16, 16)),
            Some((0x10, kv.len() as u64, 1)),
        ),
    );
    put_block(7, &omap_phys(7, 8));
    // Volume superblock.
    let mut v = vec![0u8; BS];
    header(&mut v, VOL_OID, 0xd, 0);
    v[32..36].copy_from_slice(b"APSB");
    put64(&mut v, 56, if case_insensitive { 1 } else { 0 });
    put32(&mut v, 116, 0x2);
    put32(&mut v, 120, 0x4000_0002);
    put32(&mut v, 124, 0x4000_0002);
    put64(&mut v, 128, 7);
    put64(&mut v, 136, FIRST_NODE_OID);
    put64(&mut v, 176, w.next_id);
    put64(&mut v, 184, w.files);
    put64(&mut v, 192, w.dirs);
    put64(&mut v, 200, w.links);
    v[240..256].copy_from_slice(&[0x5a; 16]);
    put64(&mut v, 264, 1); // unencrypted
    v[272..272 + 9].copy_from_slice(b"ds-synth\0");
    v[704..704 + name.len()].copy_from_slice(name.as_bytes());
    seal(&mut v);
    put_block(6, &v);
    // Container object map.
    let kv = vec![(omap_key(VOL_OID), omap_val(6))];
    put_block(
        5,
        &node(
            5,
            0x4000_0002,
            0xb,
            0x7,
            0,
            &kv,
            Some((16, 16)),
            Some((0x10, 1, 1)),
        ),
    );
    put_block(4, &omap_phys(4, 5));
    // Container superblock, at block 0 and in the descriptor area.
    let mut nx = vec![0u8; BS];
    header(&mut nx, 1, 0x8000_0001, 0);
    nx[32..36].copy_from_slice(b"NXSB");
    put32(&mut nx, 36, BS as u32);
    put64(&mut nx, 40, total);
    put64(&mut nx, 64, 0x2);
    nx[72..88].copy_from_slice(&[0xa5; 16]);
    put64(&mut nx, 88, FIRST_NODE_OID + 1000);
    put64(&mut nx, 96, XID + 1);
    put32(&mut nx, 104, 2); // descriptor blocks
    put32(&mut nx, 108, 1); // data blocks
    put64(&mut nx, 112, 1); // descriptor base
    put64(&mut nx, 120, 3); // data base
    put32(&mut nx, 128, 0); // next descriptor
    put32(&mut nx, 136, 0); // descriptor index
    put32(&mut nx, 140, 2); // descriptor length
    put64(&mut nx, 160, 4);
    put32(&mut nx, 180, 100);
    put64(&mut nx, 184, VOL_OID);
    seal(&mut nx);
    put_block(0, &nx);
    put_block(2, &nx);
    // The checkpoint map (no ephemeral objects) in the descriptor area.
    let mut cm = vec![0u8; BS];
    header(&mut cm, 1, 0x4000_000c, 0);
    put32(&mut cm, 32, 1); // CHECKPOINT_MAP_LAST
    seal(&mut cm);
    put_block(1, &cm);
    for (i, d) in w.data.iter().enumerate() {
        put_block(w.first_data + i as u64, d);
    }
    img
}

fn omap_key(oid: u64) -> Vec<u8> {
    [oid.to_le_bytes(), XID.to_le_bytes()].concat()
}

fn omap_val(p: u64) -> Vec<u8> {
    let mut v = vec![0u8; 16];
    put32(&mut v, 4, BS as u32);
    put64(&mut v, 8, p);
    v
}

fn omap_phys(at: u64, tree: u64) -> Vec<u8> {
    let mut b = vec![0u8; BS];
    header(&mut b, at, 0x4000_000b, 0);
    put32(&mut b, 40, 0x4000_0002);
    put32(&mut b, 44, 0x4000_0002);
    put64(&mut b, 48, tree);
    seal(&mut b);
    b
}

/// A stored record: the key is the j_key_t plus the type's key fields.
#[allow(clippy::ptr_arg)] // used as `.map(split)` over `Vec<u8>` values
fn split(r: &Vec<u8>) -> (Vec<u8>, Vec<u8>) {
    // Records were stored as key ++ value; the key length depends on type.
    let ty = u64::from_le_bytes(r[0..8].try_into().unwrap()) >> 60;
    let kl = match ty {
        9 => 12 + (u32::from_le_bytes(r[8..12].try_into().unwrap()) & 0x3ff) as usize,
        8 => 16,
        4 => 10 + u16::from_le_bytes(r[8..10].try_into().unwrap()) as usize,
        _ => 8,
    };
    (r[..kl].to_vec(), r[kl..].to_vec())
}

/// Group records into leaves that fit a node (with room for a root's
/// btree_info when there is one leaf).
fn pack(recs: &[(Vec<u8>, Vec<u8>)]) -> Vec<Vec<(Vec<u8>, Vec<u8>)>> {
    let room = BS - 56 - 40;
    let mut out: Vec<Vec<(Vec<u8>, Vec<u8>)>> = vec![Vec::new()];
    let mut used = 0;
    for r in recs {
        let need = 8 + r.0.len().div_ceil(8) * 8 + r.1.len().div_ceil(8) * 8;
        if used + need > room {
            out.push(Vec::new());
            used = 0;
        }
        used += need;
        out.last_mut().unwrap().push(r.clone());
    }
    out
}
