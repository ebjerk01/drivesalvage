// SPDX-License-Identifier: GPL-3.0-or-later
//! RAID geometry: levels, parity rotations, where each chunk of an array lives
//! on its members, and the layout text accepted by `raid assemble --layout`.
//!
//! Striped levels (RAID 0/4/5/6) cut each member's data area into chunks;
//! row `r` of the array is chunk `r` of every member. A row holds `n - p` data
//! chunks (p = 0, 1 or 2 parity chunks). The parity rotations, as the md(4)
//! man page and the common RAID literature name them:
//!
//! - left-asymmetric: parity moves from the last member down, data fills the
//!   other members from the first;
//! - right-asymmetric: parity moves from the first member up, data as above;
//! - left-symmetric (the md default): parity as left-asymmetric, data starts
//!   on the member after the parity and wraps around;
//! - right-symmetric: parity as right-asymmetric, data as left-symmetric;
//! - parity-first / parity-last: parity always on the first / last member.
//!
//! RAID-6 puts Q on the member after P (wrapping); the `-6` variants keep Q on
//! the last member and rotate P over the others. Q weights the data chunks by
//! their position counted from the member after Q ([`Row::q_exponents`]). RAID-10 (md) keeps `near`
//! copies on neighbouring members, `far` copies in later sections of every
//! member shifted by one member each, or `offset` copies in the following rows
//! shifted by one member.
//!
//! The placement of each algorithm was checked against arrays made by mdadm
//! (black box: known data written to the array, the members read back), see
//! the oracle tests.
//!
//! Provenance: the md(4) and mdadm(8) man pages (level, layout and chunk
//! terms; RAID-10 near/far/offset description), the Linux kernel's
//! Documentation/admin-guide/md.rst, and our own observations of mdadm-made
//! arrays. Original code.

use std::fmt;

use serde::Serialize;

/// Where the parity chunk of each row goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Parity {
    /// Parity from the last member down; data in member order.
    LeftAsymmetric,
    /// Parity from the first member up; data in member order.
    RightAsymmetric,
    /// Parity from the last member down; data starts after the parity.
    LeftSymmetric,
    /// Parity from the first member up; data starts after the parity.
    RightSymmetric,
    /// Parity always on the first member(s).
    First,
    /// Parity always on the last member(s).
    Last,
}

impl Parity {
    /// All rotations.
    pub const ALL: [Parity; 6] = [
        Parity::LeftSymmetric,
        Parity::LeftAsymmetric,
        Parity::RightSymmetric,
        Parity::RightAsymmetric,
        Parity::First,
        Parity::Last,
    ];

    /// The md layout number of this rotation (RAID-5 and RAID-6).
    pub fn md_number(self) -> u32 {
        match self {
            Parity::LeftAsymmetric => 0,
            Parity::RightAsymmetric => 1,
            Parity::LeftSymmetric => 2,
            Parity::RightSymmetric => 3,
            Parity::First => 4,
            Parity::Last => 5,
        }
    }

    /// From an md layout number (0-5).
    pub fn from_md(n: u32) -> Option<Parity> {
        Some(match n {
            0 => Parity::LeftAsymmetric,
            1 => Parity::RightAsymmetric,
            2 => Parity::LeftSymmetric,
            3 => Parity::RightSymmetric,
            4 => Parity::First,
            5 => Parity::Last,
            _ => return None,
        })
    }

    /// Name as mdadm spells it.
    pub fn name(self) -> &'static str {
        match self {
            Parity::LeftAsymmetric => "left-asymmetric",
            Parity::RightAsymmetric => "right-asymmetric",
            Parity::LeftSymmetric => "left-symmetric",
            Parity::RightSymmetric => "right-symmetric",
            Parity::First => "parity-first",
            Parity::Last => "parity-last",
        }
    }

    fn parse(s: &str) -> Option<Parity> {
        Some(match s {
            "la" | "left-asymmetric" => Parity::LeftAsymmetric,
            "ra" | "right-asymmetric" => Parity::RightAsymmetric,
            "ls" | "left-symmetric" => Parity::LeftSymmetric,
            "rs" | "right-symmetric" => Parity::RightSymmetric,
            "parity-first" | "first" => Parity::First,
            "parity-last" | "last" => Parity::Last,
            _ => return None,
        })
    }
}

/// RAID-10 copies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub struct R10 {
    /// Copies on neighbouring members.
    pub near: u32,
    /// Copies in later sections (or rows, with `offset`).
    pub far: u32,
    /// The far copies are in the following rows, not in later sections.
    pub offset: bool,
}

impl R10 {
    /// Copies of each chunk.
    pub fn copies(self) -> u32 {
        self.near * self.far
    }

    /// From the md layout word (near in bits 0-7, far in 8-15, offset bit 16).
    pub fn from_md(layout: u32) -> Option<R10> {
        let near = layout & 0xff;
        let far = (layout >> 8) & 0xff;
        let offset = layout & 0x1_0000 != 0;
        if near == 0 || far == 0 || layout >> 17 != 0 {
            return None;
        }
        Some(R10 { near, far, offset })
    }

    /// md-style short name: n2, f2, o2 (or n2f2).
    pub fn name(self) -> String {
        let mut s = String::new();
        if self.near > 1 || self.far == 1 {
            s.push_str(&format!("n{}", self.near));
        }
        if self.far > 1 {
            s.push_str(&format!(
                "{}{}",
                if self.offset { 'o' } else { 'f' },
                self.far
            ));
        }
        s
    }
}

/// A RAID level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(tag = "level", rename_all = "snake_case")]
pub enum Level {
    /// Members concatenated.
    Linear,
    /// Striping without redundancy.
    Raid0,
    /// Mirroring.
    Raid1,
    /// Striping with a fixed parity member (the last).
    Raid4,
    /// Striping with rotating parity.
    Raid5 {
        /// Rotation.
        parity: Parity,
    },
    /// Striping with two parities (P and Q).
    Raid6 {
        /// Rotation of P (and Q after it).
        parity: Parity,
        /// Q always on the last member (md layouts 16-20).
        q_last: bool,
    },
    /// md RAID-10.
    Raid10 {
        /// Copies.
        copies: R10,
    },
}

impl Level {
    /// Parity chunks per row (striped levels).
    pub fn parity_count(self) -> usize {
        match self {
            Level::Raid4 | Level::Raid5 { .. } => 1,
            Level::Raid6 { .. } => 2,
            _ => 0,
        }
    }

    /// Whether the level cuts members into chunks laid out in rows.
    pub fn striped(self) -> bool {
        matches!(
            self,
            Level::Raid0 | Level::Raid4 | Level::Raid5 { .. } | Level::Raid6 { .. }
        )
    }

    /// Whether a chunk size matters.
    pub fn chunked(self) -> bool {
        self.striped() || matches!(self, Level::Raid10 { .. })
    }

    /// Fewest members the level is defined for.
    pub fn min_disks(self) -> usize {
        match self {
            Level::Linear | Level::Raid1 => 1,
            Level::Raid0 => 1,
            Level::Raid4 | Level::Raid5 { .. } => 2,
            Level::Raid6 { .. } => 3,
            Level::Raid10 { copies } => copies.copies() as usize,
        }
    }

    /// Short text: `raid5 left-symmetric`, `raid10 n2`, ...
    pub fn describe(self) -> String {
        match self {
            Level::Linear => "linear".into(),
            Level::Raid0 => "raid0".into(),
            Level::Raid1 => "raid1".into(),
            Level::Raid4 => "raid4".into(),
            Level::Raid5 { parity } => format!("raid5 {}", parity.name()),
            Level::Raid6 { parity, q_last } => {
                format!("raid6 {}{}", parity.name(), if q_last { "-6" } else { "" })
            }
            Level::Raid10 { copies } => format!("raid10 {}", copies.name()),
        }
    }

    /// From the md level and layout fields.
    pub fn from_md(level: i32, layout: u32) -> Result<Level, String> {
        Ok(match level {
            -1 => Level::Linear,
            0 => Level::Raid0,
            1 => Level::Raid1,
            4 => Level::Raid4,
            5 => Level::Raid5 {
                parity: Parity::from_md(layout)
                    .ok_or_else(|| format!("RAID-5 layout {layout} is not supported"))?,
            },
            6 => {
                let (p, q_last) = if (16..=20).contains(&layout) {
                    (Parity::from_md(layout - 16), true)
                } else {
                    (Parity::from_md(layout), false)
                };
                Level::Raid6 {
                    parity: p.ok_or_else(|| {
                        format!(
                            "RAID-6 layout {layout} is not supported (0-5 and 16-20 are; the \
                             DDF rotations 8-10 are not)"
                        )
                    })?,
                    q_last,
                }
            }
            10 => Level::Raid10 {
                copies: R10::from_md(layout)
                    .ok_or_else(|| format!("RAID-10 layout {layout:#x} is not valid"))?,
            },
            -4 => return Err("multipath arrays are not RAID (read any member)".into()),
            -5 => return Err("faulty-personality arrays are test devices".into()),
            l => return Err(format!("RAID level {l} is not supported")),
        })
    }
}

/// Where the chunks of one row are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// Member slot of P, if any.
    pub p: Option<usize>,
    /// Member slot of Q, if any.
    pub q: Option<usize>,
    /// Member slot of each data chunk, in array order.
    pub data: Vec<usize>,
}

impl Row {
    /// The exponent i of the Q coefficient g^i of each data chunk (in array
    /// order). md numbers the data chunks of a row in member order starting
    /// with the member after Q and wrapping around (observed on mdadm-made
    /// arrays: for the symmetric rotations this is the array order, for the
    /// asymmetric ones and the `-6` variants it is not).
    pub fn q_exponents(&self, n: usize) -> Vec<usize> {
        let Some(q) = self.q else {
            return (0..self.data.len()).collect();
        };
        let order: Vec<usize> = (1..=n)
            .map(|i| (q + i) % n)
            .filter(|s| self.data.contains(s))
            .collect();
        self.data
            .iter()
            .map(|s| order.iter().position(|x| x == s).unwrap_or(0))
            .collect()
    }
}

/// A complete geometry: what each member slot holds where.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Geometry {
    /// Level and layout.
    pub level: Level,
    /// Chunk bytes (striped levels and RAID-10).
    pub chunk: u64,
    /// Byte offset of each slot's data area in its member.
    pub offsets: Vec<u64>,
    /// Bytes of each slot's data area that the array uses.
    pub sizes: Vec<u64>,
}

impl Geometry {
    /// Member slots.
    pub fn slots(&self) -> usize {
        self.offsets.len()
    }

    /// Rows of chunks (striped levels and RAID-10).
    pub fn rows(&self) -> u64 {
        if self.chunk == 0 {
            return 0;
        }
        self.sizes.iter().copied().min().unwrap_or(0) / self.chunk
    }

    /// Checks the geometry is usable.
    pub fn validate(&self) -> Result<(), String> {
        let n = self.slots();
        if n == 0 || self.sizes.len() != n {
            return Err("no member slots".into());
        }
        if n < self.level.min_disks() {
            return Err(format!(
                "{} needs at least {} members, {n} given",
                self.level.describe(),
                self.level.min_disks()
            ));
        }
        if n > 256 {
            return Err(format!("{n} members is more than the 256 supported"));
        }
        if self.level.chunked() && (self.chunk < 512 || !self.chunk.is_multiple_of(512)) {
            return Err(format!(
                "chunk size {} is not a multiple of 512 bytes",
                self.chunk
            ));
        }
        if let Level::Raid10 { copies } = self.level {
            if copies.near > 1 && copies.far > 1 {
                return Err("RAID-10 with both near and far copies is not supported".into());
            }
            if copies.copies() as usize > n {
                return Err(format!(
                    "RAID-10 with {} copies needs at least that many members",
                    copies.copies()
                ));
            }
        }
        Ok(())
    }

    /// Bytes of the assembled array.
    pub fn size(&self) -> u64 {
        let n = self.slots() as u64;
        match self.level {
            Level::Linear => self.sizes.iter().sum(),
            Level::Raid1 => self.sizes.iter().copied().min().unwrap_or(0),
            Level::Raid10 { copies } => self.r10_chunks(copies) * self.chunk,
            l => self.rows() * (n - l.parity_count() as u64) * self.chunk,
        }
    }

    /// Data chunks per row (striped levels).
    pub fn data_per_row(&self) -> usize {
        self.slots() - self.level.parity_count()
    }

    /// The chunk placement of row `r` (striped levels).
    pub fn row(&self, r: u64) -> Row {
        let n = self.slots();
        match self.level {
            Level::Raid0 => Row {
                p: None,
                q: None,
                data: (0..n).collect(),
            },
            Level::Raid4 => Row {
                p: Some(n - 1),
                q: None,
                data: (0..n - 1).collect(),
            },
            Level::Raid5 { parity } => {
                let pd = parity_slot(parity, r, n);
                let data = match parity {
                    Parity::LeftSymmetric | Parity::RightSymmetric => {
                        (0..n - 1).map(|i| (pd + 1 + i) % n).collect()
                    }
                    _ => (0..n).filter(|&d| d != pd).collect(),
                };
                Row {
                    p: Some(pd),
                    q: None,
                    data,
                }
            }
            Level::Raid6 { parity, q_last } => {
                if q_last {
                    // P rotates over the first n-1 members as RAID-5 would.
                    let m = n - 1;
                    let pd = parity_slot(parity, r, m);
                    let data = match parity {
                        Parity::LeftSymmetric | Parity::RightSymmetric => {
                            (0..m - 1).map(|i| (pd + 1 + i) % m).collect()
                        }
                        _ => (0..m).filter(|&d| d != pd).collect(),
                    };
                    return Row {
                        p: Some(pd),
                        q: Some(n - 1),
                        data,
                    };
                }
                let (pd, qd) = match parity {
                    Parity::First => (0, 1),
                    Parity::Last => (n - 2, n - 1),
                    _ => {
                        let pd = parity_slot(parity, r, n);
                        (pd, (pd + 1) % n)
                    }
                };
                let data = match parity {
                    Parity::LeftSymmetric | Parity::RightSymmetric => {
                        (0..n - 2).map(|i| (pd + 2 + i) % n).collect()
                    }
                    _ => (0..n).filter(|&d| d != pd && d != qd).collect(),
                };
                Row {
                    p: Some(pd),
                    q: Some(qd),
                    data,
                }
            }
            _ => Row {
                p: None,
                q: None,
                data: Vec::new(),
            },
        }
    }

    /// Rows per far section (RAID-10 far).
    pub fn r10_section_rows(&self, c: R10) -> u64 {
        self.rows() / u64::from(c.far)
    }

    /// Array chunks of a RAID-10.
    pub fn r10_chunks(&self, c: R10) -> u64 {
        let n = self.slots() as u64;
        let rows = self.rows();
        if c.far > 1 {
            let rows = rows / u64::from(c.far);
            rows * n / u64::from(c.near)
        } else {
            rows * n / u64::from(c.near)
        }
    }

    /// RAID-10: the (slot, row) of every copy of array chunk `ch`.
    pub fn r10_copies(&self, c: R10, ch: u64) -> Vec<(usize, u64)> {
        let n = self.slots() as u64;
        let mut v = Vec::new();
        if c.far == 1 {
            for k in 0..u64::from(c.near) {
                let p = ch * u64::from(c.near) + k;
                v.push(((p % n) as usize, p / n));
            }
        } else if c.offset {
            for j in 0..u64::from(c.far) {
                v.push((((ch % n + j) % n) as usize, (ch / n) * u64::from(c.far) + j));
            }
        } else {
            let s = self.r10_section_rows(c);
            for j in 0..u64::from(c.far) {
                v.push((((ch % n + j) % n) as usize, j * s + ch / n));
            }
        }
        v
    }

    /// RAID-10: the array chunk stored at (slot, row), if any.
    pub fn r10_chunk_at(&self, c: R10, slot: usize, row: u64) -> Option<u64> {
        let n = self.slots() as u64;
        let slot = slot as u64;
        let ch = if c.far == 1 {
            (row * n + slot) / u64::from(c.near)
        } else if c.offset {
            let j = row % u64::from(c.far);
            (row / u64::from(c.far)) * n + (slot + n - j % n) % n
        } else {
            let s = self.r10_section_rows(c);
            if s == 0 {
                return None;
            }
            let j = row / s;
            if j >= u64::from(c.far) {
                return None;
            }
            (row % s) * n + (slot + n - j % n) % n
        };
        (ch < self.r10_chunks(c)).then_some(ch)
    }
}

/// The data index (position in the row's data order) of `slot` in row `row`
/// of a striped level with `n` slots; `None` for a parity slot. The inverse of
/// [`Geometry::row`], without allocating.
pub fn data_index(level: Level, n: usize, row: u64, slot: usize) -> Option<usize> {
    if slot >= n {
        return None;
    }
    let rot5 = |parity: Parity, m: usize, slot: usize| -> Option<usize> {
        let pd = parity_slot(parity, row, m);
        if slot == pd {
            return None;
        }
        Some(match parity {
            Parity::LeftSymmetric | Parity::RightSymmetric => (slot + m - pd - 1) % m,
            _ => {
                if slot < pd {
                    slot
                } else {
                    slot - 1
                }
            }
        })
    };
    match level {
        Level::Raid0 => Some(slot),
        Level::Raid4 => (slot < n - 1).then_some(slot),
        Level::Raid5 { parity } => rot5(parity, n, slot),
        Level::Raid6 { parity, q_last } => {
            if q_last {
                if slot == n - 1 {
                    return None;
                }
                return rot5(parity, n - 1, slot);
            }
            let (pd, qd) = match parity {
                Parity::First => (0, 1),
                Parity::Last => (n - 2, n - 1),
                _ => {
                    let pd = parity_slot(parity, row, n);
                    (pd, (pd + 1) % n)
                }
            };
            if slot == pd || slot == qd {
                return None;
            }
            Some(match parity {
                Parity::LeftSymmetric | Parity::RightSymmetric => (slot + n - pd - 2) % n,
                _ => slot - usize::from(pd < slot) - usize::from(qd < slot),
            })
        }
        _ => None,
    }
}

fn parity_slot(p: Parity, r: u64, n: usize) -> usize {
    let k = (r % n as u64) as usize;
    match p {
        Parity::LeftAsymmetric | Parity::LeftSymmetric => n - 1 - k,
        Parity::RightAsymmetric | Parity::RightSymmetric => k,
        Parity::First => 0,
        Parity::Last => n - 1,
    }
}

/// A size: plain bytes, or with a suffix `s` (512-byte sectors), `k`, `m`, `g`
/// (binary units).
pub fn parse_size(s: &str) -> Result<u64, String> {
    let mut t = s.trim().to_ascii_lowercase();
    // Accept 64k, 64kb, 64ki, 64kib.
    if t.len() > 1 && t.ends_with('b') && t[..t.len() - 1].ends_with(['k', 'm', 'g', 't', 'i']) {
        t.pop();
    }
    if t.len() > 1 && t.ends_with('i') {
        t.pop();
    }
    let (num, mul) = match t.chars().last() {
        Some('s') => (&t[..t.len() - 1], 512u64),
        Some('k') => (&t[..t.len() - 1], 1 << 10),
        Some('m') => (&t[..t.len() - 1], 1 << 20),
        Some('g') => (&t[..t.len() - 1], 1 << 30),
        Some('t') => (&t[..t.len() - 1], 1 << 40),
        _ => (t.as_str(), 1),
    };
    let v = if let Some(h) = num.strip_prefix("0x") {
        u64::from_str_radix(h, 16)
    } else {
        num.parse::<u64>()
    }
    .map_err(|_| format!("'{s}' is not a size (bytes, or with s/k/m/g)"))?;
    v.checked_mul(mul)
        .ok_or_else(|| format!("size '{s}' is too large"))
}

/// A size as `parse_size` reads it back, short.
pub fn fmt_size(b: u64) -> String {
    if b == 0 {
        return "0".into();
    }
    for (suf, m) in [("g", 1u64 << 30), ("m", 1 << 20), ("k", 1 << 10)] {
        if b.is_multiple_of(m) {
            return format!("{}{suf}", b / m);
        }
    }
    if b.is_multiple_of(512) {
        return format!("{}s", b / 512);
    }
    b.to_string()
}

/// A layout given by hand (`raid assemble --layout`) or by `raid guess`.
///
/// Text form: tokens separated by `:`, in any order, e.g.
/// `raid5:ls:chunk=64k:offset=1m:order=2,0,1,-`.
///
/// - level: `linear`, `raid0`, `raid1`, `raid4`, `raid5`, `raid6`, `raid10`;
/// - parity rotation (RAID-5/6): `ls`, `la`, `rs`, `ra`, `parity-first`,
///   `parity-last` (or the long mdadm names); `q-last` for the RAID-6 `-6`
///   variants;
/// - RAID-10 copies: `n2`, `f2`, `o2` (default `n2`);
/// - `chunk=SIZE`, `offset=SIZE` (data offset on every member),
///   `size=SIZE` (bytes of each member's data area used);
/// - `order=I,J,...`: which member (by its position on the command line,
///   from 0) sits in each slot; `-` is a missing member. Default: the
///   members in the order given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LayoutSpec {
    /// Level and layout.
    pub level: Level,
    /// Chunk bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunk: Option<u64>,
    /// Data offset on every member.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset: Option<u64>,
    /// Bytes of each member's data area used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Member index per slot; `None` = missing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order: Option<Vec<Option<usize>>>,
}

impl LayoutSpec {
    /// Parses the text form.
    pub fn parse(s: &str) -> Result<LayoutSpec, String> {
        let mut level: Option<&str> = None;
        let mut parity = None;
        let mut q_last = false;
        let mut r10 = None;
        let mut spec = LayoutSpec {
            level: Level::Raid0,
            chunk: None,
            offset: None,
            size: None,
            order: None,
        };
        for tok in s.split(':').map(str::trim).filter(|t| !t.is_empty()) {
            let low = tok.to_ascii_lowercase();
            if let Some((k, v)) = low.split_once('=') {
                match k {
                    "chunk" => spec.chunk = Some(parse_size(v)?),
                    "offset" | "data-offset" => spec.offset = Some(parse_size(v)?),
                    "size" => spec.size = Some(parse_size(v)?),
                    "order" => {
                        let mut o = Vec::new();
                        for x in v.split(',') {
                            let x = x.trim();
                            if x == "-" || x == "x" || x == "missing" {
                                o.push(None);
                            } else {
                                o.push(Some(x.parse::<usize>().map_err(|_| {
                                    format!("order: '{x}' is not a member number or '-'")
                                })?));
                            }
                        }
                        spec.order = Some(o);
                    }
                    "layout" => {
                        parity = Some(
                            Parity::parse(v)
                                .ok_or_else(|| format!("unknown parity layout '{v}'"))?,
                        )
                    }
                    "level" => level = Some(level_word(v)?),
                    _ => return Err(format!("unknown layout key '{k}'")),
                }
                continue;
            }
            if let Ok(l) = level_word(&low) {
                level = Some(l);
            } else if let Some(p) = Parity::parse(&low) {
                parity = Some(p);
            } else if let Some(p) = low.strip_suffix("-6").and_then(Parity::parse) {
                parity = Some(p);
                q_last = true;
            } else if low == "q-last" {
                q_last = true;
            } else if let Some(c) = parse_r10(&low) {
                r10 = Some(c);
            } else {
                return Err(format!("unknown layout word '{tok}'"));
            }
        }
        let level = level.ok_or("the layout names no level (raid0, raid5, ...)")?;
        spec.level = match level {
            "linear" => Level::Linear,
            "raid0" => Level::Raid0,
            "raid1" => Level::Raid1,
            "raid4" => Level::Raid4,
            "raid5" => Level::Raid5 {
                parity: parity.unwrap_or(Parity::LeftSymmetric),
            },
            "raid6" => Level::Raid6 {
                parity: parity.unwrap_or(Parity::LeftSymmetric),
                q_last,
            },
            _ => Level::Raid10 {
                copies: r10.unwrap_or(R10 {
                    near: 2,
                    far: 1,
                    offset: false,
                }),
            },
        };
        if spec.level.chunked() && spec.chunk.is_none() {
            spec.chunk = Some(512 << 10);
        }
        Ok(spec)
    }
}

fn level_word(s: &str) -> Result<&'static str, String> {
    Ok(match s {
        "linear" | "jbod" => "linear",
        "raid0" | "0" | "stripe" => "raid0",
        "raid1" | "1" | "mirror" => "raid1",
        "raid4" | "4" => "raid4",
        "raid5" | "5" => "raid5",
        "raid6" | "6" => "raid6",
        "raid10" | "10" => "raid10",
        _ => return Err(format!("unknown level '{s}'")),
    })
}

fn parse_r10(s: &str) -> Option<R10> {
    let (k, n) = s.split_at(1);
    let n: u32 = n.parse().ok().filter(|&n| (1..=8).contains(&n))?;
    match k {
        "n" => Some(R10 {
            near: n,
            far: 1,
            offset: false,
        }),
        "f" => Some(R10 {
            near: 1,
            far: n,
            offset: false,
        }),
        "o" => Some(R10 {
            near: 1,
            far: n,
            offset: true,
        }),
        _ => None,
    }
}

impl fmt::Display for LayoutSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut t: Vec<String> = Vec::new();
        match self.level {
            Level::Linear => t.push("linear".into()),
            Level::Raid0 => t.push("raid0".into()),
            Level::Raid1 => t.push("raid1".into()),
            Level::Raid4 => t.push("raid4".into()),
            Level::Raid5 { parity } => {
                t.push("raid5".into());
                t.push(parity.name().into());
            }
            Level::Raid6 { parity, q_last } => {
                t.push("raid6".into());
                t.push(parity.name().into());
                if q_last {
                    t.push("q-last".into());
                }
            }
            Level::Raid10 { copies } => {
                t.push("raid10".into());
                t.push(copies.name());
            }
        }
        if let Some(c) = self.chunk.filter(|_| self.level.chunked()) {
            t.push(format!("chunk={}", fmt_size(c)));
        }
        if let Some(o) = self.offset {
            t.push(format!("offset={}", fmt_size(o)));
        }
        if let Some(s) = self.size {
            t.push(format!("size={}", fmt_size(s)));
        }
        if let Some(o) = &self.order {
            let v: Vec<String> = o
                .iter()
                .map(|x| x.map_or_else(|| "-".to_string(), |i| i.to_string()))
                .collect();
            t.push(format!("order={}", v.join(",")));
        }
        write!(f, "{}", t.join(":"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geo(level: Level, n: usize) -> Geometry {
        Geometry {
            level,
            chunk: 4096,
            offsets: vec![0; n],
            sizes: vec![4096 * 8; n],
        }
    }

    #[test]
    fn raid5_rotations() {
        let g = geo(
            Level::Raid5 {
                parity: Parity::LeftSymmetric,
            },
            4,
        );
        assert_eq!(g.row(0).p, Some(3));
        assert_eq!(g.row(0).data, vec![0, 1, 2]);
        assert_eq!(g.row(1).p, Some(2));
        assert_eq!(g.row(1).data, vec![3, 0, 1]);
        let g = geo(
            Level::Raid5 {
                parity: Parity::LeftAsymmetric,
            },
            4,
        );
        assert_eq!(g.row(1).data, vec![0, 1, 3]);
        let g = geo(
            Level::Raid6 {
                parity: Parity::LeftSymmetric,
                q_last: false,
            },
            5,
        );
        let r = g.row(0);
        assert_eq!((r.p, r.q), (Some(4), Some(0)));
        assert_eq!(r.data, vec![1, 2, 3]);
        assert_eq!(g.size(), 8 * 3 * 4096);
    }

    #[test]
    fn every_row_uses_every_slot_once() {
        for n in 3..9 {
            for p in Parity::ALL {
                for level in [
                    Level::Raid5 { parity: p },
                    Level::Raid6 {
                        parity: p,
                        q_last: false,
                    },
                    Level::Raid6 {
                        parity: p,
                        q_last: true,
                    },
                ] {
                    if n < level.min_disks() + 1 {
                        continue;
                    }
                    let g = geo(level, n);
                    for r in 0..20 {
                        let row = g.row(r);
                        for (k, &s) in row.data.iter().enumerate() {
                            assert_eq!(
                                data_index(level, n, r, s),
                                Some(k),
                                "{level:?} n={n} r={r}"
                            );
                        }
                        for s in row.p.iter().chain(row.q.iter()) {
                            assert_eq!(data_index(level, n, r, *s), None);
                        }
                        let mut all: Vec<usize> = row.data.clone();
                        all.extend(row.p);
                        all.extend(row.q);
                        all.sort();
                        assert_eq!(all, (0..n).collect::<Vec<_>>(), "{level:?} n={n} r={r}");
                    }
                }
            }
        }
    }

    #[test]
    fn raid10_inverse() {
        for c in [
            R10 {
                near: 2,
                far: 1,
                offset: false,
            },
            R10 {
                near: 3,
                far: 1,
                offset: false,
            },
            R10 {
                near: 1,
                far: 2,
                offset: false,
            },
            R10 {
                near: 1,
                far: 2,
                offset: true,
            },
        ] {
            for n in [3usize, 4, 5] {
                let g = geo(Level::Raid10 { copies: c }, n);
                for ch in 0..g.r10_chunks(c) {
                    for (s, r) in g.r10_copies(c, ch) {
                        assert!(r < g.rows());
                        assert_eq!(g.r10_chunk_at(c, s, r), Some(ch), "{c:?} n={n} ch={ch}");
                    }
                }
            }
        }
    }

    #[test]
    fn spec_round_trip() {
        for s in [
            "raid5:left-symmetric:chunk=64k:offset=1m:order=2,0,1,-",
            "raid6:right-asymmetric:q-last:chunk=512k",
            "raid10:f2:chunk=128k",
            "raid1:offset=4k",
            "linear",
        ] {
            let p = LayoutSpec::parse(s).unwrap();
            assert_eq!(p.to_string(), s);
            assert_eq!(LayoutSpec::parse(&p.to_string()).unwrap(), p);
        }
        assert!(LayoutSpec::parse("raid5:bogus").is_err());
        assert!(LayoutSpec::parse("chunk=64k").is_err());
        assert_eq!(parse_size("2048s").unwrap(), 1 << 20);
        assert_eq!(parse_size("64KiB").unwrap(), 65536);
        assert!(parse_size("64q").is_err());
        assert_eq!(parse_size("64ki").unwrap(), 65536);
    }
}
