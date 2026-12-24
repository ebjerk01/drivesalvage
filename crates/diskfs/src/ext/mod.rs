// SPDX-License-Identifier: GPL-3.0-or-later
//! ext2, ext3 and ext4: a read-only, damage-aware reader with deleted-file
//! recovery.
//!
//! [`analyze`] finds a superblock (the primary at byte 1024, else a backup
//! in group 1, 3, 5, 7, 9, 25, ...), refuses incompatible features it does
//! not understand, reads the group descriptors (with their backups), replays
//! a journal that still holds committed transactions (in memory only), walks
//! the tree from the root directory, and scans the inode tables for files no
//! readable directory names (`/lost+found-recovered/#INODE`). With
//! [`FsOptions::deleted`] it also lists deleted files, from inodes that still
//! hold their block list and from older inode copies in the journal; see
//! [`deleted`] and `docs/diskfs/ext.md` for what can and cannot come back.
//!
//! Provenance: written from the Linux kernel documentation "ext4 Data
//! Structures and Algorithms" (docs.kernel.org/filesystems/ext4/, read
//! 2026-12-22), the jbd2 page of the same document, and the public write-ups
//! cited in the submodules. Tested against images made and modified by
//! e2fsprogs 1.47.2 (`mke2fs -d`, `debugfs -w`, `e2fsck -n` as black boxes)
//! and by the Linux kernel (loop-mounted image files). No file system
//! implementation (Linux fs/ext*, fs/jbd2, e2fsprogs, The Sleuth Kit,
//! extundelete, ext4magic) was read.

mod deleted;
mod dir;
mod inode;
mod journal;
mod sb;
pub(crate) mod util;
mod vol;
mod walk;

use std::io::{Read, Seek};

use drivesalvage_discfs::{DiscImage, Issue, Severity, Summary};

use crate::{empty_report, FsKind, FsOptions, FsReport};

use inode::Inode;
use journal::Journal;
use sb::{SbFrom, Super};
use vol::{Pick, Vol};

/// Folder (not on the volume) for in-use files and folders that no readable
/// directory names, found by scanning the inode tables: `/lost+found-recovered/#INODE`.
pub const LOST_DIR: &str = walk::LOST_DIR;
/// Folder (not on the volume) for deleted files whose name or parent folder
/// is unknown: `/deleted-unnamed/#INODE`.
pub const UNNAMED_DIR: &str = deleted::UNNAMED_DIR;

/// Bytes searched for a backup superblock at every 1 KiB when none is where
/// mke2fs puts them by default.
const SLOW_SCAN_LIMIT: u64 = 1 << 30;

fn open_sb<R: Read + Seek>(img: &mut DiscImage<R>, slow: bool) -> Option<(Super, SbFrom)> {
    if let Some(s) = sb::primary(img) {
        return Some((s, SbFrom::Primary));
    }
    if let Some(x) = sb::find_backup(img) {
        return Some(x);
    }
    if slow {
        return sb::scan_backup(img, SLOW_SCAN_LIMIT);
    }
    None
}

/// Whether byte 0 of `img` starts an ext2/3/4 volume (also when only a
/// backup superblock at a default position is readable).
pub fn probe<R: Read + Seek>(img: &mut DiscImage<R>) -> bool {
    open_sb(img, false).is_some()
}

/// Whether the primary superblock (byte 1024) is valid, not only a backup.
pub(crate) fn probe_primary<R: Read + Seek>(img: &mut DiscImage<R>) -> bool {
    sb::primary(img).is_some()
}

/// ext2, ext3 or ext4, when [`probe`] matches: ext4 when any ext4-only
/// feature is set (extents, 64bit, flex_bg, huge_file, uninit_bg,
/// metadata_csum, ...), ext3 when it has a journal, else ext2.
pub fn kind<R: Read + Seek>(img: &mut DiscImage<R>) -> Option<FsKind> {
    open_sb(img, false).map(|(s, _)| s.kind())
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
            FsKind::Ext4,
            vec![Issue::new(
                Severity::Error,
                "ext",
                None,
                "no readable ext2/3/4 superblock (neither the primary at byte 1024 nor a backup)",
            )],
        );
    };
    let mut rep = empty_report(sb.kind(), Vec::new());
    let bs = sb.block_size();
    rep.label = (!sb.volume_name.is_empty()).then(|| util::name_text(&sb.volume_name).0);
    rep.id = Some(uuid_text(&sb.uuid));
    rep.size_bytes = sb.blocks_count.saturating_mul(bs);
    rep.cluster_bytes = bs << sb.cluster_shift();
    let d = &mut rep.details;
    d.insert("block_size".into(), bs.to_string());
    d.insert("blocks".into(), sb.blocks_count.to_string());
    d.insert("inodes".into(), sb.inodes_count.to_string());
    d.insert("inode_size".into(), sb.inode_size.to_string());
    d.insert("block_groups".into(), sb.groups_total().to_string());
    d.insert("free_blocks".into(), sb.free_blocks.to_string());
    d.insert("free_inodes".into(), sb.free_inodes.to_string());
    d.insert("features".into(), sb.feature_names().join(" "));
    d.insert(
        "state".into(),
        match sb.state & 3 {
            1 => "clean",
            3 => "clean, errors detected",
            2 => "not clean, errors detected",
            _ => "not clean",
        }
        .into(),
    );
    if sb.mkfs_time != 0 {
        d.insert("created".into(), util::iso_time(sb.mkfs_time as i64, 0));
    }
    if sb.wtime != 0 {
        d.insert("last_written".into(), util::iso_time(sb.wtime as i64, 0));
    }
    if !sb.last_mounted.is_empty() {
        d.insert(
            "last_mounted_on".into(),
            util::name_text(&sb.last_mounted).0,
        );
    }
    d.insert(
        "superblock".into(),
        match from {
            SbFrom::Primary => "primary".to_string(),
            SbFrom::Backup { pos, group } => format!("backup in group {group} (byte {pos})"),
        },
    );
    let mut issues = Vec::new();
    if let SbFrom::Backup { pos, group } = from {
        issues.push(Issue::new(
            Severity::Warning,
            "ext",
            None,
            format!(
                "the primary superblock is unreadable or invalid; using the backup in block group {group} (byte {pos}); free counts and state may be out of date"
            ),
        ));
    }
    if sb.checksum_ok() == Some(false) {
        issues.push(Issue::new(
            Severity::Warning,
            "ext",
            None,
            "superblock checksum mismatch",
        ));
    }
    if sb.incompat & sb::INCOMPAT_JOURNAL_DEV != 0 {
        issues.push(Issue::new(
            Severity::Error,
            "ext",
            None,
            "this is an external journal device, not a file system; it holds no files",
        ));
        rep.issues = issues;
        return rep;
    }
    let unsupported = sb.unsupported();
    if !unsupported.is_empty() {
        issues.push(Issue::new(
            Severity::Error,
            "ext",
            None,
            format!(
                "the volume uses incompatible feature(s) drivesalvage does not read: {}; files are not listed",
                unsupported.join(", ")
            ),
        ));
        rep.issues = issues;
        return rep;
    }
    if sb.state & 2 != 0 {
        issues.push(Issue::new(
            Severity::Info,
            "ext",
            None,
            "the file system recorded errors (run e2fsck on a copy)",
        ));
    }

    let mut vol = Vol::new(img, sb);
    vol.issues = issues;
    vol.load_groups();
    open_journal(&mut vol, opts.deleted);

    let mut w = walk::Walk::default();
    vol.walk_from(&mut w, 2, Vec::new(), false, opts.deleted);
    let scan = vol.scan_tables(&w.reached, opts.deleted);
    vol.list_unreached(&mut w, &scan, opts.deleted);
    rep.entries = std::mem::take(&mut w.entries);
    if opts.deleted {
        let del = deleted::recover(&mut vol, &w, &scan);
        rep.details
            .insert("deleted_found".into(), del.entries.len().to_string());
        rep.details
            .insert("deleted_from_journal".into(), del.from_journal.to_string());
        if del.nameless_without_data > 0 {
            rep.details.insert(
                "deleted_inodes_without_name_or_data".into(),
                del.nameless_without_data.to_string(),
            );
        }
        rep.deleted = del.entries;
    }
    let csum = std::mem::take(&mut vol.csum_bad);
    for (what, (n, ex)) in csum {
        vol.issue(
            Severity::Warning,
            format!(
                "{n} {what} checksum mismatch(es) (e.g. {}); the data was used anyway",
                ex.join(", ")
            ),
        );
    }
    rep.details.append(&mut vol.details);
    let mut issues = std::mem::take(&mut vol.issues);
    issues.sort_by_key(|a| std::cmp::Reverse(a.severity));
    rep.issues = issues;
    rep.summary = Summary::of(&rep.entries);
    rep
}

/// Find the journal, replay committed transactions into the read overlay
/// when the volume needs recovery, and scan the whole log for block copies
/// when deleted files are wanted.
fn open_journal<R: Read + Seek>(vol: &mut Vol<'_, R>, scan: bool) {
    let needs_recovery = vol.sb.incompat & sb::INCOMPAT_RECOVER != 0;
    if !vol.sb.has_journal() {
        return;
    }
    let jino = vol.sb.journal_inum;
    if jino == 0 {
        vol.details_note("journal", "external device (not read)");
        if needs_recovery {
            vol.issue(Severity::Warning, "the volume was not cleanly unmounted and its journal is on another device; recent changes may be missing");
        }
        return;
    }
    let inode = match vol.read_inode(jino) {
        Ok(i) if i.mode != 0 => Some(i),
        other => {
            let why = match other {
                Err(e) => e,
                _ => "journal inode is empty".into(),
            };
            // s_jnl_blocks keeps a copy of the journal inode's i_block and size.
            if vol.sb.jnl_backup_type == 1 {
                vol.issue(Severity::Warning, format!("journal inode unreadable ({why}); using the copy of its block map in the superblock"));
                let mut raw = vec![0u8; 256.min(vol.sb.inode_size as usize)];
                raw[0..2].copy_from_slice(&0x8180u16.to_le_bytes());
                raw[0x1A] = 1;
                for k in 0..15 {
                    raw[0x28 + 4 * k..0x2C + 4 * k]
                        .copy_from_slice(&vol.sb.jnl_blocks[k].to_le_bytes());
                }
                raw[0x6C..0x70].copy_from_slice(&vol.sb.jnl_blocks[15].to_le_bytes());
                raw[4..8].copy_from_slice(&vol.sb.jnl_blocks[16].to_le_bytes());
                if u16::from_le_bytes([raw[0x28], raw[0x29]]) == inode::EXT_MAGIC {
                    raw[0x20..0x24].copy_from_slice(&inode::FL_EXTENTS.to_le_bytes());
                }
                Some(Inode::parse(jino, &raw, 0, false))
            } else {
                vol.issue(Severity::Warning, format!("journal unreadable: {why}"));
                None
            }
        }
    };
    let Some(inode) = inode else { return };
    let m = vol.map(&inode, Pick::Live);
    // jbd2 logs are at most a few GiB; bound the map for a garbage size.
    let n = inode
        .size
        .div_ceil(vol.bs)
        .min(1 << 21)
        .min(vol.sb.blocks_count) as usize;
    let mut map = vec![None; n];
    for r in &m.runs {
        let Some(p) = r.phys else { continue };
        for k in 0..r.len {
            if let Some(slot) = map.get_mut((r.lblk + k) as usize) {
                *slot = Some((p + k) * vol.bs);
            }
        }
    }
    let mut j = match Journal::open(vol.img, map, vol.bs) {
        Ok(j) => j,
        Err(e) => {
            vol.issue(Severity::Warning, format!("journal not usable: {e}"));
            return;
        }
    };
    vol.details_note(
        "journal",
        &format!("internal (inode {jino}), {} blocks", j.maxlen),
    );
    if needs_recovery || j.start != 0 {
        let (overlay, txs) = j.replay(vol.img);
        if !overlay.is_empty() {
            vol.overlay = overlay;
            vol.issue(
                Severity::Warning,
                format!(
                    "the volume was not cleanly unmounted: {txs} committed journal transaction(s) ({} blocks) were applied in memory for this listing; the image is not changed",
                    vol.overlay.len()
                ),
            );
        }
    }
    if scan {
        j.scan(vol.img);
        let copies: usize = j.copies.values().map(Vec::len).sum();
        vol.details_note(
            "journal_scan",
            &format!("{} descriptor blocks, {copies} block copies", j.descriptors),
        );
        if j.unreadable > 0 {
            vol.issue(
                Severity::Warning,
                format!("{} journal block(s) unreadable; deleted files whose old inodes were there cannot be found", j.unreadable),
            );
        }
    }
    vol.journal = Some(j);
    if !vol.overlay.is_empty() {
        // Descriptors and inode tables may have newer copies in the log.
        vol.clear_cache();
        vol.load_groups();
    }
}

impl<R: Read + Seek> Vol<'_, R> {
    fn details_note(&mut self, k: &str, v: &str) {
        self.details.insert(k.to_string(), v.to_string());
    }
}
