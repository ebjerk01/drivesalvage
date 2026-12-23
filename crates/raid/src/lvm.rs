// SPDX-License-Identifier: GPL-3.0-or-later
//! LVM2: physical volume labels, the text metadata (current and older
//! copies), and logical volumes as byte sources, read-only.
//!
//! On a physical volume (PV):
//!
//! - a 512-byte label in one of the first four sectors: `LABELONE`, its sector
//!   number, a CRC of the rest of the sector, the offset of the PV header,
//!   `LVM2 001`; then the PV header: the PV UUID (32 characters), the device
//!   size, the data areas and the metadata areas as (offset, size) pairs, each
//!   list ended by a zero pair;
//! - each metadata area starts with a 512-byte header (CRC, the magic
//!   ` LVM2 x[5A%r0N*>`, version 1, the area's own offset and size, then
//!   (offset, size, CRC, flags) locations of the current metadata text);
//!   the rest of the area is a ring buffer of metadata text, so older copies
//!   (lower `seqno`) usually survive there: [`history`] lists them, and a
//!   volume group can be read as an older copy described it (to get back an
//!   LV that was removed or shrunk).
//!
//! The text is the documented LVM2 configuration syntax (`name = value`,
//! `section { ... }`, strings, integers, lists, `#` comments). A volume group
//! section lists `physical_volumes` (id, `pe_start`, `pe_count`) and
//! `logical_volumes` with segments (`start_extent`, `extent_count`, `type`,
//! `stripes = ["pv0", first_extent, ...]`, `stripe_size`). Sizes are 512-byte
//! sectors; `extent_size` is per volume group.
//!
//! Read: linear and striped segments, `zero` and `error` segments, `mirror`
//! (first readable leg). Listed but not readable: snapshots (copy-on-write
//! exception stores), thin volumes and pools, cache, VDO, RAID LVs (the LV
//! is shown with its type and a note).
//!
//! Provenance: the lvm(8), pvcreate(8), vgcfgbackup(8) and lvm.conf(5) man
//! pages (on-disk text metadata format, label sector placement, PV/VG/LV
//! concepts, segment types), and our own observations: hex dumps of PVs, metadata
//! areas and `vgcfgbackup` output of volume groups made with lvm2 2.03
//! (black box). The CRC is the IEEE CRC-32 (reflected 0xEDB88320) without
//! final inversion, seeded with 0xf597a6cf, as observed on those PVs.
//! Original code; no LVM2 source was read.

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

use drivesalvage_discfs::{BadRanges, ByteRange};
use serde::Serialize;

use crate::source::{bad_in, Shared, Source};

/// Label magic.
pub const LABEL: &[u8; 8] = b"LABELONE";
/// Label type of an LVM2 PV.
pub const LVM2_TYPE: &[u8; 8] = b"LVM2 001";
/// Metadata area header magic.
pub const MDA_MAGIC: &[u8; 16] = b" LVM2 x[5A%r0N*>";
/// Largest metadata text parsed.
pub const MAX_TEXT: u64 = 16 << 20;
/// Most bad ranges listed for one LV.
const MAX_RANGES: usize = 1 << 20;

/// The LVM CRC.
pub fn crc(data: &[u8]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let t = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, e) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            *e = c;
        }
        t
    });
    let mut c = 0xf597_a6cfu32;
    for &b in data {
        c = t[((c ^ u32::from(b)) & 0xff) as usize] ^ (c >> 8);
    }
    c
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn le64(b: &[u8], at: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(a)
}

/// A metadata area of a PV.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Mda {
    /// Byte offset on the PV.
    pub offset: u64,
    /// Bytes.
    pub size: u64,
    /// Whether the header CRC matches.
    pub header_crc_ok: bool,
    /// Current metadata text location: (offset in the area, size, CRC).
    pub current: Option<(u64, u64, u32)>,
}

/// A PV label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PvLabel {
    /// Sector holding the label.
    pub sector: u64,
    /// Whether the label CRC matches.
    pub crc_ok: bool,
    /// PV UUID with dashes, as the metadata writes it.
    pub uuid: String,
    /// Device size recorded.
    pub device_size: u64,
    /// Data areas (offset, size; size 0 = to the end).
    pub data_areas: Vec<(u64, u64)>,
    /// Metadata areas.
    pub mdas: Vec<Mda>,
}

/// Formats a 32-character UUID as LVM prints it (6-4-4-4-4-4-6).
pub fn dashed(u: &str) -> String {
    let mut s = String::new();
    let mut i = 0;
    for (k, n) in [6usize, 4, 4, 4, 4, 4, 6].iter().enumerate() {
        if k > 0 {
            s.push('-');
        }
        s.push_str(u.get(i..i + n).unwrap_or(""));
        i += n;
    }
    s
}

/// The LVM2 label of `src`, if any.
pub fn label(src: &dyn Source) -> Option<PvLabel> {
    for sector in 0..4u64 {
        let mut b = [0u8; 512];
        if src.read_at(sector * 512, &mut b).is_err()
            || !src
                .bad()
                .intersect(sector * 512, sector * 512 + 512)
                .is_empty()
        {
            continue;
        }
        if &b[..8] != LABEL || &b[24..32] != LVM2_TYPE {
            continue;
        }
        let crc_ok = crc(&b[20..]) == le32(&b, 16);
        let off = le32(&b, 20) as usize;
        if !(32..=512 - 48).contains(&off) {
            continue;
        }
        let h = &b[off..];
        let uuid_raw = String::from_utf8_lossy(&h[..32]).into_owned();
        let device_size = le64(h, 32);
        let mut at = 40;
        let mut lists: [Vec<(u64, u64)>; 2] = [Vec::new(), Vec::new()];
        for list in &mut lists {
            while at + 16 <= h.len() {
                let (o, s) = (le64(h, at), le64(h, at + 8));
                at += 16;
                if o == 0 {
                    break;
                }
                if list.len() < 8 {
                    list.push((o, s));
                }
            }
        }
        let [data_areas, mda_list] = lists;
        let mdas = mda_list
            .iter()
            .filter_map(|&(o, s)| read_mda(src, o, s))
            .collect();
        return Some(PvLabel {
            sector,
            crc_ok,
            uuid: dashed(&uuid_raw),
            device_size,
            data_areas,
            mdas,
        });
    }
    None
}

fn read_mda(src: &dyn Source, off: u64, size: u64) -> Option<Mda> {
    let mut h = [0u8; 512];
    src.read_at(off, &mut h).ok()?;
    if &h[4..20] != MDA_MAGIC {
        return Some(Mda {
            offset: off,
            size,
            header_crc_ok: false,
            current: None,
        });
    }
    let header_crc_ok = crc(&h[4..]) == le32(&h, 0);
    let o = le64(&h, 40);
    let s = le64(&h, 48);
    let c = le32(&h, 56);
    Some(Mda {
        offset: off,
        size,
        header_crc_ok,
        current: (o != 0 && s != 0).then_some((o, s, c)),
    })
}

/// Reads `len` bytes of an MDA ring buffer from `rel` (offset in the area);
/// past the area's end the text wraps to just after the 512-byte header.
fn ring_read(src: &dyn Source, m: &Mda, rel: u64, len: u64) -> Option<Vec<u8>> {
    if len > MAX_TEXT || m.size <= 512 || rel >= m.size {
        return None;
    }
    let mut v = vec![0u8; len as usize];
    let first = (m.size - rel).min(len);
    src.read_at(m.offset + rel, &mut v[..first as usize]).ok()?;
    if first < len {
        let rest = len - first;
        if rest > m.size - 512 {
            return None;
        }
        src.read_at(m.offset + 512, &mut v[first as usize..]).ok()?;
    }
    Some(v)
}

// ---- the text format ----

/// A metadata value.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// A quoted string.
    Str(String),
    /// An integer.
    Int(i64),
    /// A list.
    List(Vec<Value>),
    /// A section.
    Section(Vec<(String, Value)>),
}

impl Value {
    fn get(&self, k: &str) -> Option<&Value> {
        match self {
            Value::Section(v) => v.iter().find(|(n, _)| n == k).map(|(_, v)| v),
            _ => None,
        }
    }
    fn str(&self, k: &str) -> Option<&str> {
        match self.get(k) {
            Some(Value::Str(s)) => Some(s),
            _ => None,
        }
    }
    fn int(&self, k: &str) -> Option<i64> {
        match self.get(k) {
            Some(Value::Int(i)) => Some(*i),
            _ => None,
        }
    }
    fn strs(&self, k: &str) -> Vec<String> {
        match self.get(k) {
            Some(Value::List(v)) => v
                .iter()
                .filter_map(|x| match x {
                    Value::Str(s) => Some(s.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        }
    }
    fn sections(&self) -> Vec<(&str, &Value)> {
        match self {
            Value::Section(v) => v
                .iter()
                .filter(|(_, x)| matches!(x, Value::Section(_)))
                .map(|(n, x)| (n.as_str(), x))
                .collect(),
            _ => Vec::new(),
        }
    }
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
    depth: usize,
}

impl Parser<'_> {
    fn skip(&mut self) {
        while self.i < self.b.len() {
            match self.b[self.i] {
                b' ' | b'\t' | b'\r' | b'\n' => self.i += 1,
                b'#' => {
                    while self.i < self.b.len() && self.b[self.i] != b'\n' {
                        self.i += 1;
                    }
                }
                _ => break,
            }
        }
    }

    fn ident(&mut self) -> Option<String> {
        let s = self.i;
        while self.i < self.b.len()
            && (self.b[self.i].is_ascii_alphanumeric() || b"_.-+".contains(&self.b[self.i]))
        {
            self.i += 1;
        }
        (self.i > s).then(|| String::from_utf8_lossy(&self.b[s..self.i]).into_owned())
    }

    /// Entries until `}` (or the end at depth 0).
    fn section(&mut self) -> Result<Vec<(String, Value)>, String> {
        self.depth += 1;
        if self.depth > 32 {
            return Err("metadata nested too deeply".into());
        }
        let mut v = Vec::new();
        loop {
            self.skip();
            match self.b.get(self.i) {
                None | Some(0) => break,
                Some(b'}') => {
                    self.i += 1;
                    break;
                }
                _ => {}
            }
            let name = self
                .ident()
                .ok_or_else(|| format!("unexpected byte at {} of the metadata", self.i))?;
            self.skip();
            match self.b.get(self.i) {
                Some(b'{') => {
                    self.i += 1;
                    let s = self.section()?;
                    v.push((name, Value::Section(s)));
                }
                Some(b'=') => {
                    self.i += 1;
                    self.skip();
                    let val = self.value()?;
                    v.push((name, val));
                }
                _ => return Err(format!("'{name}' is not followed by '=' or '{{'")),
            }
            if v.len() > 1 << 20 {
                return Err("too many metadata entries".into());
            }
        }
        self.depth -= 1;
        Ok(v)
    }

    fn value(&mut self) -> Result<Value, String> {
        match self.b.get(self.i) {
            Some(b'"') => {
                self.i += 1;
                let mut s = Vec::new();
                while let Some(&c) = self.b.get(self.i) {
                    self.i += 1;
                    match c {
                        b'"' => return Ok(Value::Str(String::from_utf8_lossy(&s).into_owned())),
                        b'\\' => {
                            if let Some(&n) = self.b.get(self.i) {
                                s.push(n);
                                self.i += 1;
                            }
                        }
                        _ => s.push(c),
                    }
                }
                Err("unterminated string in the metadata".into())
            }
            Some(b'[') => {
                self.i += 1;
                let mut v = Vec::new();
                loop {
                    self.skip();
                    match self.b.get(self.i) {
                        Some(b']') => {
                            self.i += 1;
                            break;
                        }
                        Some(b',') => self.i += 1,
                        None => return Err("unterminated list in the metadata".into()),
                        _ => {
                            v.push(self.value()?);
                            if v.len() > 1 << 20 {
                                return Err("list too long".into());
                            }
                        }
                    }
                }
                Ok(Value::List(v))
            }
            Some(c) if c.is_ascii_digit() || *c == b'-' => {
                let s = self.i;
                self.i += 1;
                while self.i < self.b.len()
                    && (self.b[self.i].is_ascii_digit() || self.b[self.i] == b'.')
                {
                    self.i += 1;
                }
                let t = String::from_utf8_lossy(&self.b[s..self.i]).into_owned();
                Ok(t.parse::<i64>().map(Value::Int).unwrap_or(Value::Str(t)))
            }
            _ => Err(format!(
                "unexpected value at byte {} of the metadata",
                self.i
            )),
        }
    }
}

/// Parses metadata text (up to a NUL byte).
pub fn parse_text(b: &[u8]) -> Result<Value, String> {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    let mut p = Parser {
        b: &b[..end],
        i: 0,
        depth: 0,
    };
    Ok(Value::Section(p.section()?))
}

// ---- the model ----

/// A PV as the metadata lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PvMeta {
    /// Key in the metadata (`pv0`).
    pub key: String,
    /// UUID.
    pub id: String,
    /// Device name when the metadata was written.
    pub device: String,
    /// First extent's byte offset on the PV.
    pub pe_start: u64,
    /// Extents.
    pub pe_count: u64,
    /// Member index it was found on, if found.
    pub found: Option<usize>,
}

/// One LV segment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Segment {
    /// First LV extent.
    pub start_extent: u64,
    /// Extents.
    pub extent_count: u64,
    /// Segment type (`striped`, `snapshot`, `thin`, `raid5`, ...).
    #[serde(rename = "type")]
    pub kind: String,
    /// Stripe bytes (striped with more than one stripe).
    pub stripe_size: u64,
    /// Stripes: (PV key or sub-LV name, first extent).
    pub stripes: Vec<(String, u64)>,
    /// Other facts (origin, cow_store, chunk_size, pool, ...).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, String>,
}

/// A logical volume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Lv {
    /// Name.
    pub name: String,
    /// UUID.
    pub id: String,
    /// Status flags.
    pub status: Vec<String>,
    /// Shown by `lvs` (not an internal sub-volume).
    pub visible: bool,
    /// Bytes.
    pub size: u64,
    /// The main segment type (`linear`, `striped`, `snapshot`, `thin`, ...).
    pub kind: String,
    /// For a snapshot: the origin LV.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_of: Option<String>,
    /// Whether drivesalvage can read it.
    pub readable: bool,
    /// Creation time (Unix seconds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub creation_time: Option<i64>,
    /// Segments.
    pub segments: Vec<Segment>,
}

/// A volume group as one metadata copy describes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Vg {
    /// Name.
    pub name: String,
    /// UUID.
    pub id: String,
    /// Metadata sequence number.
    pub seqno: u64,
    /// Extent bytes.
    pub extent_size: u64,
    /// PVs.
    pub pvs: Vec<PvMeta>,
    /// LVs (with the hidden sub-volumes).
    pub lvs: Vec<Lv>,
    /// `description` of the copy (the command that wrote it).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// `creation_time` of the copy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub written: Option<i64>,
}

fn readable_kind(k: &str) -> bool {
    matches!(k, "striped" | "linear" | "zero" | "error" | "mirror")
}

/// The volume groups in parsed metadata (normally one).
pub fn vgs_from(v: &Value) -> Vec<Vg> {
    let description = v.str("description").unwrap_or("").to_string();
    let written = v.int("creation_time");
    let mut out = Vec::new();
    for (name, s) in v.sections() {
        let Some(seqno) = s.int("seqno") else {
            continue;
        };
        let extent_size = s.int("extent_size").unwrap_or(0).max(0) as u64 * 512;
        let mut pvs = Vec::new();
        if let Some(p) = s.get("physical_volumes") {
            for (key, pv) in p.sections() {
                pvs.push(PvMeta {
                    key: key.to_string(),
                    id: pv.str("id").unwrap_or("").to_string(),
                    device: pv.str("device").unwrap_or("").to_string(),
                    pe_start: pv.int("pe_start").unwrap_or(0).max(0) as u64 * 512,
                    pe_count: pv.int("pe_count").unwrap_or(0).max(0) as u64,
                    found: None,
                });
            }
        }
        let mut lvs = Vec::new();
        if let Some(l) = s.get("logical_volumes") {
            for (lname, lv) in l.sections() {
                let status = lv.strs("status");
                let mut segments = Vec::new();
                for (sname, seg) in lv.sections() {
                    if !sname.starts_with("segment") {
                        continue;
                    }
                    let kind = seg.str("type").unwrap_or("").to_string();
                    let mut stripes = Vec::new();
                    let key = match kind.as_str() {
                        "mirror" => "mirrors",
                        k if k.starts_with("raid") => "raids",
                        _ => "stripes",
                    };
                    if let Some(Value::List(items)) = seg.get(key) {
                        let mut it = items.iter().peekable();
                        while let Some(x) = it.next() {
                            if let Value::Str(n) = x {
                                let e = match it.peek() {
                                    Some(Value::Int(e)) => {
                                        let e = *e;
                                        it.next();
                                        e.max(0) as u64
                                    }
                                    _ => 0,
                                };
                                stripes.push((n.clone(), e));
                            }
                        }
                    }
                    let mut extra = BTreeMap::new();
                    for k in [
                        "origin",
                        "cow_store",
                        "chunk_size",
                        "thin_pool",
                        "pool",
                        "metadata",
                        "device_id",
                        "region_size",
                    ] {
                        match seg.get(k) {
                            Some(Value::Str(s)) => {
                                extra.insert(k.to_string(), s.clone());
                            }
                            Some(Value::Int(i)) => {
                                extra.insert(k.to_string(), i.to_string());
                            }
                            _ => {}
                        }
                    }
                    segments.push(Segment {
                        start_extent: seg.int("start_extent").unwrap_or(0).max(0) as u64,
                        extent_count: seg.int("extent_count").unwrap_or(0).max(0) as u64,
                        stripe_size: seg.int("stripe_size").unwrap_or(0).max(0) as u64 * 512,
                        kind,
                        stripes,
                        extra,
                    });
                }
                segments.sort_by_key(|s| s.start_extent);
                let extents: u64 = segments.iter().map(|s| s.extent_count).sum();
                let main = segments
                    .first()
                    .map(|s| {
                        if s.kind == "striped" && s.stripes.len() <= 1 {
                            "linear".to_string()
                        } else {
                            s.kind.clone()
                        }
                    })
                    .unwrap_or_default();
                let snapshot_of = segments
                    .iter()
                    .find(|s| s.kind == "snapshot")
                    .and_then(|s| s.extra.get("origin").cloned());
                lvs.push(Lv {
                    name: lname.to_string(),
                    id: lv.str("id").unwrap_or("").to_string(),
                    visible: status.iter().any(|s| s == "VISIBLE"),
                    status,
                    size: extents.saturating_mul(extent_size),
                    readable: !segments.is_empty()
                        && segments.iter().all(|s| readable_kind(&s.kind)),
                    kind: main,
                    snapshot_of,
                    creation_time: lv.int("creation_time"),
                    segments,
                });
            }
        }
        out.push(Vg {
            name: name.to_string(),
            id: s.str("id").unwrap_or("").to_string(),
            seqno: seqno.max(0) as u64,
            extent_size,
            pvs,
            lvs,
            description: description.clone(),
            written,
        });
    }
    out
}

/// The current metadata of a PV: every MDA's current copy that parses.
pub fn current(src: &dyn Source, l: &PvLabel) -> Vec<Vg> {
    let mut out = Vec::new();
    for m in &l.mdas {
        let Some((rel, size, _)) = m.current else {
            continue;
        };
        if let Some(t) = ring_read(src, m, rel, size) {
            if let Ok(v) = parse_text(&t) {
                out.extend(vgs_from(&v));
            }
        }
    }
    out
}

/// Every metadata copy still in a PV's metadata areas (current and older),
/// newest first, one per (VG, seqno).
pub fn history(src: &dyn Source, l: &PvLabel) -> Vec<Vg> {
    let mut out: Vec<Vg> = current(src, l);
    for m in &l.mdas {
        let len = m.size.min(MAX_TEXT);
        if len <= 512 {
            continue;
        }
        let mut area = vec![0u8; len as usize];
        if src.read_at(m.offset, &mut area).is_err() {
            continue;
        }
        // Copies start on 512-byte boundaries with "<vgname> {\n".
        let mut at = 512usize;
        while at < area.len() {
            let b = &area[at..];
            let name_len = b
                .iter()
                .take(130)
                .position(|&c| !(c.is_ascii_alphanumeric() || b"_.-+".contains(&c)))
                .unwrap_or(0);
            if name_len > 0 && b.get(name_len..name_len + 3) == Some(b" {\n") {
                if let Ok(v) = parse_text(b) {
                    out.extend(vgs_from(&v));
                }
            }
            at += 512;
        }
    }
    out.sort_by(|a, b| b.seqno.cmp(&a.seqno).then(a.name.cmp(&b.name)));
    out.dedup_by(|a, b| a.seqno == b.seqno && a.id == b.id);
    out
}

// ---- reading LVs ----

enum Piece {
    /// Stripes: (source, byte offset of the segment's first byte on it).
    Striped {
        stripe: u64,
        legs: Vec<(Option<Shared>, u64)>,
    },
    Zero,
    Error,
    Mirror(Vec<Shared>),
}

/// A logical volume as a byte source.
pub struct LvSource {
    name: String,
    size: u64,
    /// (LV byte offset, bytes, how).
    pieces: Vec<(u64, u64, Piece)>,
    bad: BadRanges,
}

/// The PV sources of a VG: (PV key, source of the PV).
pub type PvMap = BTreeMap<String, Shared>;

impl LvSource {
    /// Opens `lv` of `vg`, reading PVs through `pvs` (by PV key). Missing PVs
    /// make their extents bad.
    pub fn open(vg: &Vg, lv: &str, pvs: &PvMap) -> Result<LvSource, String> {
        Self::open_depth(vg, lv, pvs, 0)
    }

    fn open_depth(vg: &Vg, lv: &str, pvs: &PvMap, depth: usize) -> Result<LvSource, String> {
        if depth > 8 {
            return Err("LV nesting too deep".into());
        }
        let l = vg
            .lvs
            .iter()
            .find(|x| x.name == lv)
            .ok_or_else(|| format!("volume group {} has no LV '{lv}'", vg.name))?;
        if !l.readable {
            return Err(format!(
                "LV {}/{} is of type '{}', which drivesalvage cannot read (linear, striped, \
                 mirror, zero and error LVs can be read)",
                vg.name, l.name, l.kind
            ));
        }
        let es = vg.extent_size;
        if es == 0 {
            return Err("the volume group has no extent size".into());
        }
        let pv_start = |key: &str| vg.pvs.iter().find(|p| p.key == key).map(|p| p.pe_start);
        let mut pieces = Vec::new();
        let mut bad = Vec::new();
        for s in &l.segments {
            let start = s.start_extent.saturating_mul(es);
            let len = s.extent_count.saturating_mul(es);
            let piece = match s.kind.as_str() {
                "zero" => Piece::Zero,
                "error" => {
                    bad.push(ByteRange::new(start, start + len));
                    Piece::Error
                }
                "mirror" => {
                    let mut legs = Vec::new();
                    for (sub, _) in &s.stripes {
                        if let Ok(x) = Self::open_depth(vg, sub, pvs, depth + 1) {
                            legs.push(Arc::new(x) as Shared);
                        }
                    }
                    if legs.is_empty() {
                        bad.push(ByteRange::new(start, start + len));
                    } else {
                        let mut acc = BadRanges::from_ranges(legs[0].bad().intersect(0, len));
                        for m in &legs[1..] {
                            acc = crate::array::intersect(
                                &acc,
                                &BadRanges::from_ranges(m.bad().intersect(0, len)),
                            );
                        }
                        bad.extend(
                            acc.ranges()
                                .iter()
                                .map(|r| ByteRange::new(start + r.start, start + r.end)),
                        );
                    }
                    Piece::Mirror(legs)
                }
                _ => {
                    let k = s.stripes.len().max(1) as u64;
                    let stripe = if k > 1 {
                        s.stripe_size.max(512)
                    } else {
                        len.max(1)
                    };
                    let mut legs = Vec::new();
                    for (key, first) in &s.stripes {
                        let src = pvs.get(key).cloned();
                        let off = pv_start(key).unwrap_or(0) + first.saturating_mul(es);
                        legs.push((src, off));
                    }
                    let per_leg = len / k;
                    for (i, (src, off)) in legs.iter().enumerate() {
                        let leg_bad: Vec<ByteRange> = match src {
                            None => vec![ByteRange::new(0, per_leg)],
                            Some(src) => bad_in(src.as_ref(), *off, off + per_leg)
                                .into_iter()
                                .map(|r| ByteRange::new(r.start - off, r.end - off))
                                .collect(),
                        };
                        for r in leg_bad {
                            if k == 1 {
                                bad.push(ByteRange::new(start + r.start, start + r.end));
                                continue;
                            }
                            let mut x = r.start;
                            while x < r.end {
                                let row = x / stripe;
                                let inner = x % stripe;
                                let n = (stripe - inner).min(r.end - x);
                                let lo = start + (row * k + i as u64) * stripe + inner;
                                bad.push(ByteRange::new(lo, lo + n));
                                x += n;
                                if bad.len() > MAX_RANGES {
                                    bad.push(ByteRange::new(lo, u64::MAX));
                                    break;
                                }
                            }
                        }
                    }
                    Piece::Striped { stripe, legs }
                }
            };
            pieces.push((start, len, piece));
        }
        let size = l.size;
        let bad = BadRanges::from_ranges(BadRanges::from_ranges(bad).intersect(0, size));
        Ok(LvSource {
            name: format!("{}/{}", vg.name, l.name),
            size,
            pieces,
            bad,
        })
    }
}

impl Source for LvSource {
    fn size(&self) -> u64 {
        self.size
    }

    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        buf.fill(0);
        let end = off.saturating_add(buf.len() as u64).min(self.size);
        let mut pos = off;
        while pos < end {
            let Some((start, len, piece)) = self
                .pieces
                .iter()
                .find(|(s, l, _)| pos >= *s && pos < s + l)
            else {
                // A gap between segments: zeros.
                let next = self
                    .pieces
                    .iter()
                    .map(|(s, _, _)| *s)
                    .filter(|&s| s > pos)
                    .min()
                    .unwrap_or(end);
                pos = next.min(end);
                continue;
            };
            let seg_end = (start + len).min(end);
            let rel = pos - start;
            let out = &mut buf[(pos - off) as usize..(seg_end - off) as usize];
            match piece {
                Piece::Zero | Piece::Error => {}
                Piece::Mirror(legs) => {
                    let mut ok = false;
                    for m in legs {
                        if m.bad().intersect(rel, rel + out.len() as u64).is_empty()
                            && m.read_at(rel, out).is_ok()
                        {
                            ok = true;
                            break;
                        }
                    }
                    if !ok {
                        if let Some(m) = legs.first() {
                            let _ = m.read_at(rel, out);
                        }
                    }
                }
                Piece::Striped { stripe, legs } => {
                    let k = legs.len().max(1) as u64;
                    let mut x = rel;
                    let mut o = 0usize;
                    while o < out.len() {
                        let c = x / stripe;
                        let inner = x % stripe;
                        let n = ((stripe - inner) as usize).min(out.len() - o);
                        let (src, base) = &legs[(c % k) as usize];
                        if let Some(src) = src {
                            src.read_at(base + (c / k) * stripe + inner, &mut out[o..o + n])?;
                        }
                        o += n;
                        x += n as u64;
                    }
                }
            }
            pos = seg_end;
        }
        Ok(())
    }

    fn bad(&self) -> &BadRanges {
        &self.bad
    }

    fn name(&self) -> String {
        self.name.clone()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::source::MemSource;

    pub const TEXT: &str = r#"dstestvg {
 id = "cZwZh4-USgl-ZtZI-9B0o-iecQ-3odK-fVW7mV"
 seqno = 3
 format = "lvm2"
 status = ["RESIZEABLE", "READ", "WRITE"]
 extent_size = 8	# 4 KiB, for the test
 physical_volumes {
  pv0 {
   id = "AAAAAA-AAAA-AAAA-AAAA-AAAA-AAAA-AAAAAA"
   device = "/dev/loop0"
   pe_start = 8
   pe_count = 32
  }
  pv1 {
   id = "BBBBBB-BBBB-BBBB-BBBB-BBBB-BBBB-BBBBBB"
   device = "/dev/loop1"
   pe_start = 8
   pe_count = 32
  }
 }
 logical_volumes {
  lin {
   id = "x"
   status = ["READ", "WRITE", "VISIBLE"]
   segment_count = 2
   segment1 {
    start_extent = 0
    extent_count = 2
    type = "striped"
    stripe_count = 1
    stripes = [
     "pv0", 0
    ]
   }
   segment2 {
    start_extent = 2
    extent_count = 1
    type = "striped"
    stripe_count = 1
    stripes = [
     "pv1", 7
    ]
   }
  }
  str {
   id = "y"
   status = ["READ", "WRITE", "VISIBLE"]
   segment_count = 1
   segment1 {
    start_extent = 0
    extent_count = 4
    type = "striped"
    stripe_count = 2
    stripe_size = 2
    stripes = [
     "pv0", 4,
     "pv1", 0
    ]
   }
  }
  snapshot0 {
   id = "z"
   status = ["READ", "WRITE", "VISIBLE"]
   segment1 {
    start_extent = 0
    extent_count = 2
    type = "snapshot"
    chunk_size = 8
    origin = "lin"
    cow_store = "snap"
   }
  }
 }
}
contents = "Text Format Volume Group"
version = 1
description = "test \"quoted\""
creation_time = 1797983422	# comment
"#;

    #[test]
    fn parse_and_read() {
        let v = parse_text(TEXT.as_bytes()).unwrap();
        let vgs = vgs_from(&v);
        assert_eq!(vgs.len(), 1);
        let vg = &vgs[0];
        assert_eq!(vg.seqno, 3);
        assert_eq!(vg.extent_size, 4096);
        assert_eq!(vg.description, "test \"quoted\"");
        let lin = vg.lvs.iter().find(|l| l.name == "lin").unwrap();
        assert_eq!(lin.size, 3 * 4096);
        assert_eq!(lin.kind, "linear");
        let snap = vg.lvs.iter().find(|l| l.name == "snapshot0").unwrap();
        assert_eq!(snap.snapshot_of.as_deref(), Some("lin"));
        assert!(!snap.readable);

        let pv = |seed: u8| -> Vec<u8> {
            (0..(40 * 4096))
                .map(|i| ((i / 512) as u8).wrapping_mul(seed))
                .collect()
        };
        let (a, b) = (pv(3), pv(5));
        let mut pvs = PvMap::new();
        pvs.insert(
            "pv0".into(),
            Arc::new(MemSource::new("a", a.clone(), BadRanges::new())) as Shared,
        );
        pvs.insert(
            "pv1".into(),
            Arc::new(MemSource::new("b", b.clone(), BadRanges::new())) as Shared,
        );
        let l = LvSource::open(vg, "lin", &pvs).unwrap();
        let mut got = vec![0u8; 3 * 4096];
        l.read_at(0, &mut got).unwrap();
        assert_eq!(&got[..8192], &a[4096..4096 + 8192]);
        assert_eq!(&got[8192..], &b[4096 + 7 * 4096..4096 + 8 * 4096]);
        let s = LvSource::open(vg, "str", &pvs).unwrap();
        let mut got = vec![0u8; 4 * 4096];
        s.read_at(0, &mut got).unwrap();
        // Stripe 1024 bytes: chunk 0 on pv0 at extent 4, chunk 1 on pv1 at 0, ...
        assert_eq!(&got[..1024], &a[4096 + 4 * 4096..4096 + 4 * 4096 + 1024]);
        assert_eq!(&got[1024..2048], &b[4096..4096 + 1024]);
        assert_eq!(
            &got[2048..3072],
            &a[4096 + 4 * 4096 + 1024..4096 + 4 * 4096 + 2048]
        );

        // A missing PV: its stripes are bad.
        pvs.remove("pv1");
        let s = LvSource::open(vg, "str", &pvs).unwrap();
        assert!(s.bad().overlaps(1024, 2048));
        assert!(!s.bad().overlaps(0, 1024));
        assert_eq!(s.bad().total_below(s.size()), 2 * 4096);
    }

    #[test]
    fn hostile_text() {
        let good = TEXT.as_bytes();
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        for i in 0..3000 {
            let mut v = good[..(i * 7) % good.len()].to_vec();
            if !v.is_empty() {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let p = x as usize % v.len();
                v[p] = (x >> 32) as u8;
            }
            if let Ok(t) = parse_text(&v) {
                let _ = vgs_from(&t);
            }
        }
        let deep = "a {".repeat(100);
        assert!(parse_text(deep.as_bytes()).is_err());
    }
}
