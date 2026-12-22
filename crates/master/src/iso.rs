// SPDX-License-Identifier: GPL-3.0-or-later
//! ISO 9660 with Joliet and Rock Ridge: directory hierarchies, directory
//! records, path tables and volume descriptors.
//!
//! # Provenance
//!
//! Written from the public standards:
//! - ECMA-119 4th edition (2019): 6.2.1 (system area of 16 sectors, volume
//!   descriptors from logical sector 16), 6.5.1 (a file may be recorded in
//!   several extents: file sections, each with its own directory record, all but
//!   the last flagged multi-extent, consecutive in the directory), 6.8.1.1 (a
//!   directory record does not cross a logical sector boundary), 6.8.2.1 (eight
//!   directory levels), 6.9 (path table: L and M forms, records ordered by level,
//!   parent directory number, identifier; 9.4 field layout), 8.4 (primary volume
//!   descriptor field positions), 8.5 (supplementary volume descriptor: escape
//!   sequences at byte 88), 8.3 (volume descriptor set terminator), 9.1 (directory
//!   record; 9.1.6 file flags: hidden 1, directory 2, multi-extent 128), 9.3
//!   (records ordered by file identifier: name, then extension, then version), and
//!   10 (interchange levels 1-3; level 3 allows multiple extents).
//! - Joliet specification (Microsoft, 1995): supplementary volume descriptor with
//!   escape sequence `%/E` (UCS-2 level 3), identifiers in UCS-2 big-endian.
//! - IEEE P1281 / P1282 draft 1.12 (SUSP / Rock Ridge), see [`crate::rrip`];
//!   RRIP 4.1.5: a directory below level 8 is moved to `RR_MOVED` (recorded with
//!   `RE`), its old parent gets a placeholder record with `CL`, and its `..`
//!   record carries `PL`.
//!
//! No ISO 9660 implementation's source code was read. Original code.

use crate::bytes::{both16, both32, put, put32, sectors, u32_of, SECTOR};
use crate::error::MasterError;
use crate::flat::{posix_mode, FKind, Flat};
use crate::names::{a_chars, d_chars, IsoNamer, JolietNamer};
use crate::plan::VolumeIds;
use crate::rrip::{self, CePool};
use crate::time::Time;
use crate::tree::SpecialKind;

/// Largest file section: the largest multiple of the block size that a 32-bit
/// data length can hold, so every section but the last fills whole blocks.
pub(crate) const MAX_SECTION: u64 = 0xFFFF_F800;
/// Largest file without multiple extents (levels 1 and 2).
pub(crate) const MAX_SINGLE: u64 = 0xFFFF_FFFF;

const FLAG_HIDDEN: u8 = 0x01;
const FLAG_DIR: u8 = 0x02;
const FLAG_MULTI: u8 = 0x80;

/// What a directory record points at.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Target {
    /// A directory of this hierarchy.
    Dir(usize),
    /// A regular file (node).
    File(usize),
    /// Placeholder for a relocated directory (Rock Ridge `CL`).
    Moved { node: usize, dir: usize },
    /// A symbolic link or special file (Rock Ridge only).
    Other(usize),
}

#[derive(Debug, Clone)]
pub(crate) struct IsoChild {
    pub ident: Vec<u8>,
    pub target: Target,
    key: (Vec<u8>, Vec<u8>),
}

impl IsoChild {
    fn new(ident: Vec<u8>, target: Target, joliet: bool) -> IsoChild {
        let key = sort_key(&ident, joliet);
        IsoChild { ident, target, key }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct IsoDir {
    /// Tree node (`None`: the `RR_MOVED` directory).
    pub node: Option<usize>,
    /// Parent in this hierarchy (the root is its own parent).
    pub parent: usize,
    /// Where a relocated directory logically belongs.
    pub orig_parent: Option<usize>,
    pub ident: Vec<u8>,
    pub level: usize,
    pub children: Vec<IsoChild>,
    /// Path table directory number (1-based).
    pub number: u16,
}

/// One directory hierarchy (primary or Joliet).
#[derive(Debug, Clone)]
pub(crate) struct IsoTree {
    pub joliet: bool,
    pub rr: bool,
    pub dirs: Vec<IsoDir>,
    /// Directory indices in path table order.
    pub order: Vec<usize>,
    /// Names shortened or made unique.
    pub renamed: u64,
    /// Symbolic links and special files left out (no Rock Ridge).
    pub omitted: u64,
    /// Directories moved to `RR_MOVED`.
    pub relocated: u64,
}

/// ECMA-119 9.3 ordering key: name part, then extension; the version is dropped
/// (every file has version 1).
fn sort_key(ident: &[u8], joliet: bool) -> (Vec<u8>, Vec<u8>) {
    if joliet {
        let units: Vec<u16> = ident
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        let end = units
            .iter()
            .rposition(|&u| u == u16::from(b';'))
            .unwrap_or(units.len());
        let s = &units[..end];
        let be = |v: &[u16]| -> Vec<u8> { v.iter().flat_map(|u| u.to_be_bytes()).collect() };
        match s.iter().rposition(|&u| u == u16::from(b'.')) {
            Some(i) => (be(&s[..i]), be(&s[i + 1..])),
            None => (be(s), Vec::new()),
        }
    } else {
        let end = ident
            .iter()
            .rposition(|&b| b == b';')
            .unwrap_or(ident.len());
        let s = &ident[..end];
        match s.iter().rposition(|&b| b == b'.') {
            Some(i) => (s[..i].to_vec(), s[i + 1..].to_vec()),
            None => (s.to_vec(), Vec::new()),
        }
    }
}

enum Kid {
    Dir,
    File(Option<usize>),
    Other,
}

impl IsoTree {
    /// Build the hierarchy of the nodes marked `iso`.
    pub(crate) fn build(
        fl: &mut Flat,
        joliet: bool,
        rr: bool,
        level: u8,
        warnings: &mut Vec<String>,
    ) -> Result<IsoTree, MasterError> {
        let relocate = rr && !joliet && fl.max_dir_level() > 8;
        let mut t = IsoTree {
            joliet,
            rr: rr && !joliet,
            dirs: vec![IsoDir {
                node: Some(0),
                parent: 0,
                orig_parent: None,
                ident: vec![0],
                level: 1,
                children: Vec::new(),
                number: 1,
            }],
            order: Vec::new(),
            renamed: 0,
            omitted: 0,
            relocated: 0,
        };
        let moved = relocate.then(|| {
            t.dirs.push(IsoDir {
                node: None,
                parent: 0,
                orig_parent: None,
                ident: b"RR_MOVED".to_vec(),
                level: 2,
                children: Vec::new(),
                number: 0,
            });
            1usize
        });
        let mut moved_namer = IsoNamer::new(level);
        let mut deep_warned = false;
        let mut stack = vec![0usize];
        while let Some(di) = stack.pop() {
            let node = t.dirs[di].node.expect("only tree directories are queued");
            let lvl = t.dirs[di].level;
            let mut iso_namer = IsoNamer::new(level);
            let mut jol_namer = JolietNamer::new();
            let mut kids = Vec::new();
            let mut subdirs = Vec::new();
            if di == 0 {
                if let Some(m) = moved {
                    iso_namer.reserve("RR_MOVED");
                    kids.push(IsoChild::new(b"RR_MOVED".to_vec(), Target::Dir(m), false));
                }
            }
            let children = fl.nodes[node].children.clone();
            for c in children {
                if !fl.nodes[c].iso {
                    continue;
                }
                let name = fl.nodes[c].name.clone();
                let kid = match &fl.nodes[c].kind {
                    FKind::Dir => Kid::Dir,
                    FKind::File { data, .. } => Kid::File(*data),
                    FKind::Symlink(_) | FKind::Special(_) => Kid::Other,
                };
                match kid {
                    Kid::Dir if relocate && lvl + 1 > 8 => {
                        let m = moved.expect("relocation is on");
                        let (id_m, _) = moved_namer.dir(&name);
                        let nd = t.dirs.len();
                        t.dirs.push(IsoDir {
                            node: Some(c),
                            parent: m,
                            orig_parent: Some(di),
                            ident: id_m.clone(),
                            level: 3,
                            children: Vec::new(),
                            number: 0,
                        });
                        t.dirs[m]
                            .children
                            .push(IsoChild::new(id_m, Target::Dir(nd), false));
                        let (id, ch) = iso_namer.dir(&name);
                        t.renamed += u64::from(ch);
                        t.relocated += 1;
                        kids.push(IsoChild::new(id, Target::Moved { node: c, dir: nd }, false));
                        subdirs.push(nd);
                    }
                    Kid::Dir => {
                        if lvl + 1 > 8 && !deep_warned && !joliet {
                            warnings.push(format!(
                                "{}: ISO 9660 allows 8 directory levels (ECMA-119 6.8.2.1); \
                                 deeper directories are recorded as they are (enable Rock Ridge \
                                 to relocate them)",
                                fl.path(c)
                            ));
                            deep_warned = true;
                        }
                        let (id, ch) = if joliet {
                            jol_namer.name(&name, false)
                        } else {
                            iso_namer.dir(&name)
                        };
                        t.renamed += u64::from(ch);
                        let nd = t.dirs.len();
                        t.dirs.push(IsoDir {
                            node: Some(c),
                            parent: di,
                            orig_parent: None,
                            ident: id.clone(),
                            level: lvl + 1,
                            children: Vec::new(),
                            number: 0,
                        });
                        kids.push(IsoChild::new(id, Target::Dir(nd), joliet));
                        subdirs.push(nd);
                    }
                    Kid::File(data) => {
                        let (id, ch) = if joliet {
                            jol_namer.name(&name, true)
                        } else {
                            iso_namer.file(&name)
                        };
                        t.renamed += u64::from(ch);
                        kids.push(IsoChild::new(id, Target::File(c), joliet));
                        if let Some(d) = data {
                            fl.data[d].used = true;
                        }
                    }
                    Kid::Other if t.rr => {
                        let (id, ch) = iso_namer.file(&name);
                        t.renamed += u64::from(ch);
                        kids.push(IsoChild::new(id, Target::Other(c), false));
                    }
                    Kid::Other => t.omitted += 1,
                }
            }
            kids.sort_by(|a, b| a.key.cmp(&b.key));
            t.dirs[di].children = kids;
            stack.extend(subdirs.into_iter().rev());
        }
        if let Some(m) = moved {
            t.dirs[m].children.sort_by(|a, b| a.key.cmp(&b.key));
        }
        if t.dirs.len() > usize::from(u16::MAX) {
            return Err(MasterError::TooLarge(format!(
                "{} directories; an ISO 9660 path table numbers at most 65535",
                t.dirs.len()
            )));
        }
        // Path table order (ECMA-119 6.9.1): breadth first, children in record
        // order, which is level, then parent number, then identifier.
        let mut order = vec![0usize];
        let mut i = 0;
        while i < order.len() {
            for c in &t.dirs[order[i]].children {
                if let Target::Dir(x) = c.target {
                    order.push(x);
                }
            }
            i += 1;
        }
        for (k, &d) in order.iter().enumerate() {
            t.dirs[d].number = (k + 1) as u16;
        }
        t.order = order;
        Ok(t)
    }

    fn dir_time(&self, fl: &Flat, d: usize, vt: Time) -> Time {
        self.dirs[d].node.map_or(vt, |n| fl.time(n))
    }

    fn subdir_count(&self, d: usize) -> u32 {
        self.dirs[d]
            .children
            .iter()
            .filter(|c| matches!(c.target, Target::Dir(_) | Target::Moved { .. }))
            .count() as u32
    }

    /// `PX` of a directory of this hierarchy.
    fn dir_px(&self, fl: &Flat, d: usize) -> Vec<u8> {
        let nlink = 2 + self.subdir_count(d);
        match self.dirs[d].node {
            Some(n) => {
                let node = &fl.nodes[n];
                rrip::px(
                    posix_mode(node),
                    nlink,
                    node.meta.uid,
                    node.meta.gid,
                    node.serial,
                )
            }
            None => rrip::px(
                0o040755,
                nlink,
                0,
                0,
                u32::try_from(fl.nodes.len() + 1).unwrap_or(u32::MAX),
            ),
        }
    }

    fn dir_name(&self, fl: &Flat, d: usize) -> String {
        self.dirs[d]
            .node
            .map_or_else(|| "rr_moved".to_string(), |n| fl.nodes[n].name.clone())
    }

    /// Rock Ridge entries of a non-directory node: PX, TF, NM, then SL or PN.
    fn node_su(fl: &Flat, n: usize) -> Vec<Vec<u8>> {
        let node = &fl.nodes[n];
        let mut e = vec![
            rrip::px(
                posix_mode(node),
                node.nlink,
                node.meta.uid,
                node.meta.gid,
                node.serial,
            ),
            rrip::tf(node.meta.mtime),
        ];
        e.extend(rrip::nm(&node.name));
        match &node.kind {
            FKind::Symlink(t) => e.extend(rrip::sl(t)),
            FKind::Special(SpecialKind::Char { major, minor })
            | FKind::Special(SpecialKind::Block { major, minor }) => {
                e.push(rrip::pn(*major, *minor));
            }
            _ => {}
        }
        e
    }

    fn su(&self, entries: Vec<Vec<u8>>, ident_len: usize, pool: &mut CePool) -> Vec<u8> {
        if !self.rr {
            return Vec::new();
        }
        let pad = usize::from(ident_len.is_multiple_of(2));
        rrip::fit(entries, 255 - 33 - ident_len - pad, pool)
    }

    /// The record of the root directory for a volume descriptor (no System Use).
    pub(crate) fn root_record(&self, fl: &Flat, locs: &[(u64, u64)], vt: Time) -> Vec<u8> {
        record(
            &[0],
            locs[0].0,
            locs[0].1,
            self.dir_time(fl, 0, vt),
            FLAG_DIR,
            &[],
        )
    }

    /// Every directory's extent, in directory index order. `locs` gives each
    /// directory's first sector and size; data sectors come from `fl`. The
    /// lengths do not depend on the locations, so a first pass with zero
    /// locations measures the directories.
    pub(crate) fn serialize(
        &self,
        fl: &Flat,
        locs: &[(u64, u64)],
        vt: Time,
        pool: &mut CePool,
    ) -> Vec<Vec<u8>> {
        let mut out = Vec::with_capacity(self.dirs.len());
        for d in 0..self.dirs.len() {
            let dir = &self.dirs[d];
            let mut recs: Vec<Vec<u8>> = Vec::new();
            let (sec, size) = locs[d];
            let t = self.dir_time(fl, d, vt);
            // `.`
            let mut e = Vec::new();
            if d == 0 {
                e.push(rrip::sp());
            }
            e.push(self.dir_px(fl, d));
            e.push(rrip::tf(t));
            if d == 0 {
                e.push(rrip::er());
            }
            let su = self.su(e, 1, pool);
            recs.push(record(&[0], sec, size, t, FLAG_DIR, &su));
            // `..`
            let p = dir.parent;
            let logical = dir.orig_parent.unwrap_or(p);
            let pt = self.dir_time(fl, logical, vt);
            let mut e = vec![self.dir_px(fl, logical), rrip::tf(pt)];
            if let Some(o) = dir.orig_parent {
                e.push(rrip::pl(u32_of(locs[o].0)));
            }
            let su = self.su(e, 1, pool);
            recs.push(record(&[1], locs[p].0, locs[p].1, pt, FLAG_DIR, &su));
            for c in &dir.children {
                match c.target {
                    Target::Dir(x) => {
                        let xt = self.dir_time(fl, x, vt);
                        let mut e = vec![self.dir_px(fl, x), rrip::tf(xt)];
                        e.extend(rrip::nm(&self.dir_name(fl, x)));
                        if self.dirs[x].orig_parent.is_some() {
                            e.push(rrip::re());
                        }
                        let su = self.su(e, c.ident.len(), pool);
                        let flags = if self.dirs[x].node.is_none() {
                            FLAG_DIR | FLAG_HIDDEN
                        } else {
                            FLAG_DIR
                        };
                        recs.push(record(&c.ident, locs[x].0, locs[x].1, xt, flags, &su));
                    }
                    Target::File(n) => {
                        let (size, sector) = match fl.nodes[n].kind {
                            FKind::File {
                                data: Some(dd),
                                size,
                            } => (size, fl.data[dd].sector),
                            _ => (0, 0),
                        };
                        let su = self.su(Self::node_su(fl, n), c.ident.len(), pool);
                        let ft = fl.time(n);
                        if size == 0 {
                            recs.push(record(&c.ident, 0, 0, ft, 0, &su));
                        }
                        // Up to 4 GiB - 1 one record holds the file at every
                        // level; beyond that (level 3 only) sections of
                        // 4 GiB - 2 KiB keep each next section sector aligned
                        // (ECMA-119 6.5.1, 9.1.6).
                        let step = if size <= MAX_SINGLE {
                            size
                        } else {
                            MAX_SECTION
                        };
                        let mut off = 0u64;
                        while off < size {
                            let len = step.min(size - off);
                            let flags = if off + len < size { FLAG_MULTI } else { 0 };
                            recs.push(record(&c.ident, sector + off / SECTOR, len, ft, flags, &su));
                            off += len;
                        }
                    }
                    Target::Moved { node, dir: x } => {
                        let nd = &fl.nodes[node];
                        let mut e = vec![self.dir_px(fl, x), rrip::tf(nd.meta.mtime)];
                        e.extend(rrip::nm(&nd.name));
                        e.push(rrip::cl(u32_of(locs[x].0)));
                        let su = self.su(e, c.ident.len(), pool);
                        recs.push(record(&c.ident, 0, 0, nd.meta.mtime, 0, &su));
                    }
                    Target::Other(n) => {
                        let su = self.su(Self::node_su(fl, n), c.ident.len(), pool);
                        recs.push(record(&c.ident, 0, 0, fl.time(n), 0, &su));
                    }
                }
            }
            // ECMA-119 6.8.1.1: no record crosses a sector boundary.
            let s = SECTOR as usize;
            let mut bytes: Vec<u8> = Vec::new();
            for r in recs {
                let room = s - bytes.len() % s;
                if r.len() > room {
                    bytes.resize(bytes.len() + room, 0);
                }
                bytes.extend_from_slice(&r);
            }
            bytes.resize(sectors(bytes.len() as u64) as usize * s, 0);
            out.push(bytes);
        }
        out
    }

    /// A path table (ECMA-119 9.4), little-endian (L) or big-endian (M).
    pub(crate) fn path_table(&self, locs: &[(u64, u64)], msb: bool) -> Vec<u8> {
        let mut v = Vec::new();
        for &d in &self.order {
            let dir = &self.dirs[d];
            let parent = self.dirs[dir.parent].number;
            let id = &dir.ident;
            v.push(id.len() as u8);
            v.push(0);
            let loc = u32_of(locs[d].0);
            if msb {
                v.extend_from_slice(&loc.to_be_bytes());
                v.extend_from_slice(&parent.to_be_bytes());
            } else {
                v.extend_from_slice(&loc.to_le_bytes());
                v.extend_from_slice(&parent.to_le_bytes());
            }
            v.extend_from_slice(id);
            if id.len() % 2 == 1 {
                v.push(0);
            }
        }
        v
    }
}

/// One directory record (ECMA-119 9.1). `su` must keep the record within 255
/// bytes (see [`rrip::fit`]).
fn record(ident: &[u8], sector: u64, len: u64, t: Time, flags: u8, su: &[u8]) -> Vec<u8> {
    let pad = usize::from(ident.len().is_multiple_of(2));
    let n = 33 + ident.len() + pad + su.len();
    debug_assert!(n <= 255);
    let mut r = vec![0u8; n];
    r[0] = n as u8;
    put(&mut r, 2, &both32(u32_of(sector)));
    put(&mut r, 10, &both32(u32_of(len)));
    put(&mut r, 18, &t.iso7());
    r[25] = flags;
    put(&mut r, 28, &both16(1));
    r[32] = ident.len() as u8;
    put(&mut r, 33, ident);
    put(&mut r, 33 + ident.len() + pad, su);
    r
}

/// What goes into a primary or Joliet volume descriptor.
pub(crate) struct Vd<'a> {
    pub joliet: bool,
    pub ids: &'a VolumeIds,
    pub volume_sectors: u64,
    pub path_table_size: u64,
    pub l_table: u64,
    pub m_table: u64,
    pub root: Vec<u8>,
    pub time: Time,
}

fn text(b: &mut [u8], off: usize, len: usize, s: &str, joliet: bool) {
    if joliet {
        let units: Vec<u16> = s.encode_utf16().take(len / 2).collect();
        for k in 0..len / 2 {
            let u = units.get(k).copied().unwrap_or(0x0020);
            put(b, off + 2 * k, &u.to_be_bytes());
        }
    } else {
        for k in 0..len {
            b[off + k] = s.as_bytes().get(k).copied().unwrap_or(b' ');
        }
    }
}

/// Primary (type 1) or Joliet supplementary (type 2) volume descriptor.
pub(crate) fn volume_descriptor(v: &Vd) -> Vec<u8> {
    let mut b = vec![0u8; SECTOR as usize];
    b[0] = if v.joliet { 2 } else { 1 };
    put(&mut b, 1, b"CD001");
    b[6] = 1;
    let j = v.joliet;
    let (sys, vol, set, publ, prep, app) = if j {
        (
            v.ids.system.clone(),
            v.ids.volume.clone(),
            v.ids.volume_set.clone(),
            v.ids.publisher.clone(),
            v.ids.preparer.clone(),
            v.ids.application.clone(),
        )
    } else {
        (
            a_chars(&v.ids.system),
            d_chars(&v.ids.volume),
            d_chars(&v.ids.volume_set),
            a_chars(&v.ids.publisher),
            a_chars(&v.ids.preparer),
            a_chars(&v.ids.application),
        )
    };
    text(&mut b, 8, 32, &sys, j);
    text(&mut b, 40, 32, &vol, j);
    put(&mut b, 80, &both32(u32_of(v.volume_sectors)));
    if j {
        put(&mut b, 88, b"%/E");
    }
    put(&mut b, 120, &both16(1));
    put(&mut b, 124, &both16(1));
    put(&mut b, 128, &both16(SECTOR as u16));
    put(&mut b, 132, &both32(u32_of(v.path_table_size)));
    put32(&mut b, 140, u32_of(v.l_table));
    put(&mut b, 148, &u32_of(v.m_table).to_be_bytes());
    put(&mut b, 156, &v.root);
    text(&mut b, 190, 128, &set, j);
    text(&mut b, 318, 128, &publ, j);
    text(&mut b, 446, 128, &prep, j);
    text(&mut b, 574, 128, &app, j);
    text(&mut b, 702, 37, "", j);
    text(&mut b, 739, 37, "", j);
    text(&mut b, 776, 37, "", j);
    let unset = *b"0000000000000000\0";
    put(&mut b, 813, &v.time.iso17());
    put(&mut b, 830, &v.time.iso17());
    put(&mut b, 847, &unset);
    put(&mut b, 864, &unset);
    b[881] = 1;
    b
}

/// Volume descriptor set terminator (ECMA-119 8.3).
pub(crate) fn terminator() -> Vec<u8> {
    let mut b = vec![0u8; SECTOR as usize];
    b[0] = 255;
    put(&mut b, 1, b"CD001");
    b[6] = 1;
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_records() {
        assert_eq!(sort_key(b"A.B;1", false), (b"A".to_vec(), b"B".to_vec()));
        assert!(sort_key(b"AB.;1", false) > sort_key(b"A.Z;1", false));
        let j: Vec<u8> = "x.y;1".encode_utf16().flat_map(u16::to_be_bytes).collect();
        assert_eq!(sort_key(&j, true), (vec![0, b'x'], vec![0, b'y']));
        let r = record(b"AB", 20, 4096, Time::from_unix(0), FLAG_DIR, &[]);
        assert_eq!(r.len(), 36);
        assert_eq!(r[0], 36);
        assert_eq!(&r[2..10], &both32(20));
        assert_eq!(r[32], 2);
    }
}
