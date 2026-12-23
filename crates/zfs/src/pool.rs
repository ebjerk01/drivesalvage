// SPDX-License-Identifier: GPL-3.0-or-later
//! A pool assembled from whichever members were given: the labels, the
//! vdev tree, the uberblocks (newest first), and reading blocks through
//! their block pointers (any copy, parity rebuild, gang blocks, checksum,
//! decompression).
//!
//! Provenance: the "ZFS On-Disk Specification" (2006) chapters 1-2 (labels,
//! uberblock selection by highest valid txg, block pointers, gang blocks of
//! three block pointers with an embedded checksum) and `zpoolconcepts(7)`
//! (top-level vdevs, mirrors, RAID-Z). Member matching by GUID (`guid`,
//! `top_guid`, `vdev_children`) and pool state values were observed in
//! `zdb -l` output of our own pools. Rewind (using an older uberblock when
//! the newest does not lead to a readable MOS) follows the documented
//! behaviour of `zpool import -F` / `-T` in `zpool-import(8)`; this reader
//! never writes, so it can try every uberblock in the rings.

use std::collections::HashMap;
use std::rc::Rc;

use drivesalvage_discfs::{Issue, Severity};
use serde::Serialize;

use crate::blkptr::{BlkPtr, Dva};
use crate::checksum::{self, Check};
use crate::compress;
use crate::label::{self, Label, Uberblock};
use crate::nvlist::NvList;
use crate::vdev::{Devices, Kind, Source, Vdev};

/// Why a block could not be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "error", content = "detail", rename_all = "snake_case")]
pub enum BlockError {
    /// Encrypted (no keys are used; never decrypted).
    Encrypted,
    /// No copy could be read with a matching checksum.
    Unreadable(String),
    /// The checksum matched but the data did not decompress.
    Decompress(String),
    /// Not a valid structure.
    Invalid(String),
}

impl std::fmt::Display for BlockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BlockError::Encrypted => write!(f, "encrypted (not decrypted)"),
            BlockError::Unreadable(s) => write!(f, "unreadable: {s}"),
            BlockError::Decompress(s) => write!(f, "does not decompress: {s}"),
            BlockError::Invalid(s) => write!(f, "invalid: {s}"),
        }
    }
}

/// One member as given.
#[derive(Debug, Clone, Serialize)]
pub struct MemberInfo {
    /// Path or name as given.
    pub name: String,
    /// Bytes.
    pub size: u64,
    /// The four labels.
    pub labels: Vec<Label>,
    /// This leaf's GUID (from the newest label).
    pub guid: Option<u64>,
    /// Pool GUID.
    pub pool_guid: Option<u64>,
    /// Pool name.
    pub pool_name: Option<String>,
    /// GUID of its top-level vdev.
    pub top_guid: Option<u64>,
    /// Part of the selected pool.
    pub used: bool,
}

impl MemberInfo {
    /// The newest label with a configuration.
    pub fn best_label(&self) -> Option<&Label> {
        self.labels
            .iter()
            .filter(|l| l.config.is_some())
            .max_by_key(|l| (l.config_checksum_ok, l.txg()))
    }
}

/// How to open.
#[derive(Debug, Clone, Default)]
pub struct OpenOptions {
    /// Pool name or GUID, when the members hold more than one pool.
    pub pool: Option<String>,
    /// Without any label: treat a single member as a plain disk vdev
    /// (ashift 9) so carved structures can be read.
    pub assume_single: bool,
}

/// The pool.
pub struct Pool {
    /// Members as given.
    pub members: Vec<MemberInfo>,
    /// Readers.
    pub devs: Devices,
    /// Pool name.
    pub name: String,
    /// Pool GUID.
    pub guid: u64,
    /// State recorded in the newest label.
    pub state: Option<u64>,
    /// Newest configuration.
    pub config: Option<NvList>,
    /// Top-level vdevs by id (None: not known from any member).
    pub tops: Vec<Option<Vdev>>,
    /// Every distinct uberblock found, newest first.
    pub uberblocks: Vec<Uberblock>,
    /// The uberblock in use.
    pub active: Option<Uberblock>,
    /// Checksum salt (for salted checksums).
    pub salt: Option<[u8; 32]>,
    /// Problems found.
    pub issues: Vec<Issue>,
    cache: HashMap<(u32, u64, u64), Rc<Vec<u8>>>,
}

fn issue(sev: Severity, msg: impl Into<String>) -> Issue {
    Issue::new(sev, "zfs", None, msg)
}

impl Pool {
    /// Read the labels of every member and assemble the pool. Does not
    /// choose an uberblock yet (see [`Pool::select`]).
    pub fn open(
        sources: Vec<(String, Box<dyn Source>)>,
        opts: &OpenOptions,
    ) -> Result<Pool, String> {
        if sources.is_empty() {
            return Err("no pool members given".into());
        }
        let mut members = Vec::new();
        let mut srcs = Vec::new();
        for (name, mut s) in sources {
            let labels = label::read_labels(s.as_mut());
            let mut m = MemberInfo {
                name,
                size: s.len(),
                labels,
                guid: None,
                pool_guid: None,
                pool_name: None,
                top_guid: None,
                used: false,
            };
            if let Some(c) = m.best_label().and_then(|l| l.config.clone()) {
                m.guid = c.u64("guid");
                m.pool_guid = c.u64("pool_guid");
                m.pool_name = c.str("name").map(str::to_string);
                m.top_guid = c.u64("top_guid");
            }
            members.push(m);
            srcs.push(Some(s));
        }
        let mut issues = Vec::new();
        // Which pool.
        let mut counts: Vec<(u64, usize)> = Vec::new();
        for m in &members {
            if let Some(g) = m.pool_guid {
                match counts.iter_mut().find(|(x, _)| *x == g) {
                    Some(c) => c.1 += 1,
                    None => counts.push((g, 1)),
                }
            }
        }
        let pool_guid = match &opts.pool {
            Some(want) => members
                .iter()
                .find(|m| {
                    m.pool_name.as_deref() == Some(want.as_str())
                        || m.pool_guid.map(|g| g.to_string()).as_deref() == Some(want.as_str())
                })
                .and_then(|m| m.pool_guid)
                .ok_or_else(|| format!("no member belongs to pool '{want}'"))?,
            None => match counts.iter().max_by_key(|c| c.1) {
                Some(c) => {
                    if counts.len() > 1 {
                        issues.push(issue(
                            Severity::Warning,
                            format!(
                                "the members hold {} pools; using pool GUID {} (choose with --pool)",
                                counts.len(),
                                c.0
                            ),
                        ));
                    }
                    c.0
                }
                None if opts.assume_single && members.len() == 1 => 0,
                None => {
                    return Err(
                        "no ZFS label found on any member (all four labels unreadable); \
                         try `drivesalvage zfs scan` to look for pool structures"
                            .into(),
                    )
                }
            },
        };
        // Newest configuration of the pool.
        let mut best: Option<(&Label, usize)> = None;
        for (i, m) in members.iter().enumerate() {
            if m.pool_guid != Some(pool_guid) {
                continue;
            }
            if let Some(l) = m.best_label() {
                if best.is_none_or(|(b, _)| l.txg() > b.txg()) {
                    best = Some((l, i));
                }
            }
        }
        let config = best.and_then(|(l, _)| l.config.clone());
        let name = config
            .as_ref()
            .and_then(|c| c.str("name"))
            .unwrap_or("(unknown)")
            .to_string();
        let state = config.as_ref().and_then(|c| c.u64("state"));
        let nchildren = config
            .as_ref()
            .and_then(|c| c.u64("vdev_children"))
            .unwrap_or(1)
            .clamp(1, 1024) as usize;
        let mut tops: Vec<Option<(Vdev, u64)>> = vec![None; nchildren];
        for m in &members {
            if m.pool_guid != Some(pool_guid) {
                continue;
            }
            if let Some(l) = m.best_label() {
                if let Some(t) = l.config.as_ref().and_then(|c| c.list("vdev_tree")) {
                    let v = Vdev::from_nvlist(t, 0);
                    let id = v.id as usize;
                    if id < tops.len() && tops[id].as_ref().is_none_or(|(_, txg)| l.txg() > *txg) {
                        tops[id] = Some((v, l.txg()));
                    }
                }
            }
        }
        let mut tops: Vec<Option<Vdev>> = tops.into_iter().map(|t| t.map(|(v, _)| v)).collect();
        if pool_guid == 0 && opts.assume_single {
            tops = vec![Some(Vdev {
                kind: Kind::Leaf { member: Some(0) },
                type_name: "disk".into(),
                id: 0,
                guid: 0,
                ashift: 9,
                asize: members[0].size,
                path: None,
                children: Vec::new(),
            })];
            members[0].used = true;
            issues.push(issue(
                Severity::Warning,
                "no label on the member: assuming a single-disk pool",
            ));
        }
        for (i, m) in members.iter_mut().enumerate() {
            if m.pool_guid != Some(pool_guid) {
                if pool_guid != 0 {
                    issues.push(issue(
                        Severity::Warning,
                        format!("{}: not a member of this pool; ignored", m.name),
                    ));
                }
                continue;
            }
            let g = m.guid.unwrap_or(0);
            let found = tops.iter_mut().flatten().any(|t| t.attach(g, i));
            if found {
                m.used = true;
            } else {
                issues.push(issue(
                    Severity::Warning,
                    format!(
                        "{}: its GUID {g} is not in the pool's vdev tree; ignored",
                        m.name
                    ),
                ));
            }
        }
        for (id, t) in tops.iter().enumerate() {
            match t {
                None => issues.push(issue(
                    Severity::Error,
                    format!(
                        "top-level vdev {id}: no member of it was given; its blocks cannot be read"
                    ),
                )),
                Some(v) => {
                    for l in v.leaves() {
                        if matches!(l.kind, Kind::Leaf { member: None }) {
                            issues.push(issue(
                                Severity::Warning,
                                format!(
                                    "vdev {id}: member {} (GUID {}) is missing",
                                    l.path.as_deref().unwrap_or("?"),
                                    l.guid
                                ),
                            ));
                        }
                    }
                }
            }
        }
        if state == Some(2) {
            issues.push(issue(
                Severity::Info,
                "the pool was destroyed (zpool destroy); its data is still read",
            ));
        }
        // Uberblocks of every used member, distinct by (txg, root pointer).
        let mut ubs: Vec<Uberblock> = Vec::new();
        for m in members.iter().filter(|m| m.used) {
            for l in &m.labels {
                for u in &l.uberblocks {
                    if !ubs
                        .iter()
                        .any(|x| x.txg == u.txg && x.rootbp.checksum == u.rootbp.checksum)
                    {
                        ubs.push(u.clone());
                    }
                }
            }
        }
        ubs.sort_by(|a, b| {
            b.txg
                .cmp(&a.txg)
                .then(b.checksum_ok.cmp(&a.checksum_ok))
                .then(b.timestamp.cmp(&a.timestamp))
        });
        Ok(Pool {
            members,
            devs: Devices {
                members: srcs,
                stats: Default::default(),
            },
            name,
            guid: pool_guid,
            state,
            config,
            tops,
            uberblocks: ubs,
            active: None,
            salt: None,
            issues,
            cache: HashMap::new(),
        })
    }

    /// Choose the uberblock: `txg` exactly, or the newest whose MOS reads.
    pub fn select(&mut self, txg: Option<u64>) -> Result<(), String> {
        let cands: Vec<Uberblock> = match txg {
            Some(t) => self
                .uberblocks
                .iter()
                .filter(|u| u.txg == t)
                .cloned()
                .collect(),
            None => self
                .uberblocks
                .iter()
                .filter(|u| u.checksum_ok)
                .cloned()
                .collect(),
        };
        if cands.is_empty() {
            let have: Vec<String> = self
                .uberblocks
                .iter()
                .take(40)
                .map(|u| u.txg.to_string())
                .collect();
            return Err(match txg {
                Some(t) => format!(
                    "no uberblock with txg {t}; the labels hold txgs {}",
                    if have.is_empty() {
                        "none".into()
                    } else {
                        have.join(", ")
                    }
                ),
                None => "no valid uberblock in any label".into(),
            });
        }
        let newest = cands[0].txg;
        let mut why = Vec::new();
        for u in cands {
            match self.try_mos(&u) {
                Ok(()) => {
                    if (u.txg != newest || !why.is_empty())
                        && !self.issues.iter().any(|i| i.message.starts_with("rewound"))
                    {
                        self.issues.push(issue(
                            Severity::Warning,
                            format!(
                                "rewound to txg {} (newer uberblocks unusable: {})",
                                u.txg,
                                why.join("; ")
                            ),
                        ));
                    }
                    if !u.checksum_ok {
                        self.issues.push(issue(
                            Severity::Warning,
                            format!(
                                "uberblock of txg {} has a bad checksum; used as asked",
                                u.txg
                            ),
                        ));
                    }
                    self.active = Some(u);
                    return Ok(());
                }
                Err(e) => why.push(format!("txg {}: {e}", u.txg)),
            }
        }
        Err(format!(
            "no uberblock leads to a readable MOS: {}",
            why.join("; ")
        ))
    }

    fn try_mos(&mut self, u: &Uberblock) -> Result<(), String> {
        let os = self.objset(&u.rootbp).map_err(|e| format!("MOS {e}"))?;
        let dir = self
            .dnode(&os, 1)
            .map_err(|e| format!("object directory {e}"))?;
        let zap = self
            .zap(&dir)
            .map_err(|e| format!("object directory {e}"))?;
        if let Some(e) = zap
            .entries
            .iter()
            .find(|e| e.name == "org.illumos:checksum_salt")
        {
            if e.raw.len() >= 32 {
                let mut s = [0u8; 32];
                s.copy_from_slice(&e.raw[..32]);
                self.salt = Some(s);
            }
        }
        if zap.get_u64("root_dataset").is_none() {
            return Err("object directory has no root_dataset".into());
        }
        Ok(())
    }

    /// The MOS of the active uberblock.
    pub fn mos(&mut self) -> Result<crate::dmu::ObjSet, String> {
        let u = self.active.clone().ok_or("no uberblock selected")?;
        self.objset(&u.rootbp).map_err(|e| format!("MOS {e}"))
    }

    /// Sum of the GUIDs of the whole vdev tree (root = pool GUID, top-level
    /// and leaf vdevs), compared with the uberblock's guid sum; `None` when
    /// a top-level vdev is unknown.
    pub fn leaf_guid_sum(&self) -> Option<u64> {
        fn add(v: &Vdev, s: &mut u64) {
            *s = s.wrapping_add(v.guid);
            for c in &v.children {
                add(c, s);
            }
        }
        let mut s = self.guid;
        for t in &self.tops {
            add(t.as_ref()?, &mut s);
        }
        Some(s)
    }

    fn read_dva(
        &mut self,
        dva: &Dva,
        psize: u64,
        verify: crate::vdev::Verify,
    ) -> Result<Vec<u8>, String> {
        let top = self
            .tops
            .get(dva.vdev as usize)
            .and_then(Option::as_ref)
            .ok_or_else(|| format!("top-level vdev {} is not available", dva.vdev))?;
        self.devs.read(top, dva.offset, psize, verify)
    }

    fn ashift_of(&self, vdev: u32) -> u8 {
        self.tops
            .get(vdev as usize)
            .and_then(Option::as_ref)
            .map_or(9, |v| v.ashift)
    }

    /// The physical bytes of a gang block: its members' data, concatenated.
    fn read_gang(&mut self, dva: &Dva, bp: &BlkPtr, depth: u32) -> Result<Vec<u8>, String> {
        if depth > 4 {
            return Err("gang blocks nested too deeply".into());
        }
        let mut sizes = vec![512u64];
        let a = 1u64 << self.ashift_of(dva.vdev);
        if a > 512 {
            sizes.push(a);
        }
        let mut hdr = None;
        let mut errs = Vec::new();
        for sz in sizes {
            match self.read_dva(dva, sz, &|b| checksum::trailer_order(b).is_some()) {
                Ok(h) => {
                    hdr = Some(h);
                    break;
                }
                Err(e) => errs.push(e),
            }
        }
        let hdr = hdr.ok_or_else(|| format!("gang header: {}", errs.join("; ")))?;
        let le = checksum::trailer_order(&hdr).unwrap_or(true);
        let n = (hdr.len() - 40) / 128;
        let mut out = Vec::with_capacity(bp.psize as usize);
        for i in 0..n {
            let child = BlkPtr::parse(&hdr[i * 128..i * 128 + 128], le);
            if child.is_hole() {
                continue;
            }
            let data = self.read_physical(&child, depth + 1)?;
            out.extend_from_slice(&data);
            if out.len() as u64 >= bp.psize {
                break;
            }
        }
        out.truncate(bp.psize as usize);
        Ok(out)
    }

    /// The verified physical (still compressed) bytes of a block.
    fn read_physical(&mut self, bp: &BlkPtr, depth: u32) -> Result<Vec<u8>, String> {
        let salt = self.salt;
        let check = |b: &[u8]| checksum::verify(bp.cksum, b, bp.le, &bp.checksum, salt.as_ref());
        let mut errs = Vec::new();
        for dva in bp.dva.iter().filter(|d| !d.is_empty()) {
            if dva.gang {
                match self.read_gang(dva, bp, depth) {
                    Ok(b) if check(&b) != Check::Bad => return Ok(b),
                    Ok(_) => errs.push(format!("{dva}: gang block checksum mismatch")),
                    Err(e) => errs.push(format!("{dva}: {e}")),
                }
                continue;
            }
            match self.read_dva(dva, bp.psize, &|b| check(b) != Check::Bad) {
                Ok(b) => {
                    if !errs.is_empty() {
                        self.devs.stats.repaired += 1;
                    }
                    return Ok(b);
                }
                Err(e) => errs.push(format!("{dva}: {e}")),
            }
        }
        if errs.is_empty() {
            errs.push("no address".into());
        }
        Err(errs.join("; "))
    }

    /// Read the logical bytes of a block (holes read as zeros).
    pub fn read_bp(&mut self, bp: &BlkPtr) -> Result<Vec<u8>, BlockError> {
        self.read_bp_cached(bp, false).map(|r| (*r).clone())
    }

    /// Read a block, keeping metadata blocks in a small cache.
    pub fn read_bp_cached(&mut self, bp: &BlkPtr, keep: bool) -> Result<Rc<Vec<u8>>, BlockError> {
        let lsize = usize::try_from(bp.lsize).unwrap_or(usize::MAX);
        if lsize > 16 << 20 {
            return Err(BlockError::Invalid(format!(
                "logical size {} too large",
                bp.lsize
            )));
        }
        if bp.is_hole() {
            return Ok(Rc::new(vec![0; lsize]));
        }
        if bp.embedded {
            if bp.cksum != 0 {
                return Err(BlockError::Invalid(format!(
                    "embedded data type {}",
                    bp.cksum
                )));
            }
            return compress::decompress(bp.comp, &bp.payload, lsize)
                .map(Rc::new)
                .map_err(BlockError::Decompress);
        }
        if bp.encrypted {
            return Err(BlockError::Encrypted);
        }
        let key = (bp.dva[0].vdev, bp.dva[0].offset, bp.birth);
        if let Some(b) = self.cache.get(&key) {
            return Ok(b.clone());
        }
        let phys = match self.read_physical(bp, 0) {
            Ok(p) => p,
            Err(e) => {
                self.devs.stats.failed += 1;
                return Err(BlockError::Unreadable(e));
            }
        };
        self.devs.stats.blocks += 1;
        if matches!(bp.cksum, 2 | 10 | 12 | 13) {
            self.devs.stats.unverified += 1;
        }
        let data =
            Rc::new(compress::decompress(bp.comp, &phys, lsize).map_err(BlockError::Decompress)?);
        if keep {
            if self.cache.len() > 512 {
                self.cache.clear();
            }
            self.cache.insert(key, data.clone());
        }
        Ok(data)
    }
}
