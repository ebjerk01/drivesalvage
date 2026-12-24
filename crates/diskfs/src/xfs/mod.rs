// SPDX-License-Identifier: GPL-3.0-or-later
//! XFS (v4 and v5): a read-only, damage-aware reader with deleted-file hints.
//!
//! [`analyze`] reads the primary superblock, or when it is unreadable or
//! fails its checksum a secondary one (AG 1 located from the AG 0 free
//! space header, else a scan), walks the tree from the root directory
//! (short-form, block, leaf, node and B+tree directories; extent lists and
//! extent B+trees; local and remote symlinks), then walks the inode B+tree
//! of every allocation group and lists in-use inodes no readable directory
//! names under `/lost+found-recovered/#INODE`. v5 metadata checksums are
//! verified (mismatches are reported; the data is used anyway).
//!
//! Deleted files: XFS keeps a removed entry's name and inode number in the
//! directory block's free space, and the inode stays in its chunk, but
//! current kernels clear the inode's block map and size when the file is
//! freed. With [`FsOptions::deleted`] names come from directory free space,
//! freed directory blocks (found through the free space B+trees) and older
//! copies of directories in the journal; block maps and exact sizes come
//! from freed inodes that still hold extent records (older kernels) or from
//! older copies of the inode in the journal (see the `log` module). Data
//! whose blocks no listed file uses is rated
//! [`drivesalvage_discfs::Recovery::Partial`]; a name without a block map
//! is listed as unknown, [`drivesalvage_discfs::Recovery::Poor`]. See
//! `docs/diskfs/xfs.md`.
//!
//! Provenance: written from "XFS Algorithms & Data Structures" (3rd
//! edition, kernel.org xfs-documentation, read 2026-12-23). Tested against
//! images made by xfsprogs 6.18 (`mkfs.xfs -p DIR`, `xfs_db` as a black box)
//! and by the Linux 7.0 kernel (loop-mounted images). No XFS implementation
//! (Linux fs/xfs, xfsprogs sources, GRUB, xfs_undelete) was read.

mod dir;
mod inode;
mod log;
mod sb;
mod walk;

use std::io::{Read, Seek};

use drivesalvage_discfs::{DiscImage, Issue, Severity, Summary};

use crate::ext::util::name_text;
use crate::{empty_report, FsKind, FsOptions, FsReport};

use sb::{SbFrom, Super};
use walk::Vol;

pub use walk::{LOST_DIR, UNNAMED_DIR};

/// Bytes searched for a secondary superblock when the AG 0 headers do not
/// say where AG 1 starts.
const SLOW_SCAN_LIMIT: u64 = 4 << 30;

fn open_sb<R: Read + Seek>(img: &mut DiscImage<R>, slow: bool) -> Option<(Super, SbFrom)> {
    if let Some(s) = sb::primary(img) {
        return Some((s, SbFrom::Primary));
    }
    sb::find_secondary(img, if slow { SLOW_SCAN_LIMIT } else { 0 })
}

/// Whether byte 0 of `img` starts an XFS volume (the primary superblock, or
/// a secondary one where the AG 0 headers say AG 1 starts).
pub fn probe<R: Read + Seek>(img: &mut DiscImage<R>) -> bool {
    open_sb(img, false).is_some()
}

/// Whether the primary superblock (byte 0) is valid, not only a secondary.
pub(crate) fn probe_primary<R: Read + Seek>(img: &mut DiscImage<R>) -> bool {
    sb::primary(img).is_some()
}

fn uuid_text(u: &[u8; 16]) -> String {
    let h: String = u.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// Read the volume.
pub fn analyze<R: Read + Seek>(img: &mut DiscImage<R>, opts: FsOptions) -> FsReport {
    let Some((sb, from)) = open_sb(img, true) else {
        return empty_report(
            FsKind::Xfs,
            vec![Issue::new(
                Severity::Error,
                "xfs",
                None,
                "no readable XFS superblock (neither the primary nor a secondary copy)",
            )],
        );
    };
    let mut rep = empty_report(FsKind::Xfs, Vec::new());
    rep.label = (!sb.fname.is_empty()).then(|| name_text(&sb.fname).0);
    rep.id = Some(uuid_text(&sb.uuid));
    rep.size_bytes = sb.dblocks * sb.bs();
    rep.cluster_bytes = sb.bs();
    let d = &mut rep.details;
    d.insert("block_size".into(), sb.blocksize.to_string());
    d.insert("blocks".into(), sb.dblocks.to_string());
    d.insert(
        "allocation_groups".into(),
        format!("{} of {} blocks", sb.agcount, sb.agblocks),
    );
    d.insert("inode_size".into(), sb.inodesize.to_string());
    d.insert("directory_block_size".into(), sb.dirblk().to_string());
    d.insert(
        "inodes".into(),
        format!("{} allocated, {} free", sb.icount, sb.ifree),
    );
    d.insert("free_blocks".into(), sb.fdblocks.to_string());
    d.insert("features".into(), sb.feature_names().join(" "));
    d.insert("root_inode".into(), sb.rootino.to_string());
    d.insert(
        "log".into(),
        if sb.logstart == 0 {
            "external device".into()
        } else {
            format!("internal, {} blocks", sb.logblocks)
        },
    );
    d.insert(
        "superblock".into(),
        match from {
            SbFrom::Primary => "primary".into(),
            SbFrom::Secondary { agno, pos } => format!("secondary in AG {agno} (byte {pos})"),
        },
    );
    let mut vol = Vol::new(img, sb.clone());
    vol.want_deleted = opts.deleted;
    if let SbFrom::Secondary { agno, pos } = from {
        vol.issue(
            Severity::Warning,
            format!("the primary superblock is unreadable or invalid; using the copy in AG {agno} (byte {pos}); counters may be out of date"),
        );
    }
    if sb.inprogress != 0 {
        vol.issue(Severity::Warning, "the superblock says mkfs did not finish");
    }
    if sb.incompat & sb::INCOMPAT_NEEDSREPAIR != 0 {
        vol.issue(
            Severity::Warning,
            "the file system is marked as needing repair (xfs_repair on a copy)",
        );
    }
    if sb.rblocks > 0 {
        vol.issue(
            Severity::Info,
            "the volume has a realtime section on another device; files stored there are not read",
        );
    }
    if sb.metadirino != 0 {
        vol.mark_metadir(sb.metadirino);
    }
    vol.walk(sb.rootino, Vec::new(), false);
    let chunks = vol.inode_chunks();
    vol.list_unreached(&chunks);
    if opts.deleted {
        vol.deleted(&chunks);
        vol.details
            .insert("deleted_found".into(), vol.deleted.len().to_string());
    }
    for (what, n) in std::mem::take(&mut vol.crc_bad) {
        vol.issue(
            Severity::Warning,
            format!("{n} {what} checksum mismatch(es); the data was used anyway"),
        );
    }
    rep.details.append(&mut vol.details);
    let mut issues = std::mem::take(&mut vol.issues);
    issues.sort_by_key(|a| std::cmp::Reverse(a.severity));
    rep.issues = issues;
    rep.entries = std::mem::take(&mut vol.entries);
    rep.deleted = std::mem::take(&mut vol.deleted);
    rep.summary = Summary::of(&rep.entries);
    rep
}
