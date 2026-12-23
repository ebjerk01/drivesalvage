// SPDX-License-Identifier: GPL-3.0-or-later
//! Read-only readers for Android storage: flash dumps and images of whole
//! devices (GPT with Android partition names and A/B slots), sparse images
//! ([`sparse`]), dynamic partitions in `super` ([`lp`]), boot images
//! ([`boot`], with [`cpio`] ramdisks and DTBs), Verified Boot metadata
//! ([`vbmeta`]), `adb backup` files ([`backup`]) and userdata encryption
//! detection ([`crypto`]). The file systems Android uses (ext4, F2FS,
//! EROFS) are read by `drivesalvage-diskfs`.
//!
//! Layers compose: a [`Layer`] is a byte-addressed reader with its size
//! and its unrescued byte ranges; [`expand`] turns a sparse image into its
//! expanded layer, [`open_partition`] picks a GPT partition or a logical
//! partition of a `super` by name (looking through a GPT `super`
//! partition too), and [`inspect`] says what a layer holds.
//!
//! Provenance: original code over the modules, each of which cites the
//! public documentation it was written from. No AOSP code was read.
//!
//! # Safety
//!
//! Everything here only reads. Nothing is decrypted: FDE, FBE, metadata
//! encryption and encrypted backups are detected and reported. AVB data is
//! parsed and checked, never patched.

pub mod backup;
pub mod boot;
mod bytes;
pub mod compress;
pub mod cpio;
pub mod crypto;
pub mod gpt;
pub mod lp;
pub mod sparse;
pub mod tar;
#[doc(hidden)]
pub mod testimg;
pub mod vbmeta;

use std::io::{self, Read, Seek, SeekFrom};

use drivesalvage_discfs::{BadRanges, ByteRange, DiscImage};
use drivesalvage_diskfs::partition::{self, PartitionTable, Window};
use drivesalvage_diskfs::{probe_volume, FsKind};
use serde::Serialize;

/// A reader the layers can own.
pub trait ReadSeek: Read + Seek + Send {}
impl<T: Read + Seek + Send> ReadSeek for T {}

/// A boxed [`ReadSeek`].
pub type Reader = Box<dyn ReadSeek>;

/// A byte-addressed view: a file, a device, or something inside them.
pub struct Layer {
    /// The bytes.
    pub reader: Reader,
    /// How many.
    pub len: u64,
    /// Bytes not rescued (or not available), in this layer's positions.
    pub bad: BadRanges,
    /// How it was reached (`sparse`, `gpt:super`, `lp:system_a`, ...).
    pub path: Vec<String>,
}

impl std::fmt::Debug for Layer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Layer")
            .field("len", &self.len)
            .field("bad", &self.bad.ranges().len())
            .field("path", &self.path)
            .finish()
    }
}

impl Layer {
    /// A layer over `reader` (its length found by seeking to the end).
    pub fn new(mut reader: Reader, bad: BadRanges) -> io::Result<Layer> {
        let len = reader.seek(SeekFrom::End(0))?;
        Ok(Layer {
            reader,
            len,
            bad,
            path: Vec::new(),
        })
    }

    /// Up to `n` bytes at `pos` (fewer at the end).
    pub fn peek(&mut self, pos: u64, n: usize) -> io::Result<Vec<u8>> {
        let n = (n as u64).min(self.len.saturating_sub(pos)) as usize;
        let mut v = vec![0u8; n];
        self.reader.seek(SeekFrom::Start(pos))?;
        let mut got = 0;
        while got < n {
            match self.reader.read(&mut v[got..]) {
                Ok(0) => break,
                Ok(k) => got += k,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        v.truncate(got);
        Ok(v)
    }

    /// This layer as a [`DiscImage`] for the file system readers.
    pub fn image(&mut self) -> io::Result<DiscImage<&mut Reader>> {
        DiscImage::new(&mut self.reader, 0, self.bad.clone())
    }

    /// Display form of [`Layer::path`].
    pub fn path_text(&self) -> String {
        if self.path.is_empty() {
            "(whole image)".into()
        } else {
            self.path.join(" > ")
        }
    }
}

/// What a layer holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Content {
    /// An Android sparse image.
    Sparse,
    /// A `super` partition (LP metadata).
    Super,
    /// A boot / init_boot image.
    Boot,
    /// A vendor_boot image.
    VendorBoot,
    /// A vbmeta partition.
    Vbmeta,
    /// A DTBO partition (dt_table).
    Dtbo,
    /// An `adb backup` file.
    Backup,
    /// A disk with a partition table.
    PartitionTable,
    /// A file system.
    FileSystem,
    /// An Android FDE crypto footer only (a footer partition).
    CryptoFooter,
    /// Nothing recognised.
    Unknown,
}

/// Recognise a layer's content from its first bytes (and, for file
/// systems and partition tables, the readers' probes).
pub fn identify(l: &mut Layer) -> (Content, Option<FsKind>) {
    let head = l.peek(0, 8192).unwrap_or_default();
    if sparse::is_sparse(&head) {
        return (Content::Sparse, None);
    }
    if backup::is_backup(&head) {
        return (Content::Backup, None);
    }
    if head.starts_with(boot::VENDOR_MAGIC) {
        return (Content::VendorBoot, None);
    }
    if head.starts_with(boot::BOOT_MAGIC) {
        return (Content::Boot, None);
    }
    if head.starts_with(vbmeta::MAGIC) {
        return (Content::Vbmeta, None);
    }
    if compress::format_of(&head) == "dtbo-table" {
        return (Content::Dtbo, None);
    }
    if lp::is_super(&head) {
        return (Content::Super, None);
    }
    if crypto::fde_footer(&head).is_some() {
        return (Content::CryptoFooter, None);
    }
    if let Ok(mut img) = l.image() {
        if let Some(k) = probe_volume(&mut img) {
            return (Content::FileSystem, Some(k));
        }
        let t = partition::read(&mut img);
        if t.scheme == "gpt" || t.scheme == "mbr" {
            return (Content::PartitionTable, None);
        }
    }
    (Content::Unknown, None)
}

/// A short name for what a layer holds (for partition listings).
pub fn describe(l: &mut Layer) -> String {
    match identify(l) {
        (Content::FileSystem, Some(k)) => k.name().to_string(),
        (Content::Sparse, _) => "sparse image".into(),
        (Content::Super, _) => "super (dynamic partitions)".into(),
        (Content::Boot, _) => {
            let h = l.peek(0, 4096).unwrap_or_default();
            let mut peek = |_: u64, _: usize| Vec::new();
            match boot::parse(&h, l.len, &mut peek) {
                Ok(b) => format!("{} image v{}", b.kind, b.header_version),
                Err(_) => "boot image (damaged header)".into(),
            }
        }
        (Content::VendorBoot, _) => "vendor_boot image".into(),
        (Content::Vbmeta, _) => "AVB vbmeta".into(),
        (Content::Dtbo, _) => "DTBO table".into(),
        (Content::Backup, _) => "Android backup".into(),
        (Content::PartitionTable, _) => "partition table".into(),
        (Content::CryptoFooter, _) => "FDE crypto footer".into(),
        _ => {
            let h = l.peek(0, 4096).unwrap_or_default();
            if !h.is_empty() && h.iter().all(|&b| b == 0) {
                "empty (zeros)".into()
            } else if l.len >= 64 {
                let t = l.peek(l.len - 64, 64).unwrap_or_default();
                if vbmeta::footer(&t).is_some() {
                    "data with an AVB footer".into()
                } else {
                    "unknown".into()
                }
            } else {
                "unknown".into()
            }
        }
    }
}

/// The expanded image of a sparse layer (unchanged when not sparse).
pub fn expand(mut l: Layer) -> Result<(Layer, Option<sparse::SparseImage>), String> {
    let head = l.peek(0, 28).map_err(|e| e.to_string())?;
    if !sparse::is_sparse(&head) {
        return Ok((l, None));
    }
    let sr = sparse::SparseReader::new(l.reader, l.len, &l.bad)?;
    let info = sr.image().clone();
    let mut path = l.path;
    path.push("sparse".into());
    Ok((
        Layer {
            len: info.size,
            bad: info.bad_ranges(),
            reader: Box::new(sr),
            path,
        },
        Some(info),
    ))
}

/// The partition table of a layer.
pub fn table(l: &mut Layer) -> Option<PartitionTable> {
    let mut img = l.image().ok()?;
    let t = partition::read(&mut img);
    (t.scheme == "gpt" || t.scheme == "mbr").then_some(t)
}

/// The LP metadata of a layer that is a `super` partition.
pub fn super_of(l: &mut Layer, slot: u32) -> Result<lp::Super, String> {
    let len = l.len;
    lp::read(&mut l.reader, len, &l.bad, slot)
}

fn sub_bad(bad: &BadRanges, off: u64, len: u64) -> BadRanges {
    BadRanges::from_ranges(
        bad.intersect(off, off.saturating_add(len))
            .into_iter()
            .map(|r| ByteRange::new(r.start - off, r.end - off)),
    )
}

/// The partition named `name` inside `l`: a GPT partition (by name, or by
/// number), or a logical partition of a `super` (the layer itself, or a
/// GPT partition named `super` / `super_a` / `super_b`). Sparse layers are
/// expanded first. `slot` picks the LP metadata slot.
pub fn open_partition(l: Layer, name: &str, slot: u32) -> Result<Layer, String> {
    let (mut l, _) = expand(l)?;
    let head = l.peek(0, 8192).map_err(|e| e.to_string())?;
    if lp::is_super(&head) {
        let s = super_of(&mut l, slot)?;
        return logical(l, &s, name);
    }
    let t = table(&mut l).ok_or_else(|| {
        "no partition table and no dynamic partitions: give the whole volume (no partition name)"
            .to_string()
    })?;
    let by_num = name.parse::<u32>().ok();
    if let Some(p) = t
        .partitions
        .iter()
        .find(|p| p.name.as_deref() == Some(name) || by_num == Some(p.number))
    {
        let mut path = l.path.clone();
        path.push(format!(
            "{}:{}",
            t.scheme,
            p.name.clone().unwrap_or_else(|| p.number.to_string())
        ));
        let bad = sub_bad(&l.bad, p.offset, p.length);
        let w = Window::new(l.reader, p.offset, p.length).map_err(|e| e.to_string())?;
        let len = p.length.min(l.len.saturating_sub(p.offset));
        return Ok(Layer {
            reader: Box::new(w),
            len,
            bad,
            path,
        });
    }
    // Not a GPT name: look inside a GPT super partition.
    let sup = t
        .partitions
        .iter()
        .find(|p| matches!(p.name.as_deref(), Some("super" | "super_a" | "super_b")));
    if let Some(p) = sup {
        let mut path = l.path.clone();
        path.push(format!("gpt:{}", p.name.clone().unwrap_or_default()));
        let bad = sub_bad(&l.bad, p.offset, p.length);
        let w = Window::new(l.reader, p.offset, p.length).map_err(|e| e.to_string())?;
        let mut inner = Layer {
            reader: Box::new(w),
            len: p.length,
            bad,
            path,
        };
        let s = super_of(&mut inner, slot)?;
        return logical(inner, &s, name);
    }
    let names: Vec<String> = t.partitions.iter().filter_map(|p| p.name.clone()).collect();
    Err(format!(
        "no partition named '{name}' (the table has: {})",
        if names.is_empty() {
            "no named partitions".into()
        } else {
            names.join(", ")
        }
    ))
}

fn logical(l: Layer, s: &lp::Super, name: &str) -> Result<Layer, String> {
    let p = s
        .metadata
        .partitions
        .iter()
        .find(|p| p.name == name)
        .ok_or_else(|| {
            let n: Vec<&str> = s
                .metadata
                .partitions
                .iter()
                .map(|p| p.name.as_str())
                .collect();
            format!(
                "no logical partition named '{name}' (super has: {})",
                n.join(", ")
            )
        })?;
    let bad = lp::partition_bad(p, &l.bad);
    let mut path = l.path;
    path.push(format!("lp:{}", p.name));
    let r = lp::LogicalReader::new(l.reader, p);
    Ok(Layer {
        len: r.size(),
        reader: Box::new(r),
        bad,
        path,
    })
}

/// A [`Window`] over a layer's reader, as its own [`Layer`] (byte
/// `offset`, `len` bytes).
pub fn window(l: Layer, offset: u64, len: u64, label: String) -> Result<Layer, String> {
    let bad = sub_bad(&l.bad, offset, len);
    let mut path = l.path;
    path.push(label);
    let len = len.min(l.len.saturating_sub(offset));
    let w = Window::new(l.reader, offset, len).map_err(|e| e.to_string())?;
    Ok(Layer {
        reader: Box::new(w),
        len,
        bad,
        path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn super_inside_sparse_opens_by_name() {
        let (mut img, offs) = lp::testimg::build(&[("system_a", 8), ("vendor_a", 16)], 2);
        img[offs[1] as usize..offs[1] as usize + 4].copy_from_slice(b"VEND");
        // Make it sparse: raw blocks of 4096 (pad to a block multiple).
        while !img.len().is_multiple_of(4096) {
            img.push(0);
        }
        let blocks = (img.len() / 4096) as u32;
        let mut s = Vec::new();
        s.extend_from_slice(&sparse::MAGIC.to_le_bytes());
        s.extend_from_slice(&1u16.to_le_bytes());
        s.extend_from_slice(&0u16.to_le_bytes());
        s.extend_from_slice(&28u16.to_le_bytes());
        s.extend_from_slice(&12u16.to_le_bytes());
        s.extend_from_slice(&4096u32.to_le_bytes());
        s.extend_from_slice(&blocks.to_le_bytes());
        s.extend_from_slice(&1u32.to_le_bytes());
        s.extend_from_slice(&0u32.to_le_bytes());
        s.extend_from_slice(&0xCAC1u16.to_le_bytes());
        s.extend_from_slice(&0u16.to_le_bytes());
        s.extend_from_slice(&blocks.to_le_bytes());
        s.extend_from_slice(&(12 + img.len() as u32).to_le_bytes());
        s.extend_from_slice(&img);
        let l = Layer::new(Box::new(Cursor::new(s)), BadRanges::new()).unwrap();
        let mut v = open_partition(l, "vendor_a", 0).unwrap();
        assert_eq!(v.len, 16 * 512);
        assert_eq!(v.path, vec!["sparse", "lp:vendor_a"]);
        assert_eq!(&v.peek(0, 4).unwrap(), b"VEND");
        let l = Layer::new(Box::new(Cursor::new(img)), BadRanges::new()).unwrap();
        let e = open_partition(l, "nope", 0).unwrap_err();
        assert!(e.contains("system_a"), "{e}");
    }
}
