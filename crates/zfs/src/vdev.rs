// SPDX-License-Identifier: GPL-3.0-or-later
//! Pool members and the vdev tree: reading a DVA from a disk, a mirror or a
//! RAID-Z group, with reconstruction from parity when members are missing
//! or return bad data.
//!
//! Provenance: vdev configuration names (`type`, `id`, `guid`, `nparity`,
//! `ashift`, `children`, `path`) from the "ZFS On-Disk Specification"
//! (2006) section 1.3.3 and `zdb -l` of our own pools. RAID-Z: the layout
//! public write-ups describe (Jeff Bonwick's "RAID-Z" and Adam Leventhal's
//! triple-parity articles, the OpenZFS documentation on RAID-Z and
//! `zpoolconcepts(7)`): a block's sectors are spread over the children
//! starting at child (offset in sectors mod width), parity columns first,
//! then the data columns in order; P is the XOR of the data columns, Q and
//! R are Reed-Solomon syndromes in GF(2^8) (polynomial 0x11d) with
//! generators 2 and 4. The exact column arithmetic (row count, which
//! columns are one sector longer, the single-parity column swap at odd
//! megabytes) was verified against pools created with `zpool create raidz1/2/3`
//! by checking every reconstructed block's checksum, and by removing members.
//!
//! Members are only read. A member's unrescued bytes (from a ddrescue
//! mapfile) read as errors, never as zeros.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use drivesalvage_discfs::BadRanges;
use serde::Serialize;

use crate::blkptr::LABEL_START;
use crate::nvlist::NvList;

/// Byte-addressed read-only access to one pool member.
pub trait Source {
    /// Size in bytes.
    fn len(&self) -> u64;
    /// Whether the member is empty.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Read exactly `buf.len()` bytes at `off`. Unrescued or unreadable
    /// bytes are an error.
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<(), String>;
}

/// A member image file or block device, opened read-only, with the ranges
/// a mapfile marks as not rescued.
pub struct FileSource {
    f: File,
    len: u64,
    bad: BadRanges,
}

impl FileSource {
    /// Open `path` read-only.
    pub fn open(path: &Path, bad: BadRanges) -> Result<FileSource, String> {
        let mut f = File::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
        let len = f
            .seek(SeekFrom::End(0))
            .map_err(|e| format!("cannot size {}: {e}", path.display()))?;
        Ok(FileSource { f, len, bad })
    }
}

impl FileSource {
    /// Open `path` read-only, every byte assumed readable.
    pub fn open_plain(path: &Path) -> Result<FileSource, String> {
        FileSource::open(path, BadRanges::new())
    }
}

impl Source for FileSource {
    fn len(&self) -> u64 {
        self.len
    }
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<(), String> {
        let end = off
            .checked_add(buf.len() as u64)
            .filter(|&e| e <= self.len)
            .ok_or_else(|| format!("read past the end of the member at {off:#x}"))?;
        if self.bad.overlaps(off, end) {
            return Err(format!("unrescued bytes in {off:#x}..{end:#x}"));
        }
        self.f
            .seek(SeekFrom::Start(off))
            .and_then(|_| self.f.read_exact(buf))
            .map_err(|e| format!("read error at {off:#x}: {e}"))
    }
}

/// A window of another source: a partition of a whole-disk image.
pub struct Slice {
    inner: Box<dyn Source>,
    off: u64,
    len: u64,
}

impl Slice {
    /// Bytes `off..off + len` of `inner` (cut to its end).
    pub fn new(inner: Box<dyn Source>, off: u64, len: u64) -> Slice {
        let len = len.min(inner.len().saturating_sub(off));
        Slice { inner, off, len }
    }
}

impl Source for Slice {
    fn len(&self) -> u64 {
        self.len
    }
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<(), String> {
        if off.saturating_add(buf.len() as u64) > self.len {
            return Err(format!("read past the end of the partition at {off:#x}"));
        }
        self.inner.read_at(self.off + off, buf)
    }
}

/// A member held in memory (tests).
pub struct MemSource {
    /// The bytes.
    pub data: Vec<u8>,
    /// Bytes that read as errors.
    pub bad: BadRanges,
}

impl MemSource {
    /// A member with no bad bytes.
    pub fn new(data: Vec<u8>) -> Self {
        MemSource {
            data,
            bad: BadRanges::new(),
        }
    }
}

impl Source for MemSource {
    fn len(&self) -> u64 {
        self.data.len() as u64
    }
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<(), String> {
        let end = off.saturating_add(buf.len() as u64);
        if self.bad.overlaps(off, end) {
            return Err(format!("unrescued bytes in {off:#x}..{end:#x}"));
        }
        let s = self
            .data
            .get(off as usize..end as usize)
            .ok_or_else(|| format!("read past the end of the member at {off:#x}"))?;
        buf.copy_from_slice(s);
        Ok(())
    }
}

/// What a vdev is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum Kind {
    /// A disk or file: data at its offset + 4 MiB. `member` is the index of
    /// the member that holds it, when it was given.
    Leaf {
        /// Index into the pool's members.
        member: Option<usize>,
    },
    /// Copies on every child (also `replacing` and `spare`).
    Mirror,
    /// RAID-Z with `nparity` parity columns.
    Raidz {
        /// 1, 2 or 3.
        nparity: u8,
    },
    /// A type this reader cannot map (dRAID, indirect after device removal,
    /// hole, ...).
    Unsupported {
        /// The recorded type.
        name: String,
    },
}

/// A vdev and its children.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Vdev {
    /// The kind.
    #[serde(flatten)]
    pub kind: Kind,
    /// Recorded type name (`disk`, `file`, `mirror`, `raidz`, ...).
    pub type_name: String,
    /// Index among its siblings.
    pub id: u64,
    /// GUID.
    pub guid: u64,
    /// Sector shift (top-level vdevs).
    pub ashift: u8,
    /// Allocatable size (top-level vdevs).
    pub asize: u64,
    /// Path when the label was written (leaves).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Children.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<Vdev>,
}

impl Vdev {
    /// From a `vdev_tree` nvlist. Leaves are not yet matched to members.
    pub fn from_nvlist(l: &NvList, depth: u32) -> Vdev {
        let t = l.str("type").unwrap_or("unknown").to_string();
        let children: Vec<Vdev> = if depth < 8 {
            l.lists("children")
                .iter()
                .map(|c| Vdev::from_nvlist(c, depth + 1))
                .collect()
        } else {
            Vec::new()
        };
        let kind = match t.as_str() {
            "disk" | "file" => Kind::Leaf { member: None },
            "mirror" | "replacing" | "spare" => Kind::Mirror,
            "raidz" => Kind::Raidz {
                nparity: l.u64("nparity").unwrap_or(1).clamp(1, 3) as u8,
            },
            _ => Kind::Unsupported { name: t.clone() },
        };
        Vdev {
            kind,
            type_name: t,
            id: l.u64("id").unwrap_or(0),
            guid: l.u64("guid").unwrap_or(0),
            ashift: l.u64("ashift").unwrap_or(9).clamp(9, 17) as u8,
            asize: l.u64("asize").unwrap_or(0),
            path: l.str("path").map(str::to_string),
            children,
        }
    }

    /// Attach member `idx` to the leaf with `guid`. Returns whether found.
    pub fn attach(&mut self, guid: u64, idx: usize) -> bool {
        if let Kind::Leaf { member } = &mut self.kind {
            if self.guid == guid {
                *member = Some(idx);
                return true;
            }
            return false;
        }
        self.children.iter_mut().any(|c| c.attach(guid, idx))
    }

    /// Every leaf, depth first.
    pub fn leaves(&self) -> Vec<&Vdev> {
        let mut v = Vec::new();
        self.collect_leaves(&mut v);
        v
    }
    fn collect_leaves<'a>(&'a self, v: &mut Vec<&'a Vdev>) {
        if matches!(self.kind, Kind::Leaf { .. }) {
            v.push(self);
        }
        for c in &self.children {
            c.collect_leaves(v);
        }
    }

    /// Shape only, e.g. `raidz2 (6 children)`.
    pub fn shape(&self) -> String {
        let s = match &self.kind {
            Kind::Raidz { nparity } => format!("raidz{nparity}"),
            _ => self.type_name.clone(),
        };
        if self.children.is_empty() {
            s
        } else {
            format!("{s} ({} children)", self.children.len())
        }
    }

    /// Short description, e.g. `raidz2 (6 children, 1 missing)`.
    pub fn describe(&self) -> String {
        let leaves = self.leaves();
        let missing = leaves
            .iter()
            .filter(|l| matches!(l.kind, Kind::Leaf { member: None }))
            .count();
        let mut s = match &self.kind {
            Kind::Raidz { nparity } => format!("raidz{nparity}"),
            _ => self.type_name.clone(),
        };
        if !self.children.is_empty() {
            s += &format!(" ({} children", self.children.len());
            if missing > 0 {
                s += &format!(", {missing} missing");
            }
            s += ")";
        } else if missing > 0 {
            s += " (missing)";
        }
        s
    }
}

/// Counters of what reading took.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ReadStats {
    /// Blocks read and verified.
    pub blocks: u64,
    /// Blocks whose checksum could not be verified (checksum off, Skein,
    /// Edon-R, encrypted).
    pub unverified: u64,
    /// Copies or columns that failed (read error or bad checksum) and were
    /// worked around.
    pub repaired: u64,
    /// Blocks rebuilt from RAID-Z parity.
    pub parity_rebuilds: u64,
    /// Blocks that could not be read correctly at all.
    pub failed: u64,
    /// RAID-Z blocks that read only with the other single-parity column
    /// order (see [`raidz_map`]).
    pub layout_fallbacks: u64,
}

/// Everything needed to read physical blocks.
pub struct Devices {
    /// The members, by index.
    pub members: Vec<Option<Box<dyn Source>>>,
    /// Counters.
    pub stats: ReadStats,
}

/// The verdict on a candidate buffer: does the block checksum match.
pub type Verify<'a> = &'a dyn Fn(&[u8]) -> bool;

impl Devices {
    fn leaf_read(&mut self, member: Option<usize>, off: u64, size: u64) -> Result<Vec<u8>, String> {
        let m = member.ok_or("member missing")?;
        let src = self
            .members
            .get_mut(m)
            .and_then(Option::as_mut)
            .ok_or("member missing")?;
        let size = usize::try_from(size).map_err(|_| "size too large")?;
        if size > 64 << 20 {
            return Err(format!("implausible read size {size}"));
        }
        let mut buf = vec![0u8; size];
        src.read_at(off.saturating_add(LABEL_START), &mut buf)?;
        Ok(buf)
    }

    /// Read `size` bytes at `off` of vdev `v`, returning the first candidate
    /// `verify` accepts. When none is accepted, the error says why.
    pub fn read(
        &mut self,
        v: &Vdev,
        off: u64,
        size: u64,
        verify: Verify,
    ) -> Result<Vec<u8>, String> {
        match &v.kind {
            Kind::Leaf { member } => {
                let b = self.leaf_read(*member, off, size)?;
                if verify(&b) {
                    Ok(b)
                } else {
                    Err("checksum mismatch".into())
                }
            }
            Kind::Mirror => {
                let mut errs = Vec::new();
                for (i, c) in v.children.iter().enumerate() {
                    match self.read(c, off, size, verify) {
                        Ok(b) => {
                            self.stats.repaired += errs.len() as u64;
                            return Ok(b);
                        }
                        Err(e) => errs.push(format!("child {i}: {e}")),
                    }
                }
                Err(errs.join("; "))
            }
            Kind::Raidz { nparity } => self.read_raidz(v, *nparity as usize, off, size, verify),
            Kind::Unsupported { name } => Err(format!("vdev type '{name}' is not supported")),
        }
    }

    fn read_raidz(
        &mut self,
        v: &Vdev,
        np: usize,
        off: u64,
        size: u64,
        verify: Verify,
    ) -> Result<Vec<u8>, String> {
        let n = v.children.len();
        if n <= np {
            return Err("RAID-Z group with too few children".into());
        }
        let mut tried_maps = Vec::new();
        let primary = raidz_map(off, size, n, np, v.ashift, true);
        let alt = raidz_map(off, size, n, np, v.ashift, false);
        tried_maps.push(primary);
        if alt != tried_maps[0] {
            tried_maps.push(alt);
        }
        let mut first = None;
        for (i, map) in tried_maps.iter().enumerate() {
            match self.read_raidz_map(v, np, map, size, verify) {
                Ok(b) => {
                    if i > 0 {
                        self.stats.layout_fallbacks += 1;
                    }
                    return Ok(b);
                }
                Err(e) => {
                    first.get_or_insert(e);
                }
            }
        }
        Err(first.unwrap_or_default())
    }

    fn read_raidz_map(
        &mut self,
        v: &Vdev,
        np: usize,
        map: &[Col],
        size: u64,
        verify: Verify,
    ) -> Result<Vec<u8>, String> {
        let mut cols: Vec<Option<Vec<u8>>> = Vec::with_capacity(map.len());
        let mut errs = Vec::new();
        for c in map {
            if c.size == 0 {
                cols.push(Some(Vec::new()));
                continue;
            }
            match self.read(&v.children[c.child], c.offset, c.size, &|_| true) {
                Ok(b) => cols.push(Some(b)),
                Err(e) => {
                    errs.push(format!("child {}: {e}", c.child));
                    cols.push(None);
                }
            }
        }
        let np = np.min(map.len());
        let ndata = map.len() - np;
        let missing: Vec<usize> = (0..ndata).filter(|&d| cols[np + d].is_none()).collect();
        let assemble = |cols: &[Option<Vec<u8>>]| -> Vec<u8> {
            let mut out = Vec::with_capacity(size as usize);
            for b in cols[np..].iter().flatten() {
                out.extend_from_slice(b);
            }
            out.truncate(size as usize);
            out
        };
        if missing.is_empty() {
            let b = assemble(&cols);
            if b.len() as u64 == size && verify(&b) {
                return Ok(b);
            }
        }
        let avail: Vec<usize> = (0..np).filter(|&p| cols[p].is_some()).collect();
        if missing.len() > avail.len() {
            return Err(format!(
                "{} data columns unreadable, {} parity columns available ({})",
                missing.len(),
                avail.len(),
                errs.join("; ")
            ));
        }
        // Try the missing columns alone, then also each combination of
        // present data columns as silently bad, up to the parity at hand.
        let spare = avail.len() - missing.len();
        let present: Vec<usize> = (0..ndata).filter(|d| !missing.contains(d)).collect();
        for extra in 0..=spare.min(3) {
            for combo in combinations(&present, extra) {
                let mut bad = missing.clone();
                bad.extend_from_slice(&combo);
                if bad.is_empty() {
                    continue;
                }
                let mut c2 = cols.clone();
                if rebuild(&mut c2, map, np, &bad, &avail).is_err() {
                    continue;
                }
                let b = assemble(&c2);
                if b.len() as u64 == size && verify(&b) {
                    self.stats.parity_rebuilds += 1;
                    self.stats.repaired += bad.len() as u64;
                    return Ok(b);
                }
            }
        }
        if errs.is_empty() {
            Err("checksum mismatch (parity could not repair it)".into())
        } else {
            Err(format!(
                "checksum mismatch after parity rebuild ({})",
                errs.join("; ")
            ))
        }
    }
}

fn combinations(items: &[usize], k: usize) -> Vec<Vec<usize>> {
    if k == 0 {
        return vec![Vec::new()];
    }
    let mut out = Vec::new();
    for (i, &x) in items.iter().enumerate() {
        for mut rest in combinations(&items[i + 1..], k - 1) {
            rest.insert(0, x);
            out.push(rest);
            if out.len() > 4096 {
                return out;
            }
        }
    }
    out
}

/// One column of a RAID-Z block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Col {
    /// Child index.
    pub child: usize,
    /// Byte offset on the child (before the 4 MiB label area).
    pub offset: u64,
    /// Bytes.
    pub size: u64,
}

/// The columns of a block of `psize` bytes at `offset` of a RAID-Z group of
/// `n` children with `np` parity columns: parity columns first. `swap`
/// applies the single-parity rule that swaps the first two columns of
/// blocks at an odd megabyte.
pub fn raidz_map(offset: u64, psize: u64, n: usize, np: usize, ashift: u8, swap: bool) -> Vec<Col> {
    let unit = 1u64 << ashift;
    let b = offset >> ashift;
    let s = psize.div_ceil(unit);
    let n64 = n as u64;
    let ndata = n64 - np as u64;
    let f = b % n64;
    let o = (b / n64) << ashift;
    let q = s / ndata;
    let r = s - q * ndata;
    let bc = if r == 0 { 0 } else { r + np as u64 };
    let acols = if q == 0 { bc } else { n64 };
    let mut cols = Vec::with_capacity(acols as usize);
    for c in 0..acols {
        let mut col = f + c;
        let mut coff = o;
        if col >= n64 {
            col -= n64;
            coff += unit;
        }
        let size = if c < bc { (q + 1) * unit } else { q * unit };
        cols.push(Col {
            child: col as usize,
            offset: coff,
            size,
        });
    }
    if swap && np == 1 && cols.len() >= 2 && offset & (1 << 20) != 0 {
        let (a, b) = (cols[0], cols[1]);
        cols[0].child = b.child;
        cols[0].offset = b.offset;
        cols[1].child = a.child;
        cols[1].offset = a.offset;
    }
    cols
}

// GF(2^8), polynomial x^8 + x^4 + x^3 + x^2 + 1 (0x11d).
struct Gf {
    exp: [u8; 512],
    log: [u8; 256],
}

const fn gf_tables() -> Gf {
    let mut exp = [0u8; 512];
    let mut log = [0u8; 256];
    let mut x: u16 = 1;
    let mut i = 0;
    while i < 255 {
        exp[i] = x as u8;
        exp[i + 255] = x as u8;
        log[x as usize] = i as u8;
        x <<= 1;
        if x & 0x100 != 0 {
            x ^= 0x11d;
        }
        i += 1;
    }
    exp[510] = exp[0];
    exp[511] = exp[1];
    Gf { exp, log }
}

static GF: Gf = gf_tables();

fn gmul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        return 0;
    }
    GF.exp[GF.log[a as usize] as usize + GF.log[b as usize] as usize]
}

fn ginv(a: u8) -> u8 {
    if a == 0 {
        return 0;
    }
    GF.exp[255 - GF.log[a as usize] as usize]
}

fn gpow(g: u8, e: usize) -> u8 {
    let mut r = 1u8;
    for _ in 0..e {
        r = gmul(r, g);
    }
    r
}

/// The coefficient of data column `d` (of `ndata`) in parity `p` (0 = P,
/// 1 = Q, 2 = R).
fn coef(p: usize, d: usize, ndata: usize) -> u8 {
    let g = [1u8, 2, 4][p.min(2)];
    gpow(g, ndata - 1 - d)
}

/// Compute parity columns from data columns (tests and fixtures). The
/// parity columns get the size of the first data column.
pub fn parity(data: &[Vec<u8>], np: usize) -> Vec<Vec<u8>> {
    let len = data.first().map_or(0, Vec::len);
    let nd = data.len();
    (0..np)
        .map(|p| {
            let mut out = vec![0u8; len];
            for (d, col) in data.iter().enumerate() {
                let c = coef(p, d, nd);
                for (o, &x) in out.iter_mut().zip(col.iter()) {
                    *o ^= gmul(c, x);
                }
            }
            out
        })
        .collect()
}

/// Rebuild the data columns `bad` (indices among the data columns) of
/// `cols` from the parity columns `avail`.
fn rebuild(
    cols: &mut [Option<Vec<u8>>],
    map: &[Col],
    np: usize,
    bad: &[usize],
    avail: &[usize],
) -> Result<(), String> {
    let ndata = map.len() - np;
    let k = bad.len();
    if k > avail.len() || k == 0 {
        return Err("not enough parity".into());
    }
    // Use the first k available parities.
    let ps: Vec<usize> = avail[..k].to_vec();
    let plen = map[0].size as usize;
    // Matrix M[i][j] = coef(ps[i], bad[j]); invert by Gauss-Jordan.
    let mut m: Vec<Vec<u8>> = ps
        .iter()
        .map(|&p| bad.iter().map(|&d| coef(p, d, ndata)).collect())
        .collect();
    let mut inv: Vec<Vec<u8>> = (0..k)
        .map(|i| (0..k).map(|j| u8::from(i == j)).collect())
        .collect();
    for c in 0..k {
        let piv = (c..k)
            .find(|&r| m[r][c] != 0)
            .ok_or("singular parity matrix")?;
        m.swap(c, piv);
        inv.swap(c, piv);
        let iv = ginv(m[c][c]);
        for j in 0..k {
            m[c][j] = gmul(m[c][j], iv);
            inv[c][j] = gmul(inv[c][j], iv);
        }
        for r in 0..k {
            if r != c && m[r][c] != 0 {
                let f = m[r][c];
                for j in 0..k {
                    m[r][j] ^= gmul(f, m[c][j]);
                    inv[r][j] ^= gmul(f, inv[c][j]);
                }
            }
        }
    }
    // Syndromes: parity minus the known data contributions.
    let mut syn: Vec<Vec<u8>> = Vec::with_capacity(k);
    for &p in &ps {
        let mut s = cols[p].clone().ok_or("parity column missing")?;
        s.resize(plen, 0);
        for d in 0..ndata {
            if bad.contains(&d) {
                continue;
            }
            let c = coef(p, d, ndata);
            if let Some(col) = &cols[np + d] {
                for (o, &x) in s.iter_mut().zip(col.iter()) {
                    *o ^= gmul(c, x);
                }
            }
        }
        syn.push(s);
    }
    for (j, &d) in bad.iter().enumerate() {
        let want = map[np + d].size as usize;
        let mut out = vec![0u8; want];
        for (i, s) in syn.iter().enumerate() {
            let c = inv[j][i];
            for (o, &x) in out.iter_mut().zip(s.iter()) {
                *o ^= gmul(c, x);
            }
        }
        cols[np + d] = Some(out);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_basic_shape() {
        // 5 children, raidz1, ashift 9, 3 sectors at sector 7.
        let m = raidz_map(7 * 512, 3 * 512, 5, 1, 9, true);
        // q = 0, r = 3, bc = 4 columns of 1 sector, starting at child 2.
        assert_eq!(m.len(), 4);
        assert_eq!(m.iter().map(|c| c.child).collect::<Vec<_>>(), [2, 3, 4, 0]);
        assert_eq!(m[3].offset, 2 * 512);
        assert!(m.iter().all(|c| c.size == 512));
        // A full-width block: 8 data sectors on 4+1 -> 2 rows.
        let m = raidz_map(0, 8 * 512, 5, 1, 9, true);
        assert_eq!(m.len(), 5);
        assert!(m.iter().all(|c| c.size == 1024));
    }

    #[test]
    fn rebuild_any_missing_columns() {
        let mut seed = 7u64;
        for np in 1..=3usize {
            let n = np + 4;
            let map = raidz_map(0, 9 * 512, n, np, 9, false);
            let ndata = map.len() - np;
            let data: Vec<Vec<u8>> = (0..ndata)
                .map(|d| {
                    (0..map[np + d].size)
                        .map(|_| {
                            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                            (seed >> 33) as u8
                        })
                        .collect()
                })
                .collect();
            let mut padded = data.clone();
            for c in &mut padded {
                c.resize(map[0].size as usize, 0);
            }
            let par = parity(&padded, np);
            let full: Vec<Option<Vec<u8>>> =
                par.into_iter().chain(data.clone()).map(Some).collect();
            for bad in combinations(&(0..ndata).collect::<Vec<_>>(), np) {
                let mut c = full.clone();
                for &d in &bad {
                    c[np + d] = None;
                }
                let avail: Vec<usize> = (0..np).collect();
                rebuild(&mut c, &map, np, &bad, &avail).unwrap();
                for d in 0..ndata {
                    assert_eq!(c[np + d].as_ref().unwrap(), &data[d], "np {np} bad {bad:?}");
                }
            }
        }
    }

    #[test]
    fn gf_inverse() {
        for a in 1..=255u8 {
            assert_eq!(gmul(a, ginv(a)), 1);
        }
    }
}
