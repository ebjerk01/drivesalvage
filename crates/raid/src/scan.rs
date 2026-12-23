// SPDX-License-Identifier: GPL-3.0-or-later
//! Finding and assembling what the members hold: md superblocks and LVM2
//! labels on each member and on each partition of it, md arrays assembled
//! from their superblocks, and LVM volume groups on members, partitions and
//! assembled arrays.
//!
//! Assembly from metadata follows the md(4) rules: members of one array share
//! its UUID; each active member's role is its slot; a member whose event count
//! is lower than the newest is stale (it missed writes) and is left out unless
//! asked for, so its slot is rebuilt from parity instead.
//!
//! Provenance: original code over [`crate::md`], [`crate::lvm`],
//! [`crate::array`] and the partition reader of `drivesalvage-diskfs`.

use std::collections::BTreeMap;
use std::sync::Arc;

use drivesalvage_discfs::{ByteRange, DiscImage};
use drivesalvage_diskfs::partition;
use serde::Serialize;

use crate::array::{Array, ArrayState};
use crate::geometry::{Geometry, LayoutSpec, Level};
use crate::lvm::{self, LvSource, PvLabel, PvMap, Vg};
use crate::md::{self, MdSuper, Role};
use crate::source::{Masked, Reader, Shared, Source, Window};

/// A place that may hold a member: a whole input, or a partition of one.
#[derive(Clone)]
pub struct Candidate {
    /// The bytes.
    pub source: Shared,
    /// For reports: `a.img`, `a.img partition 2`, `md dstest1`.
    pub label: String,
    /// md superblocks found.
    pub md: Vec<MdSuper>,
    /// LVM label found.
    pub lvm: Option<PvLabel>,
}

/// How the candidate list is built.
#[derive(Debug, Clone, Copy, Default)]
pub struct ScanOptions {
    /// Use stale members (lower event count) too.
    pub include_stale: bool,
    /// Read the volume groups as this metadata sequence number had them.
    pub seqno: Option<u64>,
    /// List every metadata copy still on the PVs.
    pub history: bool,
}

fn probe(source: Shared, label: String) -> Candidate {
    let md = md::examine(source.as_ref());
    let lvm = lvm::label(source.as_ref());
    Candidate {
        source,
        label,
        md,
        lvm,
    }
}

/// The candidates of one source: itself, and when it holds neither md nor
/// LVM metadata, each partition of its partition table.
pub fn candidates_of(source: Shared, label: &str) -> Vec<Candidate> {
    let whole = probe(source.clone(), label.to_string());
    if !whole.md.is_empty() || whole.lvm.is_some() {
        return vec![whole];
    }
    let mut out = vec![whole];
    let bad = source.bad().clone();
    if let Ok(mut img) = DiscImage::new(Reader::new(source.clone()), 0, bad) {
        let t = partition::read(&mut img);
        if t.scheme == "mbr" || t.scheme == "gpt" {
            for p in t.partitions.iter().filter(|p| p.length > 0).take(128) {
                let name = format!("{label} partition {}", p.number);
                let w: Shared = Arc::new(Window::new(
                    source.clone(),
                    p.offset,
                    p.length,
                    name.clone(),
                ));
                let c = probe(w, name);
                if !c.md.is_empty() || c.lvm.is_some() {
                    out.push(c);
                }
            }
        }
    }
    out
}

/// One md array found.
#[derive(Debug, Clone, Serialize)]
pub struct MdSet {
    /// Array UUID.
    pub uuid: String,
    /// Name (1.x).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// Superblock version.
    pub version: String,
    /// Level and layout.
    pub level: String,
    /// Chunk bytes.
    pub chunk: u64,
    /// Slots.
    pub raid_disks: u32,
    /// Newest event count.
    pub events: u64,
    /// Candidate index per slot (`None` missing).
    pub slots: Vec<Option<usize>>,
    /// Candidate labels per slot.
    pub slot_labels: Vec<Option<String>>,
    /// Stale members left out: (candidate, its events).
    pub stale: Vec<(String, u64)>,
    /// Spares and faulty members.
    pub others: Vec<String>,
    /// The array state once assembled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<ArrayState>,
    /// Bytes of the array.
    pub size: u64,
    /// Why it could not be assembled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Observations.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// Groups candidates into md arrays.
pub fn md_sets(c: &[Candidate], include_stale: bool) -> Vec<MdSet> {
    let mut groups: BTreeMap<String, Vec<(usize, &MdSuper)>> = BTreeMap::new();
    for (i, cand) in c.iter().enumerate() {
        // Prefer 1.x over a leftover 0.90 block when both are present.
        if let Some(sb) = cand
            .md
            .iter()
            .find(|s| s.version != "0.90")
            .or_else(|| cand.md.first())
        {
            groups
                .entry(sb.array_uuid.clone())
                .or_default()
                .push((i, sb));
        }
    }
    let mut out = Vec::new();
    for (uuid, mut v) in groups {
        v.sort_by_key(|x| std::cmp::Reverse(x.1.events));
        let newest = v[0].1;
        let raid_disks = newest.raid_disks.min(256);
        let mut slots: Vec<Option<usize>> = vec![None; raid_disks as usize];
        let mut stale = Vec::new();
        let mut others = Vec::new();
        let mut notes = Vec::new();
        for &(i, sb) in &v {
            match sb.role {
                Role::Active(s) if (s as usize) < slots.len() => {
                    if sb.events < newest.events && !include_stale {
                        stale.push((c[i].label.clone(), sb.events));
                        continue;
                    }
                    if sb.events < newest.events {
                        notes.push(format!(
                            "{} is stale (events {} < {}) and used anyway",
                            c[i].label, sb.events, newest.events
                        ));
                    }
                    if slots[s as usize].is_none() {
                        slots[s as usize] = Some(i);
                    } else {
                        notes.push(format!(
                            "{} claims slot {s}, already taken; left out",
                            c[i].label
                        ));
                    }
                }
                Role::Active(s) => notes.push(format!(
                    "{} claims slot {s} of {raid_disks}; left out",
                    c[i].label
                )),
                Role::Spare => others.push(format!("{} (spare)", c[i].label)),
                Role::Faulty => others.push(format!("{} (faulty)", c[i].label)),
                Role::Journal => others.push(format!("{} (journal)", c[i].label)),
            }
            if !sb.checksum_ok {
                notes.push(format!(
                    "{}: superblock checksum does not match",
                    c[i].label
                ));
            }
            for n in &sb.notes {
                notes.push(format!("{}: {n}", c[i].label));
            }
        }
        notes.dedup();
        let slot_labels = slots
            .iter()
            .map(|s| s.map(|i| c[i].label.clone()))
            .collect();
        out.push(MdSet {
            uuid,
            name: newest.name.clone(),
            version: newest.version.clone(),
            level: newest.level_name(),
            chunk: newest.chunk,
            raid_disks,
            events: newest.events,
            slots,
            slot_labels,
            stale,
            others,
            state: None,
            size: 0,
            error: None,
            notes,
        });
    }
    out
}

/// The newest superblock of a set (from its first present member).
fn newest<'a>(c: &'a [Candidate], set: &MdSet) -> Option<&'a MdSuper> {
    set.slots
        .iter()
        .flatten()
        .filter_map(|&i| c[i].md.iter().find(|s| s.array_uuid == set.uuid))
        .max_by_key(|s| s.events)
}

/// Assembles an md set.
pub fn assemble_set(c: &[Candidate], set: &MdSet) -> Result<Array, String> {
    let sb = newest(c, set).ok_or("no member of the array is present")?;
    let level = Level::from_md(sb.level, sb.layout)?;
    let n = set.slots.len();
    let mut offsets = Vec::with_capacity(n);
    let mut sizes = Vec::with_capacity(n);
    let mut members = Vec::with_capacity(n);
    for slot in &set.slots {
        let mine = slot.and_then(|i| c[i].md.iter().find(|s| s.array_uuid == set.uuid));
        let s = mine.unwrap_or(sb);
        offsets.push(s.data_offset);
        let used = if s.used_size > 0 {
            s.used_size
        } else {
            s.data_size
        };
        sizes.push(used);
        let mut src = slot.map(|i| c[i].source.clone());
        if let (Some(m), Some(r)) = (&src, mine.and_then(|s| s.recovery_offset)) {
            if r < used {
                // Past the rebuild point this member holds nothing valid.
                let from = s.data_offset.saturating_add(r);
                src = Some(
                    Arc::new(Masked::new(m.clone(), [ByteRange::new(from, u64::MAX)])) as Shared,
                );
            }
        }
        members.push(src);
    }
    if matches!(level, Level::Raid0) || level.chunked() {
        // Every member contributes the same number of whole chunks.
        // (md RAID-0 over members of different sizes uses zones; only the
        // first zone, the smallest member's size on all, is read.)
        let min = sizes.iter().copied().min().unwrap_or(0);
        sizes.fill(min);
    }
    let geo = Geometry {
        level,
        chunk: if level.chunked() { sb.chunk } else { 0 },
        offsets,
        sizes,
    };
    let name = if set.name.is_empty() {
        format!("md {}", set.uuid)
    } else {
        format!("md {}", set.name)
    };
    Array::new(geo, members, &name)
}

/// Assembles members by hand: `spec` and the inputs in command-line order.
pub fn assemble_spec(inputs: &[Shared], spec: &LayoutSpec) -> Result<Array, String> {
    let order: Vec<Option<usize>> = spec
        .order
        .clone()
        .unwrap_or_else(|| (0..inputs.len()).map(Some).collect());
    for i in order.iter().flatten() {
        if *i >= inputs.len() {
            return Err(format!(
                "order names member {i}, but only {} were given (numbered from 0)",
                inputs.len()
            ));
        }
    }
    let off = spec.offset.unwrap_or(0);
    let members: Vec<Option<Shared>> = order.iter().map(|o| o.map(|i| inputs[i].clone())).collect();
    let present_min = members
        .iter()
        .flatten()
        .map(|m| m.size().saturating_sub(off))
        .min()
        .unwrap_or(0);
    let sizes: Vec<u64> = match (spec.size, spec.level) {
        (Some(s), _) => vec![s; members.len()],
        (None, Level::Linear) => members
            .iter()
            .map(|m| m.as_ref().map_or(0, |m| m.size().saturating_sub(off)))
            .collect(),
        (None, _) => vec![present_min; members.len()],
    };
    let geo = Geometry {
        level: spec.level,
        chunk: if spec.level.chunked() {
            spec.chunk.unwrap_or(512 << 10)
        } else {
            0
        },
        offsets: vec![off; members.len()],
        sizes,
    };
    Array::new(geo, members, &format!("array {spec}"))
}

/// One volume group found.
#[derive(Clone, Serialize)]
pub struct VgSet {
    /// The metadata copy used.
    pub vg: Vg,
    /// PV key -> where it was found.
    pub found: BTreeMap<String, String>,
    /// PV keys not found.
    pub missing: Vec<String>,
    /// Every metadata copy seen: (seqno, description, written).
    pub copies: Vec<(u64, String, Option<i64>)>,
    /// PV sources by key.
    #[serde(skip)]
    pub pvs: PvMap,
}

impl std::fmt::Debug for VgSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VgSet").field("vg", &self.vg.name).finish()
    }
}

impl VgSet {
    /// Opens an LV.
    pub fn open_lv(&self, name: &str) -> Result<LvSource, String> {
        LvSource::open(&self.vg, name, &self.pvs)
    }
}

/// The volume groups on the candidates with an LVM label.
pub fn vg_sets(c: &[Candidate], opts: ScanOptions) -> Vec<VgSet> {
    // (vg id) -> copies, with the candidate they were read from.
    let mut copies: BTreeMap<String, Vec<Vg>> = BTreeMap::new();
    let mut uuid_at: BTreeMap<String, usize> = BTreeMap::new();
    for (i, cand) in c.iter().enumerate() {
        let Some(l) = &cand.lvm else { continue };
        uuid_at.entry(l.uuid.clone()).or_insert(i);
        let vgs = if opts.history || opts.seqno.is_some() {
            lvm::history(cand.source.as_ref(), l)
        } else {
            lvm::current(cand.source.as_ref(), l)
        };
        for vg in vgs {
            copies.entry(vg.id.clone()).or_default().push(vg);
        }
    }
    let mut out = Vec::new();
    for (_, mut v) in copies {
        v.sort_by_key(|x| std::cmp::Reverse(x.seqno));
        let mut seen: Vec<(u64, String, Option<i64>)> = Vec::new();
        for x in &v {
            if !seen.iter().any(|s| s.0 == x.seqno) {
                seen.push((x.seqno, x.description.clone(), x.written));
            }
        }
        let chosen = match opts.seqno {
            Some(q) => match v.iter().find(|x| x.seqno == q) {
                Some(x) => x.clone(),
                None => continue,
            },
            None => v[0].clone(),
        };
        let mut vg = chosen;
        let mut found = BTreeMap::new();
        let mut missing = Vec::new();
        let mut pvs = PvMap::new();
        for pv in &mut vg.pvs {
            match uuid_at.get(&pv.id) {
                Some(&i) => {
                    pv.found = Some(i);
                    found.insert(pv.key.clone(), c[i].label.clone());
                    pvs.insert(pv.key.clone(), c[i].source.clone());
                }
                None => missing.push(pv.key.clone()),
            }
        }
        out.push(VgSet {
            vg,
            found,
            missing,
            copies: seen,
            pvs,
        });
    }
    out
}

/// Everything found on a set of inputs.
pub struct Scan {
    /// Candidates: inputs, their partitions, assembled arrays (and their
    /// partitions).
    pub candidates: Vec<Candidate>,
    /// md arrays, with their assembled form when it worked.
    pub md: Vec<(MdSet, Option<Arc<Array>>)>,
    /// Volume groups.
    pub vgs: Vec<VgSet>,
}

/// Scans `inputs` (name, source): md arrays are assembled, then LVM is looked
/// for on everything (inputs, partitions, arrays).
pub fn scan(inputs: &[(String, Shared)], opts: ScanOptions) -> Scan {
    let mut cands = Vec::new();
    for (name, s) in inputs {
        cands.extend(candidates_of(s.clone(), name));
    }
    let mut md = Vec::new();
    for mut set in md_sets(&cands, opts.include_stale) {
        match assemble_set(&cands, &set) {
            Ok(a) => {
                set.state = Some(a.state());
                set.size = a.size();
                set.notes.extend(a.notes().iter().cloned());
                md.push((set, Some(Arc::new(a))));
            }
            Err(e) => {
                set.error = Some(e);
                md.push((set, None));
            }
        }
    }
    // Arrays (and partitions on them) may hold LVM or further md.
    let mut more = Vec::new();
    for (set, a) in &md {
        if let Some(a) = a {
            let label = if set.name.is_empty() {
                format!("md {}", set.uuid)
            } else {
                format!("md {}", set.name)
            };
            more.extend(candidates_of(a.clone() as Shared, &label));
        }
    }
    cands.extend(more);
    let vgs = vg_sets(&cands, opts);
    Scan {
        candidates: cands,
        md,
        vgs,
    }
}
