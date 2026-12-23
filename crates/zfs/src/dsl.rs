// SPDX-License-Identifier: GPL-3.0-or-later
//! The dataset and snapshot tree (DSL) in the MOS.
//!
//! Provenance: the "ZFS On-Disk Specification" (2006) chapter 4: the object
//! directory's `root_dataset` entry, `dsl_dir_phys_t` (creation time, head
//! dataset, parent, origin, child directory ZAP) and `dsl_dataset_phys_t`
//! (directory, previous snapshot, snapshot-name ZAP, creation time and
//! txg, referenced bytes, GUID, flags, and the block pointer of the object
//! set at byte 128). Hidden `$`-prefixed directories (`$MOS`, `$FREE`,
//! `$ORIGIN`) were observed with `zdb -d` on our own pools.

use std::collections::{HashMap, HashSet};

use drivesalvage_discfs::{Issue, Severity};
use serde::Serialize;

use crate::blkptr::BlkPtr;
use crate::dmu::{self, u64at, ObjSet};
use crate::pool::{BlockError, Pool};

/// A dataset or snapshot.
#[derive(Debug, Clone, Serialize)]
pub struct Dataset {
    /// Full name (`pool/fs`, `pool/fs@snap`).
    pub name: String,
    /// `filesystem`, `volume`, `snapshot`, or `unknown` when its object set
    /// cannot be read.
    pub kind: String,
    /// MOS object of its DSL directory.
    pub dir_obj: u64,
    /// MOS object of the dataset.
    pub ds_obj: u64,
    /// Txg it was created in.
    pub creation_txg: u64,
    /// Creation time, seconds since 1970.
    pub creation_time: u64,
    /// Bytes referenced.
    pub referenced_bytes: u64,
    /// Dataset GUID.
    pub guid: u64,
    /// Encrypted (listed only; never decrypted).
    pub encrypted: bool,
    /// Clone of this snapshot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// Marked inconsistent (being destroyed or received).
    pub inconsistent: bool,
    /// Its object set pointer.
    #[serde(skip)]
    pub bp: Option<BlkPtr>,
    /// Birth txg of its object set.
    pub objset_birth: u64,
    /// Why it cannot be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn bonus(pool: &mut Pool, mos: &ObjSet, obj: u64, want: u8) -> Result<(Vec<u8>, bool), BlockError> {
    let dn = pool.dnode(mos, obj)?;
    if dn.bonustype != want {
        return Err(BlockError::Invalid(format!(
            "object {obj}: bonus type {} (expected {want})",
            dn.bonustype
        )));
    }
    Ok((dn.bonus, dn.le))
}

fn dataset(pool: &mut Pool, mos: &ObjSet, obj: u64, name: String, dir_obj: u64) -> Dataset {
    let mut d = Dataset {
        name,
        kind: "unknown".into(),
        dir_obj,
        ds_obj: obj,
        creation_txg: 0,
        creation_time: 0,
        referenced_bytes: 0,
        guid: 0,
        encrypted: false,
        origin: None,
        inconsistent: false,
        bp: None,
        objset_birth: 0,
        error: None,
    };
    let (b, le) = match bonus(pool, mos, obj, dmu::ot::DSL_DATASET) {
        Ok(x) => x,
        Err(e) => {
            d.error = Some(format!("dataset object: {e}"));
            return d;
        }
    };
    d.creation_time = u64at(&b, 48, le);
    d.creation_txg = u64at(&b, 56, le);
    d.referenced_bytes = u64at(&b, 72, le);
    d.guid = u64at(&b, 112, le);
    d.inconsistent = u64at(&b, 120, le) & 1 != 0;
    if let Some(s) = b.get(128..256) {
        let bp = BlkPtr::parse(s, le);
        d.encrypted = bp.encrypted;
        d.objset_birth = bp.birth;
        if bp.is_hole() {
            d.error = Some("no object set".into());
        } else if bp.encrypted {
            d.kind = "encrypted".into();
        } else {
            match pool.objset(&bp) {
                Ok(os) => d.kind = dmu::os_type_name(os.os_type).into(),
                Err(e) => d.error = Some(format!("object set: {e}")),
            }
        }
        d.bp = Some(bp);
    }
    d
}

/// Every dataset and snapshot of the pool whose MOS is `mos`, in tree
/// order. `pool_name` names the root.
pub fn datasets(pool: &mut Pool, mos: &ObjSet, pool_name: &str) -> (Vec<Dataset>, Vec<Issue>) {
    let mut out = Vec::new();
    let mut issues = Vec::new();
    let root = match pool
        .dnode(mos, 1)
        .and_then(|d| pool.zap(&d))
        .map(|z| z.get_u64("root_dataset"))
    {
        Ok(Some(r)) => r,
        Ok(None) => {
            issues.push(Issue::new(
                Severity::Error,
                "zfs",
                None,
                "MOS has no root_dataset",
            ));
            return (out, issues);
        }
        Err(e) => {
            issues.push(Issue::new(
                Severity::Error,
                "zfs",
                None,
                format!("object directory: {e}"),
            ));
            return (out, issues);
        }
    };
    let mut seen = HashSet::new();
    let mut origins: Vec<(usize, u64)> = Vec::new();
    walk(
        pool,
        mos,
        root,
        pool_name.to_string(),
        0,
        &mut seen,
        &mut out,
        &mut origins,
        &mut issues,
    );
    let names: HashMap<u64, String> = out.iter().map(|d| (d.ds_obj, d.name.clone())).collect();
    // Origins not among the listed datasets are the hidden `$ORIGIN`
    // snapshot every file system starts from: not a clone.
    for (i, o) in origins {
        out[i].origin = names.get(&o).cloned();
    }
    (out, issues)
}

#[allow(clippy::too_many_arguments)]
fn walk(
    pool: &mut Pool,
    mos: &ObjSet,
    dir: u64,
    name: String,
    depth: u32,
    seen: &mut HashSet<u64>,
    out: &mut Vec<Dataset>,
    origins: &mut Vec<(usize, u64)>,
    issues: &mut Vec<Issue>,
) {
    if depth > 64 || !seen.insert(dir) {
        return;
    }
    let (b, le) = match bonus(pool, mos, dir, dmu::ot::DSL_DIR) {
        Ok(x) => x,
        Err(e) => {
            issues.push(Issue::new(
                Severity::Error,
                "zfs",
                None,
                format!("{name}: DSL directory unreadable: {e}"),
            ));
            return;
        }
    };
    let head = u64at(&b, 8, le);
    let origin = u64at(&b, 24, le);
    let child_zap = u64at(&b, 32, le);
    if head != 0 {
        let d = dataset(pool, mos, head, name.clone(), dir);
        let ds_bonus = bonus(pool, mos, head, dmu::ot::DSL_DATASET).ok();
        let idx = out.len();
        out.push(d);
        if origin != 0 {
            origins.push((idx, origin));
        }
        // Snapshots.
        if let Some((db, dle)) = ds_bonus {
            let snap_zap = u64at(&db, 32, dle);
            if snap_zap != 0 {
                match pool.dnode(mos, snap_zap).and_then(|z| pool.zap(&z)) {
                    Ok(z) => {
                        let mut snaps: Vec<Dataset> = z
                            .entries
                            .iter()
                            .filter_map(|e| e.ints.first().map(|&o| (e.name.clone(), o)))
                            .map(|(n, o)| {
                                let mut s = dataset(pool, mos, o, format!("{name}@{n}"), dir);
                                if s.kind != "unknown" && s.kind != "encrypted" {
                                    s.kind = "snapshot".into();
                                }
                                s
                            })
                            .collect();
                        snaps.sort_by_key(|s| s.creation_txg);
                        out.extend(snaps);
                    }
                    Err(e) => issues.push(Issue::new(
                        Severity::Warning,
                        "zfs",
                        None,
                        format!("{name}: snapshot list unreadable: {e}"),
                    )),
                }
            }
        }
    }
    if child_zap == 0 {
        return;
    }
    let z = match pool.dnode(mos, child_zap).and_then(|z| pool.zap(&z)) {
        Ok(z) => z,
        Err(e) => {
            issues.push(Issue::new(
                Severity::Error,
                "zfs",
                None,
                format!("{name}: child dataset list unreadable: {e}"),
            ));
            return;
        }
    };
    let mut kids: Vec<(String, u64)> = z
        .entries
        .iter()
        .filter(|e| !e.name.starts_with('$'))
        .filter_map(|e| e.ints.first().map(|&o| (e.name.clone(), o)))
        .collect();
    kids.sort();
    for (n, o) in kids {
        walk(
            pool,
            mos,
            o,
            format!("{name}/{n}"),
            depth + 1,
            seen,
            out,
            origins,
            issues,
        );
    }
}

/// The dataset named `name` (`fs`, `pool/fs` or `pool/fs@snap`).
pub fn find<'a>(list: &'a [Dataset], pool_name: &str, name: &str) -> Option<&'a Dataset> {
    let full = if name == pool_name
        || name.starts_with(&format!("{pool_name}/"))
        || name.starts_with(&format!("{pool_name}@"))
    {
        name.to_string()
    } else if name.starts_with('@') {
        format!("{pool_name}{name}")
    } else {
        format!("{pool_name}/{name}")
    };
    list.iter().find(|d| d.name == full)
}
