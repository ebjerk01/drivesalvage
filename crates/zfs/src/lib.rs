// SPDX-License-Identifier: GPL-3.0-or-later
//! Read-only ZFS recovery.
//!
//! Give it the members of a pool (images or block devices, any subset):
//! it reads the four labels of each ([`label`]), assembles the vdev tree
//! ([`pool`], [`vdev`]), lists every uberblock, chooses the newest one whose
//! MOS can be read (or the txg asked for), and walks the datasets and
//! snapshots ([`dsl`]) and the files of a file system ([`zpl`]). Blocks are
//! read through their block pointers ([`blkptr`]): any copy, mirror
//! children, RAID-Z with parity rebuild of missing or bad columns, gang
//! blocks; every block's checksum is verified ([`checksum`]) before it is
//! decompressed ([`compress`]). A block that cannot be read correctly
//! damages only the bytes it holds; the rest of the file is still
//! extracted ([`extract`]). [`scan`] searches members for object sets no
//! uberblock points at any more (destroyed datasets, older MOS copies).
//!
//! Provenance: written from the public "ZFS On-Disk Specification" (Sun
//! Microsystems, 2006), the OpenZFS documentation and man pages
//! (`zpoolconcepts(7)`, `zpool-import(8)`, `zfsprops(7)`, `zdb(8)`), public
//! articles on RAID-Z, and black-box observation of OpenZFS 2.4 (`zpool`,
//! `zfs`, `zdb` on pools we created). No OpenZFS source was read. Each
//! module names its sources.
//!
//! # Safety
//!
//! Read-only: members are opened for reading only; nothing calls `zpool` or
//! `zfs`. Every structure is bounds-checked; parsers are fuzzed.
//! Encrypted datasets are reported, never decrypted.

pub mod blkptr;
pub mod checksum;
pub mod compress;
pub mod dmu;
pub mod dsl;
pub mod extract;
pub mod label;
pub mod nvlist;
pub mod pool;
pub mod scan;
pub mod time;
pub mod vdev;
pub mod zap;
pub mod zpl;
pub mod zvol;

#[cfg(test)]
mod tests;

pub use pool::{BlockError, OpenOptions, Pool};

use serde::Serialize;

/// What the labels of one member say, in short (for `disk parts`/`info`
/// and the desktop app).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MemberSummary {
    /// Pool name.
    pub pool: String,
    /// Pool GUID.
    pub pool_guid: u64,
    /// `active`, `exported`, `destroyed`, ...
    pub state: &'static str,
    /// Pool txg of the newest label.
    pub txg: u64,
    /// This member's top-level vdev, e.g. `raidz2 (6 children)`.
    pub vdev: String,
    /// Number of top-level vdevs in the pool.
    pub top_level_vdevs: u64,
    /// Host that last used the pool.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    /// Labels with a readable configuration and a good checksum.
    pub good_labels: usize,
    /// Labels read.
    pub labels_read: usize,
}

impl MemberSummary {
    /// One line for people.
    pub fn line(&self) -> String {
        format!(
            "ZFS pool '{}' member ({}{}), {}, txg {}, {} of {} labels good",
            self.pool,
            self.vdev,
            if self.top_level_vdevs > 1 {
                format!(", 1 of {} top-level vdevs", self.top_level_vdevs)
            } else {
                String::new()
            },
            self.state,
            self.txg,
            self.good_labels,
            self.labels_read
        )
    }
}

/// Read the labels of `src` and summarise them; `None` when no label holds
/// a pool configuration. Reads at most 1 MiB.
pub fn member_summary(src: &mut dyn vdev::Source) -> Option<MemberSummary> {
    let labels = label::read_labels(src);
    let best = labels
        .iter()
        .filter(|l| l.config.is_some())
        .max_by_key(|l| (l.config_checksum_ok, l.txg()))?;
    let c = best.config.as_ref()?;
    c.u64("pool_guid")?;
    Some(MemberSummary {
        pool: c.str("name").unwrap_or("?").to_string(),
        pool_guid: c.u64("pool_guid").unwrap_or(0),
        state: label::state_name(c.u64("state").unwrap_or(99)),
        txg: c.u64("txg").unwrap_or(0),
        vdev: c
            .list("vdev_tree")
            .map(|t| vdev::Vdev::from_nvlist(t, 0).shape())
            .unwrap_or_else(|| "?".into()),
        top_level_vdevs: c.u64("vdev_children").unwrap_or(1),
        hostname: c.str("hostname").map(str::to_string),
        good_labels: labels
            .iter()
            .filter(|l| l.config.is_some() && l.config_checksum_ok)
            .count(),
        labels_read: labels.len(),
    })
}
