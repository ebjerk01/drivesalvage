// SPDX-License-Identifier: GPL-3.0-or-later
//! btrfs: a read-only, damage-aware reader with deleted-file recovery.
//!
//! [`analyze`] picks the newest valid superblock copy (64 KiB, 64 MiB,
//! 256 GiB), maps logical addresses through the system chunks and the chunk
//! tree, reads the tree of tree roots (falling back to the four backup roots
//! in the superblock when the newest is damaged), and lists every file tree:
//! the top level, subvolumes and snapshots where their parent names them,
//! and subvolumes nothing names under `/subvolumes-unlinked`. Every tree
//! block is verified (checksum, address, owner UUID, generation) and read
//! from the next copy (DUP, RAID1) when one is bad. File data is located on
//! the image, choosing the copy whose bytes were rescued; compressed extents
//! (zlib, LZO, zstd) are checked against the data checksums, decompressed in
//! memory and extracted from there. With [`BtrfsOptions::verify_data`] the
//! data checksums of uncompressed extents are checked too (this reads every
//! file). With [`FsOptions::deleted`], deleted files come back from older
//! tree roots and from old tree blocks still in the metadata chunks; see
//! [`deleted`] and `docs/diskfs/btrfs.md`.
//!
//! Several devices: [`analyze_devices`] takes the other members of a
//! multi-device volume (RAID1, RAID10, RAID0, single spread over devices);
//! extents refer to the first image, data found only on another member is
//! read into memory. RAID5/RAID6 chunks are not read.
//!
//! Provenance: written from the btrfs documentation (btrfs-progs
//! `Documentation/`: "On-disk Format", "dev-btrfs-design", "Compression",
//! "Checksumming", `mkfs.btrfs(8)`; read 2026-12-23), the archived btrfs
//! wiki page "Data Structures", and the kernel's LZO stream description.
//! Tested against images made by btrfs-progs 6.17 (`mkfs.btrfs --rootdir`,
//! `btrfs inspect-internal dump-tree/dump-super` as black boxes) and by the
//! Linux 7.0 kernel (loop-mounted images). No btrfs implementation (Linux
//! fs/btrfs, btrfs-progs sources, GRUB, U-Boot, WinBtrfs) was read.

mod chunks;
mod csum;
mod decomp;
pub mod deleted;
mod items;
mod sb;
mod tree;
mod util;
mod walk;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek};

use drivesalvage_discfs::{DiscImage, Issue, Severity, Summary};

use crate::ext::util::name_text;
use crate::{empty_report, FsKind, FsOptions, FsReport};

use items::*;
use sb::{SbFrom, Super};
use tree::Vol;
use util::{uuid_text, Key};
use walk::{Root, Walker};

pub use walk::{LOST_DIR, UNLINKED_SUBVOLS};

/// btrfs-specific options.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BtrfsOptions {
    /// Also list deleted files (older tree roots and old tree blocks).
    pub deleted: bool,
    /// Check the data checksums of uncompressed extents (reads all file
    /// data). Compressed extents are always checked.
    pub verify_data: bool,
    /// With `deleted`: do not scan the metadata chunks for old tree blocks
    /// (only the backup roots are used; much faster on big volumes).
    pub no_metadata_scan: bool,
}

/// Whether byte 0 of `img` starts a btrfs volume (any superblock copy
/// with a valid checksum).
pub fn probe<R: Read + Seek>(img: &mut DiscImage<R>) -> bool {
    sb::read_all(img).iter().any(|s| s.csum_ok)
}

/// Whether the primary superblock (64 KiB) is valid, not only a copy.
pub(crate) fn probe_primary<R: Read + Seek>(img: &mut DiscImage<R>) -> bool {
    sb::read_all(img)
        .iter()
        .any(|s| s.csum_ok && s.pos == sb::SB_OFFSETS[0])
}

/// Read the volume.
pub fn analyze<R: Read + Seek>(img: &mut DiscImage<R>, opts: FsOptions) -> FsReport {
    analyze_devices(
        img,
        Vec::new(),
        BtrfsOptions {
            deleted: opts.deleted,
            ..BtrfsOptions::default()
        },
    )
}

fn err_report(msg: impl Into<String>) -> FsReport {
    empty_report(
        FsKind::Btrfs,
        vec![Issue::new(Severity::Error, "btrfs", None, msg)],
    )
}

/// Read a volume from its first device `img` and the other members
/// `others` (in any order; members of other volumes are ignored).
pub fn analyze_devices<'a, R: Read + Seek>(
    img: &'a mut DiscImage<R>,
    others: Vec<&'a mut DiscImage<R>>,
    o: BtrfsOptions,
) -> FsReport {
    let all = sb::read_all(img);
    let Some((sb, from)) = sb::pick(&all) else {
        return err_report(if all.is_empty() {
            "no btrfs superblock (at 64 KiB, 64 MiB or 256 GiB)"
        } else {
            "no btrfs superblock copy with a valid checksum"
        });
    };
    let mut issues = Vec::new();
    match from {
        SbFrom::Primary => {}
        SbFrom::Copy { pos, primary_bad } => issues.push(Issue::new(
            Severity::Warning,
            "btrfs",
            None,
            if primary_bad {
                format!(
                    "the primary superblock is unreadable or invalid; using the copy at byte {pos}"
                )
            } else {
                format!("a superblock copy (byte {pos}) is newer than the primary; using it")
            },
        )),
    }
    let mut devs: Vec<(u64, &'a mut DiscImage<R>)> = vec![(sb.devid, img)];
    for m in others {
        let ms = sb::read_all(m);
        match sb::pick(&ms) {
            Some((s, _)) if s.fsid == sb.fsid && !devs.iter().any(|d| d.0 == s.devid) => {
                devs.push((s.devid, m));
            }
            Some((s, _)) if s.fsid == sb.fsid => issues.push(Issue::new(
                Severity::Warning,
                "btrfs",
                None,
                format!("device {} was given twice; the second is ignored", s.devid),
            )),
            _ => issues.push(Issue::new(
                Severity::Warning,
                "btrfs",
                None,
                "an extra image is not a member of this btrfs volume; ignored",
            )),
        }
    }
    let ndev = devs.len();
    let mut rep = empty_report(FsKind::Btrfs, Vec::new());
    fill_details(&mut rep, &sb, from, ndev);
    if sb.incompat & sb::INCOMPAT_UNREADABLE != 0 {
        issues.push(Issue::new(
            Severity::Error,
            "btrfs",
            None,
            format!(
                "the volume uses features drivesalvage does not read ({}); files are not listed",
                sb.feature_names().join(", ")
            ),
        ));
        rep.issues = issues;
        return rep;
    }
    if (ndev as u64) < sb.num_devices {
        issues.push(Issue::new(
            Severity::Warning,
            "btrfs",
            None,
            format!(
                "the volume has {} devices and {ndev} {} given: data and metadata only on the missing ones cannot be read (copies in RAID1/RAID10 still can)",
                sb.num_devices,
                if ndev == 1 { "was" } else { "were" }
            ),
        ));
    }
    if sb.log_root != 0 {
        issues.push(Issue::new(
            Severity::Info,
            "btrfs",
            None,
            "the volume has a log tree (fsync'd changes not yet committed); they are not replayed, so the newest few seconds of writes may be missing",
        ));
    }
    let mut vol = Vol::new(devs, sb.clone());
    vol.issues = issues;

    // Chunk tree, with the backup roots' chunk trees as fallbacks.
    let mut chunk_roots = vec![(sb.chunk_root, sb.chunk_root_level, sb.chunk_root_generation)];
    for b in sorted_backups(&sb) {
        chunk_roots.push((b.chunk_root, b.chunk_root_level, b.chunk_root_gen));
    }
    let mut chunk_ok = false;
    let mut first_err = None;
    for (k, (root, level, gen)) in dedup(chunk_roots).into_iter().enumerate() {
        match vol.load_chunk_tree(root, level) {
            Ok(_) => {
                if k > 0 {
                    vol.issue(Severity::Warning, format!("the chunk tree is damaged; using an older copy from a backup root (generation {gen})"));
                }
                chunk_ok = true;
                break;
            }
            Err(e) => {
                first_err.get_or_insert(e);
            }
        }
    }
    if !chunk_ok {
        vol.issue(
            Severity::Error,
            format!(
                "chunk tree unreadable ({}); only the system chunks are known, most data cannot be located",
                first_err.unwrap_or_default()
            ),
        );
    }
    profiles(&vol, &mut rep);

    // Tree of tree roots, newest first, then the backup roots.
    let mut tree_roots = vec![(sb.root, sb.root_level, sb.generation)];
    for b in sorted_backups(&sb) {
        tree_roots.push((b.tree_root, b.tree_root_level, b.tree_root_gen));
    }
    let mut picked = None;
    let mut why = Vec::new();
    for (k, (root, level, gen)) in dedup(tree_roots).into_iter().enumerate() {
        let (roots, errs, default) = load_roots(&mut vol, root, level);
        if roots.contains_key(&FS_TREE) {
            if k > 0 {
                vol.issue(
                    Severity::Warning,
                    format!(
                        "the newest tree of tree roots is damaged ({}); using the backup root of generation {gen}: changes after it are not listed",
                        why.join("; ")
                    ),
                );
            }
            for e in errs {
                vol.issue(Severity::Warning, format!("root tree: {e}"));
            }
            picked = Some((roots, default, gen));
            break;
        }
        why.push(
            errs.first()
                .cloned()
                .unwrap_or_else(|| format!("no file tree in the root tree of generation {gen}")),
        );
    }
    let Some((roots, default, gen)) = picked else {
        vol.issue(
            Severity::Error,
            format!(
                "no readable tree of tree roots (newest or backups): {}",
                why.join("; ")
            ),
        );
        rep.issues = take_issues(&mut vol);
        return rep;
    };
    rep.details
        .insert("tree_root_generation".into(), gen.to_string());
    let subvols: Vec<String> = roots
        .iter()
        .filter(|(id, _)| **id != FS_TREE && is_fs_tree(**id))
        .map(|(id, r)| {
            let mut s = format!("{id}");
            if let Some(n) = &r.name {
                s.push_str(&format!(" {n}"));
            }
            if r.item.parent_uuid != [0; 16] {
                s.push_str(" (snapshot)");
            }
            if r.item.readonly() {
                s.push_str(" (read-only)");
            }
            if r.item.refs == 0 {
                s.push_str(" (being deleted)");
            }
            s
        })
        .collect();
    if !subvols.is_empty() {
        rep.details.insert("subvolumes".into(), subvols.join(", "));
    }
    if let Some(d) = default {
        if d != FS_TREE {
            rep.details
                .insert("default_subvolume".into(), d.to_string());
        }
    }

    let mut w = Walker::new(&mut vol, roots, o.verify_data);
    w.want_deleted = o.deleted;
    w.run();
    if o.verify_data {
        w.details.insert(
            "data_checksums".into(),
            format!(
                "{} sectors checked, {} mismatched",
                w.csum_checked_sectors, w.csum_bad_sectors
            ),
        );
    }
    if w.from_other_copy > 0 {
        w.details.insert(
            "data_from_second_copy".into(),
            w.from_other_copy.to_string(),
        );
    }
    let mut entries = std::mem::take(&mut w.entries);
    if o.deleted {
        let del = deleted::recover(&mut w, !o.no_metadata_scan);
        rep.details
            .insert("deleted_found".into(), del.entries.len().to_string());
        rep.details.append(&mut del.details.clone());
        rep.deleted = del.entries;
    }
    rep.details.append(&mut w.details);
    drop(w);
    if vol.nodes_from_copy > 0 {
        rep.details.insert(
            "tree_blocks_from_second_copy".into(),
            vol.nodes_from_copy.to_string(),
        );
    }
    if vol.nodes_bad > 0 {
        vol.issue(
            Severity::Warning,
            format!("{} tree block(s) unreadable in every copy", vol.nodes_bad),
        );
    }
    entries.retain(|e| !e.components.is_empty());
    rep.summary = Summary::of(&entries);
    rep.entries = entries;
    rep.issues = take_issues(&mut vol);
    rep
}

fn take_issues<R>(vol: &mut Vol<'_, R>) -> Vec<Issue> {
    let mut v = std::mem::take(&mut vol.issues);
    v.sort_by_key(|a| std::cmp::Reverse(a.severity));
    v
}

fn sorted_backups(sb: &Super) -> Vec<sb::Backup> {
    let mut b: Vec<sb::Backup> = sb
        .backups
        .iter()
        .copied()
        .filter(|b| b.tree_root != 0 && b.tree_root_gen <= sb.generation)
        .collect();
    b.sort_by_key(|b| std::cmp::Reverse(b.tree_root_gen));
    b
}

fn dedup(v: Vec<(u64, u8, u64)>) -> Vec<(u64, u8, u64)> {
    let mut seen = BTreeSet::new();
    v.into_iter()
        .filter(|x| x.0 != 0 && seen.insert(x.0))
        .collect()
}

type Roots = (BTreeMap<u64, Root>, Vec<String>, Option<u64>);

/// Root items, subvolume names and the default subvolume of a root tree.
pub(crate) fn load_roots<R: Read + Seek>(vol: &mut Vol<'_, R>, root: u64, level: u8) -> Roots {
    let mut roots: BTreeMap<u64, Root> = BTreeMap::new();
    let mut names: Vec<(u64, u64, String)> = Vec::new();
    let mut default = None;
    let errs = vol.visit(
        root,
        level,
        None,
        Key::MIN,
        Key::MAX,
        &mut |_, k, d| match k.ty {
            ROOT_ITEM => {
                if let Some(r) = RootItem::parse(d) {
                    roots.insert(
                        k.objectid,
                        Root {
                            item: r,
                            name: None,
                            parent: None,
                        },
                    );
                }
            }
            ROOT_BACKREF if d.len() >= 18 => {
                let n = util::le16(d, 16) as usize;
                if let Some(name) = d.get(18..18 + n) {
                    names.push((k.objectid, k.offset, name_text(name).0));
                }
            }
            DIR_ITEM if k.objectid == ROOT_TREE_DIR => {
                for e in dir_items(d, 0) {
                    if e.name == b"default" {
                        default = Some(e.location.objectid);
                    }
                }
            }
            _ => {}
        },
    );
    for (id, parent, name) in names {
        if let Some(r) = roots.get_mut(&id) {
            r.name = Some(name);
            r.parent = Some(parent);
        }
    }
    (roots, errs, default)
}

fn fill_details(rep: &mut FsReport, sb: &Super, from: SbFrom, ndev: usize) {
    rep.label = (!sb.label.is_empty()).then(|| name_text(&sb.label).0);
    rep.id = Some(uuid_text(&sb.fsid));
    rep.size_bytes = sb.total_bytes;
    rep.cluster_bytes = sb.sectorsize as u64;
    let d = &mut rep.details;
    d.insert("generation".into(), sb.generation.to_string());
    d.insert("sector_size".into(), sb.sectorsize.to_string());
    d.insert("node_size".into(), sb.nodesize.to_string());
    d.insert("bytes_used".into(), sb.bytes_used.to_string());
    d.insert(
        "checksum".into(),
        csum::CsumType::from_raw(sb.csum_type).map_or_else(
            || format!("unknown ({})", sb.csum_type),
            |c| c.name().to_string(),
        ),
    );
    d.insert("features".into(), sb.feature_names().join(" "));
    d.insert(
        "devices".into(),
        format!(
            "{} (this is device {}; {ndev} given)",
            sb.num_devices, sb.devid
        ),
    );
    d.insert(
        "superblock".into(),
        match from {
            SbFrom::Primary => "primary".to_string(),
            SbFrom::Copy { pos, .. } => format!("copy at byte {pos}"),
        },
    );
}

fn profiles<R: Read + Seek>(vol: &Vol<'_, R>, rep: &mut FsReport) {
    let mut m: BTreeMap<String, BTreeSet<&'static str>> = BTreeMap::new();
    for c in vol.chunks.chunks.values() {
        m.entry(chunks::usage_name(c.ty))
            .or_default()
            .insert(c.profile());
    }
    let s: Vec<String> = m
        .iter()
        .map(|(k, v)| format!("{k}: {}", v.iter().copied().collect::<Vec<_>>().join("/")))
        .collect();
    rep.details.insert("profiles".into(), s.join(", "));
}
