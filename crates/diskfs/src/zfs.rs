// SPDX-License-Identifier: GPL-3.0-or-later
//! ZFS pool members: recognised by their vdev labels and summarised; the
//! pool itself is read by `drivesalvage zfs` (crate `drivesalvage-zfs`),
//! which needs every member it can get.
//!
//! Provenance: original code over `drivesalvage-zfs` (labels per the public
//! ZFS On-Disk Specification, chapter 1). Only the first two labels (the
//! first 512 KiB of the volume) are read here, since the end of a volume is
//! not known at this point.

use std::io::{Read, Seek};

use drivesalvage_discfs::{DiscImage, Issue, Severity};
use drivesalvage_zfs::label::LABEL_SIZE;
use drivesalvage_zfs::vdev::Source;
use drivesalvage_zfs::MemberSummary;

use crate::{empty_report, FsKind, FsOptions, FsReport};

struct Front<'a, R> {
    img: &'a mut DiscImage<R>,
}

impl<R: Read + Seek> Source for Front<'_, R> {
    fn len(&self) -> u64 {
        (2 * LABEL_SIZE).min(self.img.size())
    }
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<(), String> {
        let v = self
            .img
            .read_meta(off, buf.len() as u64)
            .map_err(|e| e.to_string())?;
        if v.len() != buf.len() {
            return Err("short read".into());
        }
        buf.copy_from_slice(&v);
        Ok(())
    }
}

/// The pool this volume belongs to, from its first two labels.
pub fn summary<R: Read + Seek>(img: &mut DiscImage<R>) -> Option<MemberSummary> {
    if img.size() < 2 * LABEL_SIZE {
        return None;
    }
    drivesalvage_zfs::member_summary(&mut Front { img })
}

/// Whether the volume is a ZFS pool member.
pub fn probe<R: Read + Seek>(img: &mut DiscImage<R>) -> bool {
    summary(img).is_some()
}

/// A report naming the pool, with a pointer to the `zfs` commands.
pub fn analyze<R: Read + Seek>(img: &mut DiscImage<R>, _opts: FsOptions) -> FsReport {
    let Some(s) = summary(img) else {
        return empty_report(FsKind::Zfs, Vec::new());
    };
    let mut r = empty_report(
        FsKind::Zfs,
        vec![Issue::new(
            Severity::Info,
            "zfs",
            None,
            format!(
                "{}. Its files are read with `drivesalvage zfs info|ls|extract` \
                 on this image or partition (give every member of the pool you have)",
                s.line()
            ),
        )],
    );
    r.label = Some(s.pool.clone());
    r.id = Some(s.pool_guid.to_string());
    r.details.insert("pool_state".into(), s.state.into());
    r.details.insert("txg".into(), s.txg.to_string());
    r.details.insert("vdev".into(), s.vdev.clone());
    if let Some(h) = &s.hostname {
        r.details.insert("last_host".into(), h.clone());
    }
    r
}
