// SPDX-License-Identifier: GPL-3.0-or-later
//! Volumes (zvols): a block device stored in a dataset.
//!
//! Provenance: the "ZFS On-Disk Specification" (2006): object set type
//! `DMU_OST_ZVOL` (3) and the object types `DMU_OT_ZVOL` (the volume's
//! data) and `DMU_OT_ZVOL_PROP` (a ZAP of its properties). Observed with
//! `zdb -dddd` on volumes we created (OpenZFS 2.4): object 1 holds the data
//! (block size = `volblocksize`), object 2 is the property ZAP with `size`
//! in bytes. Unwritten blocks are holes and read as zeros.

use serde::Serialize;

use crate::dmu::ObjSet;
use crate::pool::Pool;
use crate::zpl::{read_object, FileStatus, Sink};

/// Object type of a volume's data object.
pub const OT_ZVOL: u8 = 23;
/// Object type of a volume's property ZAP.
pub const OT_ZVOL_PROP: u8 = 24;

/// A volume.
#[derive(Debug, Clone, Serialize)]
pub struct Volume {
    /// Dataset name.
    pub name: String,
    /// Size in bytes (the `size` property; else the data object's extent).
    pub size: u64,
    /// Block size (`volblocksize`).
    pub block_size: u64,
    /// Remarks (property ZAP unreadable, and the like).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// The object set.
    #[serde(skip)]
    pub os: ObjSet,
}

impl Volume {
    /// Open the volume in object set `os`.
    pub fn open(pool: &mut Pool, os: ObjSet, name: &str) -> Result<Volume, String> {
        if os.os_type != 3 {
            return Err(format!("{name} is not a volume"));
        }
        let data = pool
            .dnode(&os, 1)
            .map_err(|e| format!("{name}: volume data object: {e}"))?;
        if data.typ != OT_ZVOL {
            return Err(format!(
                "{name}: object 1 is of type {}, not volume data",
                data.typ
            ));
        }
        let block_size = data.datablksz.max(512);
        let extent = (data.maxblkid + 1).saturating_mul(block_size);
        let mut notes = Vec::new();
        let size = match pool.dnode(&os, 2).and_then(|d| pool.zap(&d)) {
            Ok(z) => match z.get_u64("size") {
                Some(s) => s,
                None => {
                    notes.push("no size property: size taken from the data written".into());
                    extent
                }
            },
            Err(e) => {
                notes.push(format!(
                    "property list unreadable ({e}): size taken from the data written"
                ));
                extent
            }
        };
        Ok(Volume {
            name: name.to_string(),
            size,
            block_size,
            notes,
            os,
        })
    }

    /// Read the volume block by block; see [`read_object`].
    pub fn read(&self, pool: &mut Pool, sink: Sink) -> Result<FileStatus, String> {
        read_object(pool, &self.os, 1, self.size, sink)
    }
}
