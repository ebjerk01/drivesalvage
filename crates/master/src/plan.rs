// SPDX-License-Identifier: GPL-3.0-or-later
//! Options, the layout of an image, and its summary.
//!
//! [`plan`] turns a [`Tree`] and [`Options`] into a [`Plan`]: every structure's
//! sector, the metadata bytes, and where each file's data goes. File data is not
//! read (except small UDF-embedded files and boot images that get a boot
//! information table); it is streamed when the plan is written (see
//! [`crate::output`]). The size is known before anything is written.
//!
//! Layout, in sector order:
//!
//! | sectors | content |
//! |---|---|
//! | 0-15 | system area: zeros, or MBR / protective MBR + GPT (hybrid) |
//! | 16.. | ISO 9660 PVD, El Torito boot record (17), Joliet SVD, terminator, then the UDF recognition sequence BEA01 / NSR0x / TEA01 |
//! | 32, 48 | UDF main and reserve volume descriptor sequences |
//! | 64 | UDF logical volume integrity descriptor |
//! | 256 | UDF anchor |
//! | 257.. | UDF partition: (metadata file entries and metadata area), UDF file set, entries and directories; ISO path tables, directories, Rock Ridge continuation areas, boot catalog; file data; (metadata mirror) |
//! | end | padding (hybrid: to a 1 MiB multiple), UDF anchors at N-256 and N, GPT backup |
//!
//! Determinism: names are sorted, nodes numbered in tree order, identifiers
//! (UDF volume set, disk signature, GUIDs) derived from the volume's own data
//! with a stable hash, and the only time used is the one in the options and the
//! tree. The same tree and options give the same bytes.
//!
//! Provenance: original code over the modules that cite the standards.

use std::path::PathBuf;

use serde::Serialize;

use crate::boot::{self, BootEntry, BootImage, Hybrid, PartitionScheme, Platform, Resolved};
use crate::bytes::{fnv64, sectors, SECTOR};
use crate::error::MasterError;
use crate::flat::{DataItem, FKind, Flat};
use crate::iso::{self, IsoTree, Vd};
use crate::rrip::CePool;
use crate::time::Time;
use crate::tree::{Source, Tree};
use crate::udf::{self, MetaFiles, UdfTree};

/// UDF revision to write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum UdfRevision {
    /// UDF 1.02 (widest compatibility; File Entries, NSR02).
    #[serde(rename = "1.02")]
    V102,
    /// UDF 2.01 (NSR03).
    #[serde(rename = "2.01")]
    V201,
    /// UDF 2.50: Extended File Entries, metadata partition with a mirror.
    #[serde(rename = "2.50")]
    V250,
    /// UDF 2.60: as 2.50.
    #[serde(rename = "2.60")]
    V260,
}

impl UdfRevision {
    /// From `1.02`, `2.01`, `2.50`, `2.60` (also `102`, `2.5`, ...).
    pub fn parse(s: &str) -> Option<UdfRevision> {
        match s.trim() {
            "1.02" | "102" => Some(UdfRevision::V102),
            "2.01" | "201" => Some(UdfRevision::V201),
            "2.50" | "2.5" | "250" => Some(UdfRevision::V250),
            "2.60" | "2.6" | "260" => Some(UdfRevision::V260),
            _ => None,
        }
    }

    /// The revision as UDF records it (`0x0250`).
    pub fn code(self) -> u16 {
        match self {
            UdfRevision::V102 => 0x0102,
            UdfRevision::V201 => 0x0201,
            UdfRevision::V250 => 0x0250,
            UdfRevision::V260 => 0x0260,
        }
    }

    /// `2.50`.
    pub fn name(self) -> &'static str {
        match self {
            UdfRevision::V102 => "1.02",
            UdfRevision::V201 => "2.01",
            UdfRevision::V250 => "2.50",
            UdfRevision::V260 => "2.60",
        }
    }
}

/// What to do with a file too large for a file system.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Oversize {
    /// Refuse to build the image.
    #[default]
    Error,
    /// Leave the file out (with a warning).
    Skip,
    /// Leave it out of ISO 9660 and Joliet, keep it in UDF (needs UDF).
    UdfOnly,
}

/// Volume identification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeIds {
    /// Volume identifier (ISO 9660: d-characters, upper case, 32; Joliet: 16
    /// characters; UDF: logical volume, volume and file set identifiers).
    pub volume: String,
    /// Volume set identifier (ISO 9660).
    pub volume_set: String,
    /// Publisher (ISO 9660).
    pub publisher: String,
    /// Data preparer (ISO 9660).
    pub preparer: String,
    /// Application (ISO 9660).
    pub application: String,
    /// System identifier (ISO 9660).
    pub system: String,
}

impl Default for VolumeIds {
    fn default() -> Self {
        VolumeIds {
            volume: "CDROM".into(),
            volume_set: String::new(),
            publisher: String::new(),
            preparer: String::new(),
            application: "DRIVESALVAGE".into(),
            system: String::new(),
        }
    }
}

/// What to build.
#[derive(Debug, Clone)]
pub struct Options {
    /// Write ISO 9660 (off: UDF only).
    pub iso9660: bool,
    /// ISO 9660 interchange level 1, 2 or 3 (3: files of 4 GiB and more in
    /// several extents).
    pub iso_level: u8,
    /// Add a Joliet tree.
    pub joliet: bool,
    /// Add Rock Ridge to the primary tree.
    pub rock_ridge: bool,
    /// Add UDF (with ISO 9660: a bridge image sharing the file data).
    pub udf: Option<UdfRevision>,
    /// Identifiers.
    pub ids: VolumeIds,
    /// Volume creation and modification time (also the time of generated
    /// directories). Required: the library never reads the clock.
    pub volume_time: Time,
    /// El Torito entries; the first is the default entry.
    pub boot: Vec<BootEntry>,
    /// Partition table for USB sticks.
    pub hybrid: Option<Hybrid>,
    /// Files too large for a file system.
    pub oversize: Oversize,
    /// Record small files inside their UDF file entry when the image has no ISO
    /// 9660 tree (a bridge shares data extents instead).
    pub udf_embed: bool,
}

impl Options {
    /// ISO 9660 level 2 only, default identifiers, at `volume_time`.
    pub fn new(volume_time: Time) -> Options {
        Options {
            iso9660: true,
            iso_level: 2,
            joliet: false,
            rock_ridge: false,
            udf: None,
            ids: VolumeIds::default(),
            volume_time,
            boot: Vec::new(),
            hybrid: None,
            oversize: Oversize::Error,
            udf_embed: true,
        }
    }

    /// The file systems, for display (`ISO 9660 level 2, Joliet, UDF 2.50`).
    pub fn describe(&self) -> Vec<String> {
        let mut v = Vec::new();
        if self.iso9660 {
            v.push(format!("ISO 9660 level {}", self.iso_level));
            if self.rock_ridge {
                v.push("Rock Ridge".into());
            }
            if self.joliet {
                v.push("Joliet".into());
            }
        }
        if let Some(u) = self.udf {
            v.push(format!(
                "UDF {}{}",
                u.name(),
                if self.iso9660 { " (bridge)" } else { "" }
            ));
        }
        if !self.boot.is_empty() {
            v.push("El Torito".into());
        }
        if let Some(h) = &self.hybrid {
            v.push(match h.scheme {
                PartitionScheme::Mbr => "hybrid MBR".into(),
                PartitionScheme::Gpt => "hybrid GPT".into(),
            });
        }
        v
    }
}

/// One area of the image, for the layout listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Area {
    /// What it holds.
    pub name: String,
    /// First sector.
    pub first_sector: u64,
    /// Sectors.
    pub sectors: u64,
}

/// A boot entry as laid out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BootInfo {
    /// Firmware.
    pub platform: Platform,
    /// Image name.
    pub image: String,
    /// First sector of the image.
    pub sector: u64,
    /// Image size in bytes.
    pub size: u64,
    /// Virtual sectors loaded.
    pub load_sectors: u16,
    /// A boot information table is patched in.
    pub boot_info_table: bool,
}

/// What the image holds; available before writing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Summary {
    /// File systems.
    pub file_systems: Vec<String>,
    /// Volume identifier as given.
    pub volume_id: String,
    /// Volume time (RFC 3339).
    pub volume_time: String,
    /// Sectors of 2048 bytes.
    pub sectors: u64,
    /// Bytes.
    pub bytes: u64,
    /// Regular files (hard links counted once each).
    pub files: u64,
    /// Directories, the root included.
    pub directories: u64,
    /// Symbolic links.
    pub symlinks: u64,
    /// FIFOs, sockets, devices.
    pub special: u64,
    /// Bytes of file data written (shared extents once).
    pub data_bytes: u64,
    /// Names shortened or made unique in ISO 9660 / Joliet / UDF.
    pub renamed: u64,
    /// Directories moved to `RR_MOVED` (Rock Ridge deep directories).
    pub relocated_dirs: u64,
    /// Files recorded inside their UDF file entry.
    pub udf_embedded: u64,
    /// The areas, in sector order.
    pub areas: Vec<Area>,
    /// Boot entries.
    pub boot: Vec<BootInfo>,
    /// What was left out or changed.
    pub warnings: Vec<String>,
}

/// A run of sectors with content.
#[derive(Debug, Clone)]
pub(crate) struct Region {
    pub start: u64,
    pub sectors: u64,
    pub content: Content,
}

#[derive(Debug, Clone)]
pub(crate) enum Content {
    /// Bytes (a whole number of sectors).
    Meta(Vec<u8>),
    /// A data item.
    Data(usize),
}

/// A laid-out image, ready to be written.
#[derive(Debug, Clone)]
pub struct Plan {
    pub(crate) regions: Vec<Region>,
    pub(crate) data: Vec<DataItem>,
    pub(crate) total: u64,
    pub(crate) summary: Summary,
    pub(crate) roots: Vec<PathBuf>,
}

impl Plan {
    /// Sectors of 2048 bytes.
    pub fn sectors(&self) -> u64 {
        self.total
    }

    /// Image size in bytes.
    pub fn size_bytes(&self) -> u64 {
        self.total * SECTOR
    }

    /// What the image holds.
    pub fn summary(&self) -> &Summary {
        &self.summary
    }

    /// Paths the image reads file data from.
    pub fn input_paths(&self) -> Vec<PathBuf> {
        self.data
            .iter()
            .filter_map(|d| match &d.source {
                Source::Path(p) => Some(p.clone()),
                _ => None,
            })
            .collect()
    }
}

fn push_meta(regions: &mut Vec<Region>, start: u64, mut bytes: Vec<u8>) {
    let n = sectors(bytes.len() as u64).max(1);
    bytes.resize((n * SECTOR) as usize, 0);
    regions.push(Region {
        start,
        sectors: n,
        content: Content::Meta(bytes),
    });
}

fn invalid(m: impl Into<String>) -> MasterError {
    MasterError::Invalid(m.into())
}

fn check_options(o: &Options) -> Result<(), MasterError> {
    if !o.iso9660 && o.udf.is_none() {
        return Err(invalid("no file system selected (ISO 9660 or UDF)"));
    }
    if o.iso9660 && !(1..=3).contains(&o.iso_level) {
        return Err(invalid(format!(
            "ISO 9660 level {} (1, 2 or 3)",
            o.iso_level
        )));
    }
    if !o.iso9660 && (o.joliet || o.rock_ridge) {
        return Err(invalid(
            "Joliet and Rock Ridge extend ISO 9660, which is off",
        ));
    }
    if !o.iso9660 && !o.boot.is_empty() {
        return Err(invalid("El Torito needs ISO 9660"));
    }
    if o.boot.len() > 30 {
        return Err(invalid("at most 30 boot entries fit the boot catalog"));
    }
    if let Some(h) = &o.hybrid {
        if o.boot.is_empty() {
            return Err(invalid("a hybrid image needs a boot entry"));
        }
        if h.scheme == PartitionScheme::Gpt && !o.boot.iter().any(|b| b.platform == Platform::Efi) {
            return Err(invalid("a GPT hybrid image needs a UEFI boot entry"));
        }
        if h.mbr_code.as_ref().is_some_and(|c| c.len() > 440) {
            return Err(invalid("MBR boot code is at most 440 bytes"));
        }
    }
    if o.ids.volume.is_empty() {
        return Err(invalid("empty volume identifier"));
    }
    Ok(())
}

/// Mark files too large for the chosen file systems.
fn oversize(fl: &mut Flat, o: &Options, warnings: &mut Vec<String>) -> Result<(), MasterError> {
    let iso_max = if o.iso_level == 3 {
        u64::MAX
    } else {
        iso::MAX_SINGLE
    };
    for i in 0..fl.nodes.len() {
        // A UDF link target is recorded per path component, each at most 255
        // CS0 bytes: a longer component would change the target, so the link
        // is left out of the UDF tree (Rock Ridge records it whole).
        if let FKind::Symlink(target) = &fl.nodes[i].kind {
            if o.udf.is_some() && fl.nodes[i].udf && !udf::link_fits(target) {
                fl.nodes[i].udf = false;
                warnings.push(format!(
                    "{}: a link target component is longer than UDF records \
                     (255 bytes, ECMA-167 4/14.16.1); left out of the UDF tree",
                    fl.path(i)
                ));
            }
            continue;
        }
        let FKind::File { size, .. } = fl.nodes[i].kind else {
            continue;
        };
        let iso_big = o.iso9660 && size > iso_max;
        let udf_big = o.udf.is_some() && size > udf::MAX_FILE;
        if !iso_big && !udf_big {
            continue;
        }
        let p = fl.path(i);
        let why = if iso_big {
            format!("{p}: {size} bytes needs ISO 9660 level 3 (several extents) or UDF")
        } else {
            format!("{p}: {size} bytes is more than this UDF writer records")
        };
        match o.oversize {
            Oversize::Error => return Err(MasterError::TooLarge(why)),
            Oversize::Skip => {
                fl.nodes[i].iso = false;
                fl.nodes[i].udf = false;
                warnings.push(format!("{why}; left out"));
            }
            Oversize::UdfOnly => {
                if udf_big || o.udf.is_none() {
                    return Err(MasterError::TooLarge(why));
                }
                fl.nodes[i].iso = false;
                warnings.push(format!("{why}; recorded in UDF only"));
            }
        }
    }
    Ok(())
}

fn resolve_boot(
    fl: &mut Flat,
    o: &Options,
    warnings: &mut Vec<String>,
) -> Result<Vec<Resolved>, MasterError> {
    let mut out = Vec::new();
    for b in &o.boot {
        let (data, size, name) = match &b.image {
            BootImage::Tree(p) => {
                let n = fl
                    .find(p)
                    .ok_or_else(|| invalid(format!("boot image '{p}' is not in the tree")))?;
                match fl.nodes[n].kind {
                    FKind::File {
                        data: Some(d),
                        size,
                    } if fl.nodes[n].iso => (d, size, fl.path(n)),
                    _ => {
                        return Err(invalid(format!(
                            "boot image '{p}' must be a non-empty regular file in the ISO 9660 tree"
                        )))
                    }
                }
            }
            BootImage::External { name, source } => {
                let size = source.size().map_err(|e| MasterError::Io {
                    context: format!("cannot stat boot image {name}"),
                    error: e,
                })?;
                if size == 0 {
                    return Err(invalid(format!("boot image {name} is empty")));
                }
                if size > u64::from(u32::MAX) {
                    return Err(invalid(format!("boot image {name} is larger than 4 GiB")));
                }
                let d = fl.add_data(source.clone(), size, name.clone(), i32::MAX);
                (d, size, name.clone())
            }
        };
        fl.data[data].used = true;
        let whole = size.div_ceil(512);
        let load = match (b.load_size, b.platform) {
            (Some(n), _) => n,
            (None, Platform::Bios) => 4,
            (None, Platform::Efi) if whole > u64::from(u16::MAX) => {
                warnings.push(format!(
                    "UEFI boot image {name}: {whole} sectors do not fit the 16-bit sector count; \
                     recorded as 0 (the image extends to the end of the medium)"
                ));
                0
            }
            (None, Platform::Efi) => whole as u16,
        };
        let info_csum = if b.boot_info_table {
            if size < 64 {
                return Err(invalid(format!(
                    "boot image {name}: a boot information table needs at least 64 bytes"
                )));
            }
            if fl.data[data].patch.is_some() || out.iter().any(|r: &Resolved| r.data == data) {
                return Err(invalid(format!("boot image {name} is listed twice")));
            }
            let bytes = fl.data[data].source.read_all(size, 64 << 20)?;
            Some(boot::info_checksum(&bytes))
        } else {
            None
        };
        out.push(Resolved {
            platform: b.platform,
            data,
            load,
            size,
            info_csum,
            name,
        });
    }
    Ok(out)
}

/// Lay out an image.
pub fn plan(tree: &Tree, o: &Options) -> Result<Plan, MasterError> {
    check_options(o)?;
    let mut warnings = Vec::new();
    let mut fl = Flat::new(tree)?;
    oversize(&mut fl, o, &mut warnings)?;
    let boots = resolve_boot(&mut fl, o, &mut warnings)?;
    let vt = o.volume_time;

    let primary = if o.iso9660 {
        Some(IsoTree::build(
            &mut fl,
            false,
            o.rock_ridge,
            o.iso_level,
            &mut warnings,
        )?)
    } else {
        None
    };
    let joliet = if o.iso9660 && o.joliet {
        Some(IsoTree::build(
            &mut fl,
            true,
            false,
            o.iso_level,
            &mut warnings,
        )?)
    } else {
        None
    };
    let udf_tree = match o.udf {
        Some(rev) => Some(UdfTree::build(&mut fl, rev, o.udf_embed && !o.iso9660)?),
        None => None,
    };
    for t in [&primary, &joliet].into_iter().flatten() {
        if t.omitted > 0 {
            warnings.push(format!(
                "{} symbolic link(s) / special file(s) left out of the {} tree (needs Rock Ridge)",
                t.omitted,
                if t.joliet { "Joliet" } else { "ISO 9660" }
            ));
        }
    }

    // Measure the ISO directories (their lengths do not depend on locations).
    let measure = |t: &IsoTree| -> (Vec<u64>, u64) {
        let zero = vec![(0u64, 0u64); t.dirs.len()];
        let mut pool = CePool::new(0);
        let dirs = t.serialize(&fl, &zero, vt, &mut pool);
        (
            dirs.iter().map(|d| d.len() as u64 / SECTOR).collect(),
            pool.blocks(),
        )
    };
    let p_sizes = primary.as_ref().map(measure);
    let j_sizes = joliet.as_ref().map(measure);

    // Allocation.
    let mut areas: Vec<Area> = Vec::new();
    let mut area = |name: &str, first: u64, n: u64| {
        if n > 0 {
            areas.push(Area {
                name: name.into(),
                first_sector: first,
                sectors: n,
            });
        }
    };
    area("system area", 0, 16);
    let mut cur = 16u64;
    let mut next = |n: u64| {
        let s = cur;
        cur += n;
        s
    };
    let pvd_sec = o.iso9660.then(|| next(1));
    let brvd_sec = (!boots.is_empty()).then(|| next(1));
    let svd_sec = joliet.as_ref().map(|_| next(1));
    let term_sec = o.iso9660.then(|| next(1));
    let vrs_sec = udf_tree.as_ref().map(|_| next(3));
    area("volume descriptors", 16, cur - 16);
    if udf_tree.is_some() {
        area("UDF main volume descriptor sequence", udf::MAIN_VDS, 6);
        area(
            "UDF reserve volume descriptor sequence",
            udf::RESERVE_VDS,
            6,
        );
        area("UDF logical volume integrity", udf::LVIS, 2);
        area("UDF anchor", udf::ANCHOR, 1);
        cur = udf::ANCHOR + 1;
    }
    let part_start = cur;
    let rev = o.udf;
    let meta_variant = rev.is_some_and(|r| r.metadata());
    let mut meta_files: Option<MetaFiles> = None;
    let mut udf_area_sec = 0u64;
    if let Some(u) = &udf_tree {
        if meta_variant {
            let blocks = u.meta_blocks.div_ceil(udf::META_UNIT) * udf::META_UNIT;
            meta_files = Some(MetaFiles {
                main_fe: 0,
                mirror_fe: 1,
                main_start: udf::META_UNIT as u32,
                mirror_start: 0,
                blocks,
            });
            area("UDF metadata file entries", part_start, 2);
            udf_area_sec = part_start + udf::META_UNIT;
            area(
                "UDF metadata (file set, entries, directories)",
                udf_area_sec,
                blocks,
            );
            cur = udf_area_sec + blocks;
        } else {
            udf_area_sec = part_start;
            area(
                "UDF file set, entries, directories",
                part_start,
                u.meta_blocks,
            );
            cur = part_start + u.meta_blocks;
        }
    }
    // ISO 9660 structures.
    struct IsoPlace {
        l: u64,
        m: u64,
        pt_size: u64,
        dirs: Vec<(u64, u64)>,
        pool: u64,
    }
    let mut place_iso = |t: &IsoTree, sizes: &(Vec<u64>, u64), label: &str, cur: &mut u64| {
        let zero = vec![(0u64, 0u64); t.dirs.len()];
        let pt_size = t.path_table(&zero, false).len() as u64;
        let pt_sec = sectors(pt_size).max(1);
        let l = *cur;
        let m = l + pt_sec;
        area(&format!("{label} path tables (L, M)"), l, 2 * pt_sec);
        *cur = m + pt_sec;
        let first = *cur;
        let mut dirs = Vec::with_capacity(t.dirs.len());
        for &n in &sizes.0 {
            dirs.push((*cur, n * SECTOR));
            *cur += n;
        }
        area(&format!("{label} directories"), first, *cur - first);
        let pool = *cur;
        area("Rock Ridge continuation areas", pool, sizes.1);
        *cur += sizes.1;
        IsoPlace {
            l,
            m,
            pt_size,
            dirs,
            pool,
        }
    };
    let p_place = primary
        .as_ref()
        .map(|t| place_iso(t, p_sizes.as_ref().expect("measured"), "ISO 9660", &mut cur));
    let j_place = joliet
        .as_ref()
        .map(|t| place_iso(t, j_sizes.as_ref().expect("measured"), "Joliet", &mut cur));
    let catalog_sec = (!boots.is_empty()).then(|| {
        let s = cur;
        cur += 1;
        s
    });
    if let Some(s) = catalog_sec {
        area("El Torito boot catalog", s, 1);
    }
    // File data: boot images first, then by priority, then in tree order.
    let mut order: Vec<usize> = (0..fl.data.len()).filter(|&d| fl.data[d].used).collect();
    order.sort_by_key(|&d| (std::cmp::Reverse(fl.data[d].priority), d));
    let data_start = cur;
    let mut data_bytes = 0u64;
    for &d in &order {
        fl.data[d].sector = cur;
        cur += sectors(fl.data[d].size);
        data_bytes += fl.data[d].size;
    }
    area("file data", data_start, cur - data_start);
    if let Some(m) = &mut meta_files {
        let rel = (cur - part_start).div_ceil(udf::META_UNIT) * udf::META_UNIT;
        cur = part_start + rel;
        m.mirror_start = rel as u32;
        area("UDF metadata mirror", cur, m.blocks);
        cur += m.blocks;
    }
    let part_len = cur - part_start;
    // Tail: hybrid padding, UDF anchors, GPT backup.
    let gpt = o
        .hybrid
        .as_ref()
        .is_some_and(|h| h.scheme == PartitionScheme::Gpt);
    let tail = if udf_tree.is_some() {
        257
    } else if gpt {
        9
    } else {
        0
    };
    let mut pad = 0;
    if o.hybrid.is_some() {
        let unit = 512; // 1 MiB
        pad = (unit - (cur + tail) % unit) % unit;
    }
    if pad > 0 {
        area("padding", cur, pad);
    }
    let tail_start = cur + pad;
    let total = tail_start + tail;
    if total > u64::from(u32::MAX) {
        return Err(MasterError::TooLarge(format!(
            "{total} sectors; ISO 9660 and UDF address at most 2^32 sectors"
        )));
    }
    if udf_tree.is_some() {
        area("UDF anchor (N-256)", tail_start, 1);
        if !gpt {
            area("UDF anchor (N)", total - 1, 1);
        }
    }
    if gpt {
        area("GPT backup", total - 9, 9);
    }

    // Serialise.
    let mut regions: Vec<Region> = Vec::new();
    let mut system = vec![0u8; 16 * SECTOR as usize];
    let p_dirs = match (&primary, &p_place) {
        (Some(t), Some(pl)) => {
            let mut pool = CePool::new(pl.pool);
            let dirs = t.serialize(&fl, &pl.dirs, vt, &mut pool);
            for (d, bytes) in dirs.into_iter().enumerate() {
                debug_assert_eq!(bytes.len() as u64, pl.dirs[d].1);
                push_meta(&mut regions, pl.dirs[d].0, bytes);
            }
            if !pool.data.is_empty() {
                push_meta(&mut regions, pl.pool, pool.data);
            }
            push_meta(&mut regions, pl.l, t.path_table(&pl.dirs, false));
            push_meta(&mut regions, pl.m, t.path_table(&pl.dirs, true));
            Some(t.root_record(&fl, &pl.dirs, vt))
        }
        _ => None,
    };
    let j_root = match (&joliet, &j_place) {
        (Some(t), Some(pl)) => {
            let mut pool = CePool::new(pl.pool);
            let dirs = t.serialize(&fl, &pl.dirs, vt, &mut pool);
            for (d, bytes) in dirs.into_iter().enumerate() {
                push_meta(&mut regions, pl.dirs[d].0, bytes);
            }
            push_meta(&mut regions, pl.l, t.path_table(&pl.dirs, false));
            push_meta(&mut regions, pl.m, t.path_table(&pl.dirs, true));
            Some(t.root_record(&fl, &pl.dirs, vt))
        }
        _ => None,
    };
    if let (Some(s), Some(root), Some(pl)) = (pvd_sec, p_dirs, &p_place) {
        push_meta(
            &mut regions,
            s,
            iso::volume_descriptor(&Vd {
                joliet: false,
                ids: &o.ids,
                volume_sectors: total,
                path_table_size: pl.pt_size,
                l_table: pl.l,
                m_table: pl.m,
                root,
                time: vt,
            }),
        );
    }
    if let (Some(s), Some(root), Some(pl)) = (svd_sec, j_root, &j_place) {
        push_meta(
            &mut regions,
            s,
            iso::volume_descriptor(&Vd {
                joliet: true,
                ids: &o.ids,
                volume_sectors: total,
                path_table_size: pl.pt_size,
                l_table: pl.l,
                m_table: pl.m,
                root,
                time: vt,
            }),
        );
    }
    if let Some(s) = term_sec {
        push_meta(&mut regions, s, iso::terminator());
    }
    // El Torito.
    let mut boot_info = Vec::new();
    if let (Some(b), Some(c)) = (brvd_sec, catalog_sec) {
        push_meta(&mut regions, b, boot::brvd(c as u32));
        push_meta(&mut regions, c, boot::catalog(&boots, &fl.data));
        for r in &boots {
            let sector = fl.data[r.data].sector;
            if let Some(csum) = r.info_csum {
                let t = boot::info_table(
                    pvd_sec.unwrap_or(16) as u32,
                    sector as u32,
                    r.size as u32,
                    csum,
                );
                fl.data[r.data].patch = Some((8, t));
            }
            boot_info.push(BootInfo {
                platform: r.platform,
                image: r.name.clone(),
                sector,
                size: r.size,
                load_sectors: r.load,
                boot_info_table: r.info_csum.is_some(),
            });
        }
    }
    // UDF.
    if let (Some(u), Some(rev)) = (&udf_tree, rev) {
        let ctx = udf::Ctx {
            ids: &o.ids,
            vt,
            part_start,
            meta_pref: u16::from(meta_variant),
        };
        let meta = u.meta_area(&fl, &ctx);
        let vol = udf::Volume {
            rev,
            ids: &o.ids,
            vt,
            part_start,
            part_len,
            meta: meta_files,
            files: u.files,
            dirs: u.dirs,
            next_uid: u.next_uid,
        };
        if let Some(m) = meta_files {
            push_meta(&mut regions, part_start, vol.metadata_fe(false));
            push_meta(&mut regions, part_start + 1, vol.metadata_fe(true));
            push_meta(
                &mut regions,
                part_start + u64::from(m.mirror_start),
                meta.clone(),
            );
        }
        push_meta(&mut regions, udf_area_sec, meta);
        if let Some(s) = vrs_sec {
            push_meta(&mut regions, s, vol.vrs());
        }
        push_meta(&mut regions, udf::MAIN_VDS, vol.vds(udf::MAIN_VDS));
        push_meta(&mut regions, udf::RESERVE_VDS, vol.vds(udf::RESERVE_VDS));
        push_meta(&mut regions, udf::LVIS, vol.lvid());
        push_meta(&mut regions, udf::ANCHOR, vol.avdp(udf::ANCHOR));
        push_meta(&mut regions, tail_start, vol.avdp(tail_start));
        if !gpt {
            push_meta(&mut regions, total - 1, vol.avdp(total - 1));
        }
    }
    // Hybrid system area.
    if let Some(h) = &o.hybrid {
        let seed = fnv64(vt.secs as u64, o.ids.volume.as_bytes()) ^ total;
        let signature = seed as u32;
        let efi = boots.iter().find(|b| b.platform == Platform::Efi);
        let esp = efi.map(|e| (fl.data[e.data].sector * 4, e.size.div_ceil(512)));
        let total512 = total * 4;
        match h.scheme {
            PartitionScheme::Mbr => {
                let mut parts = vec![boot::MbrPart {
                    active: boots.iter().any(|b| b.platform == Platform::Bios),
                    ptype: 0x17,
                    start: 0,
                    count: total512,
                }];
                if let Some((s, n)) = esp {
                    parts.push(boot::MbrPart {
                        active: false,
                        ptype: 0xEF,
                        start: s,
                        count: n,
                    });
                }
                let m = boot::mbr(h.mbr_code.as_deref(), signature, &parts);
                system[..512].copy_from_slice(&m);
            }
            PartitionScheme::Gpt => {
                let (s, n) = esp.expect("checked: a UEFI entry exists");
                let part = boot::GptPart {
                    type_guid: boot::ESP_TYPE,
                    guid: boot::guid(seed, b"esp"),
                    first: s,
                    last: s + n.max(1) - 1,
                    name: "EFI system partition".into(),
                };
                let (primary_gpt, backup) = boot::gpt(total512, boot::guid(seed, b"disk"), &[part]);
                let m = boot::mbr(
                    h.mbr_code.as_deref(),
                    signature,
                    &[boot::MbrPart {
                        active: false,
                        ptype: 0xEE,
                        start: 1,
                        count: total512 - 1,
                    }],
                );
                system[..512].copy_from_slice(&m);
                system[512..512 + primary_gpt.len()].copy_from_slice(&primary_gpt);
                let mut last = vec![0u8; 9 * SECTOR as usize];
                let off = last.len() - backup.len();
                last[off..].copy_from_slice(&backup);
                push_meta(&mut regions, total - 9, last);
            }
        }
    }
    if system.iter().any(|&b| b != 0) {
        push_meta(&mut regions, 0, system);
    }
    for &d in &order {
        regions.push(Region {
            start: fl.data[d].sector,
            sectors: sectors(fl.data[d].size),
            content: Content::Data(d),
        });
    }
    regions.sort_by_key(|r| r.start);
    for w in regions.windows(2) {
        if w[0].start + w[0].sectors > w[1].start {
            return Err(MasterError::Invalid(format!(
                "internal layout error: sectors {}+{} and {} overlap",
                w[0].start, w[0].sectors, w[1].start
            )));
        }
    }
    if regions.last().is_some_and(|r| r.start + r.sectors > total) {
        return Err(MasterError::Invalid(
            "internal layout error: past the end".into(),
        ));
    }
    areas.sort_by_key(|a| a.first_sector);

    let count = |f: fn(&FKind) -> bool| -> u64 {
        fl.nodes
            .iter()
            .filter(|n| (n.iso || n.udf) && f(&n.kind))
            .count() as u64
    };
    let renamed = primary.as_ref().map_or(0, |t| t.renamed)
        + joliet.as_ref().map_or(0, |t| t.renamed)
        + udf_tree.as_ref().map_or(0, |t| t.renamed);
    let summary = Summary {
        file_systems: o.describe(),
        volume_id: o.ids.volume.clone(),
        volume_time: vt.to_string(),
        sectors: total,
        bytes: total * SECTOR,
        files: count(|k| matches!(k, FKind::File { .. })),
        directories: count(|k| matches!(k, FKind::Dir)),
        symlinks: count(|k| matches!(k, FKind::Symlink(_))),
        special: count(|k| matches!(k, FKind::Special(_))),
        data_bytes,
        renamed,
        relocated_dirs: primary.as_ref().map_or(0, |t| t.relocated),
        udf_embedded: udf_tree.as_ref().map_or(0, |t| t.embedded),
        areas,
        boot: boot_info,
        warnings,
    };
    Ok(Plan {
        regions,
        data: fl.data,
        total,
        summary,
        roots: tree.scanned_roots().to_vec(),
    })
}
