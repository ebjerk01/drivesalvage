// SPDX-License-Identifier: GPL-3.0-or-later
//! `android ...`: recovery of Android storage dumps and images: what a dump
//! or image holds (GPT with Android names and A/B slots, sparse images,
//! dynamic partitions, boot images, vbmeta, userdata encryption), file
//! listing and extraction from ext4 / F2FS / EROFS volumes anywhere inside,
//! sparse-to-raw conversion, partition dumps, boot image unpacking, AVB
//! checks and `adb backup` files.
//!
//! Provenance: original code over `drivesalvage-android` and
//! `drivesalvage-diskfs` (each module cites the public documentation it
//! was written from). Inputs are opened read-only; a block device only
//! with `--allow-device-source`. Outputs are created new (never replaced
//! without `--force`). Nothing is decrypted, patched or written to the
//! source.

use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Write};
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};

use serde::Serialize;

use drivesalvage_android::{
    self as android, backup, boot, compress, cpio, crypto, gpt, lp, sparse, vbmeta, Content, Layer,
};
use drivesalvage_discfs::{
    extract_entries, BadRanges, Entry, EntryKind, ExtractOptions, ExtractReport, Status,
};
use drivesalvage_diskfs::{analyze_volume, prepare_entry, FsOptions, FsReport};
use drivesalvage_image::stats::human_bytes;

use crate::salvage::ProgressMode;
use crate::{to_json, Done, TOOL, VERSION};

pub use drivesalvage_android as lib;

pub const HELP: &str = "\
drivesalvage android - Android flash dumps, partition images and backups

USAGE:
    drivesalvage android info <IMAGE> [--partition NAME] [--slot N] [--map MAPFILE]
                       [--allow-device-source] [--json]
    drivesalvage android files <IMAGE> [--partition NAME] [--slot N] [--map MAPFILE]
                       [--allow-device-source] [--json]
    drivesalvage android extract <IMAGE> -o <DIR> [--partition NAME] [--slot N]
                       [--path PREFIX] [--include-damaged] [--force] [--map MAPFILE]
                       [--allow-device-source] [--json] [--progress text|jsonl|none]
    drivesalvage android unsparse <SPARSE> -o <RAW> [--force] [--json]
                       [--progress text|jsonl|none]
    drivesalvage android dump <IMAGE> --partition NAME -o <RAW> [--slot N]
                       [--force] [--allow-device-source] [--json]
                       [--progress text|jsonl|none]
    drivesalvage android boot <IMAGE> [--partition NAME] [-o <DIR>] [--force] [--json]
    drivesalvage android vbmeta <IMAGE> [--partition NAME] [--check <DIR>] [--json]
    drivesalvage android backup <FILE.ab> [-o <DIR>] [--force] [--json]

IMAGE is a whole-device dump (eMMC/UFS, GPT), a partition image, a sparse
image (img2simg / fastboot format, read in place), a super image, a boot,
vendor_boot or init_boot image, or a vbmeta image; or, with
--allow-device-source, a block device (opened read-only). --partition picks
a GPT partition by name or number, or a logical partition inside `super`
(system_a, vendor_b, ...). --slot picks the super metadata slot (0 = _a).

    info       What the image holds: partitions with their Android role and
               content, A/B pairs, dynamic partitions, boot header, vbmeta,
               file systems and userdata encryption (FDE/FBE/metadata).
    files      Every file of the ext4 / F2FS / EROFS volumes (all, or the
               --partition one) with intact / DAMAGED / UNKNOWN status.
               Encrypted (FBE) files are listed as unknown, never decrypted.
    extract    Copy the files out (DIR/<partition>/... for several volumes).
               Compressed EROFS files are decompressed. Never overwrites
               without --force.
    unsparse   Convert a sparse image to a raw image (holes kept sparse),
               checking its CRC32 chunks.
    dump       Copy one partition or logical partition out as a raw image.
    boot       Header, sections, kernel version, ramdisk files and DTBs of a
               boot / vendor_boot / init_boot image; with -o, unpack them
               (kernel, ramdisk, dtb, ramdisk/ tree).
    vbmeta     Verified Boot metadata (from a vbmeta image or an AVB footer):
               algorithm, rollback index, descriptors, whether the vbmeta
               hash matches. --check DIR hashes DIR/<partition>.img against
               the hash and hashtree descriptors. Signatures are reported,
               not verified against a key; nothing is modified.
    backup     List an `adb backup` (.ab) file, or extract it with -o.
               Encrypted backups are recognised and refused.

OPTIONS:
    --partition NAME   GPT partition name or number, or logical partition.
    --slot N           super metadata slot (default 0).
    --map MAPFILE      GNU ddrescue mapfile of a raw dump (default: IMAGE.map
                       when present; --no-map: none).
    --allow-device-source  Accept a block device as IMAGE (read-only).
    -o, --output P     Output directory or file (created new).
    --path PREFIX      extract: only this file or folder.
    --include-damaged  extract: also damaged files (holes zero-filled).
    --force            Replace existing output files.
    --progress P       text on stderr (default), jsonl on stdout, none.
    --json             Machine-readable output.

See docs/ANDROID.md.
";

/// Which subcommand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sub {
    Info,
    Files,
    Extract,
    Unsparse,
    Dump,
    Boot,
    Vbmeta,
    Backup,
}

/// Parsed arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args {
    pub sub: Sub,
    pub image: PathBuf,
    pub partition: Option<String>,
    pub slot: u32,
    pub map: Option<PathBuf>,
    pub no_map: bool,
    pub allow_device: bool,
    pub out: Option<PathBuf>,
    pub check: Option<PathBuf>,
    pub path: Option<String>,
    pub include_damaged: bool,
    pub force: bool,
    pub json: bool,
    pub progress: ProgressMode,
}

fn usage(msg: impl Into<String>) -> Done {
    Done {
        out: String::new(),
        err: format!("{}\n\n{HELP}", msg.into()),
        code: 2,
    }
}

/// Parse the words after `android`. `Ok(None)`: help.
pub fn parse(args: &[String]) -> Result<Option<Args>, String> {
    let mut it = args.iter().map(String::as_str);
    let sub = match it.next() {
        Some("info") => Sub::Info,
        Some("files") => Sub::Files,
        Some("extract") => Sub::Extract,
        Some("unsparse") => Sub::Unsparse,
        Some("dump") => Sub::Dump,
        Some("boot") => Sub::Boot,
        Some("vbmeta") => Sub::Vbmeta,
        Some("backup") => Sub::Backup,
        Some("-h" | "--help" | "help") | None => return Ok(None),
        Some(s) => {
            return Err(format!(
                "android: unknown subcommand '{s}' (expected info, files, extract, unsparse, \
                 dump, boot, vbmeta or backup)"
            ))
        }
    };
    let mut a = Args {
        sub,
        image: PathBuf::new(),
        partition: None,
        slot: 0,
        map: None,
        no_map: false,
        allow_device: false,
        out: None,
        check: None,
        path: None,
        include_damaged: false,
        force: false,
        json: false,
        progress: ProgressMode::Text,
    };
    let mut image = None;
    while let Some(w) = it.next() {
        if !w.starts_with('-') || w == "-" {
            if image.replace(PathBuf::from(w)).is_some() {
                return Err("android: only one <IMAGE> may be given".into());
            }
            continue;
        }
        let (flag, inline) = match w.split_once('=') {
            Some((f, v)) if w.starts_with("--") => (f, Some(v.to_string())),
            _ => (w, None),
        };
        let mut value = |name: &str| -> Result<String, String> {
            match &inline {
                Some(v) => Ok(v.clone()),
                None => it
                    .next()
                    .map(str::to_string)
                    .ok_or_else(|| format!("{name} needs a value")),
            }
        };
        let with_out = matches!(
            sub,
            Sub::Extract | Sub::Unsparse | Sub::Dump | Sub::Boot | Sub::Backup
        );
        let with_part = !matches!(sub, Sub::Unsparse | Sub::Backup);
        match flag {
            "-h" | "--help" => return Ok(None),
            "--json" => a.json = true,
            "--partition" if with_part => a.partition = Some(value("--partition")?),
            "--slot" if with_part => {
                let v = value("--slot")?;
                a.slot = v
                    .parse()
                    .map_err(|_| format!("--slot: '{v}' is not a number"))?;
            }
            "--map" => a.map = Some(PathBuf::from(value("--map")?)),
            "--no-map" => a.no_map = true,
            "--allow-device-source" => a.allow_device = true,
            "-o" | "--output" if with_out => a.out = Some(PathBuf::from(value("-o")?)),
            "--check" if sub == Sub::Vbmeta => a.check = Some(PathBuf::from(value("--check")?)),
            "--path" if sub == Sub::Extract => {
                a.path = Some(format!("/{}", value("--path")?.trim_matches('/')))
            }
            "--include-damaged" if sub == Sub::Extract => a.include_damaged = true,
            "--force" if with_out => a.force = true,
            "--progress" => {
                a.progress = match value("--progress")?.as_str() {
                    "text" => ProgressMode::Text,
                    "jsonl" => ProgressMode::Jsonl,
                    "none" => ProgressMode::None,
                    v => return Err(format!("unknown --progress '{v}'")),
                }
            }
            f => return Err(format!("android: unknown option '{f}'")),
        }
    }
    a.image = image.ok_or("android: missing <IMAGE>")?;
    if matches!(sub, Sub::Extract | Sub::Unsparse | Sub::Dump) && a.out.is_none() {
        return Err("android: missing -o <OUTPUT>".into());
    }
    if sub == Sub::Dump && a.partition.is_none() {
        return Err("android dump: missing --partition NAME".into());
    }
    if a.map.is_some() && a.no_map {
        return Err("android: give --map or --no-map, not both".into());
    }
    Ok(Some(a))
}

/// The input, ready to be (re)opened as a [`Layer`].
#[derive(Debug, Clone)]
pub struct Input {
    pub path: PathBuf,
    pub bad: BadRanges,
    pub map: Option<PathBuf>,
    pub device: bool,
}

impl Input {
    /// Check and describe the input (regular file, or block device when
    /// allowed) and load its mapfile.
    pub fn new(
        path: &Path,
        map: Option<&Path>,
        no_map: bool,
        allow_device: bool,
    ) -> Result<Input, String> {
        let m = fs::metadata(path).map_err(|e| format!("cannot stat {}: {e}", path.display()))?;
        let device = m.file_type().is_block_device();
        if device && !allow_device {
            return Err(format!(
                "{} is a block device: reading a device needs --allow-device-source \
                 (it is opened read-only)",
                path.display()
            ));
        }
        if !device && !m.is_file() {
            return Err(format!(
                "{} is not a regular file or block device",
                path.display()
            ));
        }
        let map = match map {
            Some(m) => Some(m.to_path_buf()),
            None if !no_map && !device => crate::disk::find_map(path),
            None => None,
        };
        let bad = match &map {
            Some(m) => BadRanges::from_mapfile(&crate::map::load(m)?, 0),
            None => BadRanges::new(),
        };
        Ok(Input {
            path: path.to_path_buf(),
            bad,
            map,
            device,
        })
    }

    /// A fresh layer over the whole input.
    pub fn layer(&self) -> Result<Layer, String> {
        let f = File::open(&self.path)
            .map_err(|e| format!("cannot open {}: {e}", self.path.display()))?;
        Layer::new(
            Box::new(BufReader::with_capacity(1 << 16, f)),
            self.bad.clone(),
        )
        .map_err(|e| format!("cannot read {}: {e}", self.path.display()))
    }

    /// The layer `--partition` names (the whole input, expanded, without one).
    pub fn open(&self, partition: Option<&str>, slot: u32) -> Result<Layer, String> {
        let l = self.layer()?;
        match partition {
            Some(p) => android::open_partition(l, p, slot),
            None => Ok(android::expand(l)?.0),
        }
    }
}

/// One partition of a device dump, with what it holds.
#[derive(Debug, Clone, Serialize)]
pub struct PartInfo {
    /// GPT number (0 for logical partitions).
    pub number: u32,
    /// Name.
    pub name: String,
    /// Byte offset in its container.
    pub offset: u64,
    /// Bytes.
    pub size: u64,
    /// Android role of the name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<&'static str>,
    /// What it holds.
    pub content: String,
    /// Inside the `super` partition.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub logical: bool,
    /// Unrescued bytes in it.
    #[serde(skip_serializing_if = "is_zero")]
    pub unrescued_bytes: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// A boot image, inspected.
#[derive(Debug, Clone, Serialize)]
pub struct BootInfo {
    #[serde(flatten)]
    pub header: boot::BootImage,
    /// `Linux version ...` from the kernel.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kernel_version: Option<String>,
    /// Ramdisk compression and files.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ramdisk: Option<RamdiskInfo>,
    /// Devicetrees in the DTB section.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dtbs: Vec<boot::Dtb>,
}

/// A ramdisk, listed.
#[derive(Debug, Clone, Serialize)]
pub struct RamdiskInfo {
    /// Compression.
    pub compression: String,
    /// Bytes unpacked.
    pub bytes: u64,
    /// Members.
    pub entries: Vec<cpio::CpioEntry>,
    /// Why the listing is incomplete.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip)]
    pub data: Vec<u8>,
}

/// What a layer holds, in detail.
#[derive(Debug, Clone, Serialize)]
pub struct Info {
    pub tool: &'static str,
    pub version: &'static str,
    pub command: &'static str,
    pub image: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mapfile: Option<String>,
    /// How the inspected layer was reached.
    pub path: Vec<String>,
    /// Bytes of the inspected layer.
    pub bytes: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub unrescued_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sparse: Option<sparse::SparseImage>,
    pub content: Content,
    /// File system summary (no file list).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_system: Option<FsSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layout: Option<gpt::Layout>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub partitions: Vec<PartInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dynamic: Option<lp::Super>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boot: Option<BootInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vbmeta: Option<vbmeta::VbMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup: Option<backup::AbHeader>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encryption: Option<crypto::Encryption>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<String>,
}

/// A file system without its file list.
#[derive(Debug, Clone, Serialize)]
pub struct FsSummary {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub size_bytes: u64,
    pub details: std::collections::BTreeMap<String, String>,
    pub summary: drivesalvage_discfs::Summary,
    pub issues: Vec<drivesalvage_discfs::Issue>,
}

fn fs_summary(r: &FsReport) -> FsSummary {
    FsSummary {
        kind: r.kind.name().to_string(),
        label: r.label.clone(),
        size_bytes: r.size_bytes,
        details: r.details.clone(),
        summary: r.summary.clone(),
        issues: r.issues.iter().take(30).cloned().collect(),
    }
}

fn unrescued(l: &Layer) -> u64 {
    l.bad.total_below(l.len)
}

/// Encryption of a userdata-like layer: from the file system features,
/// else the FDE footer and the data's entropy.
pub fn encryption(l: &mut Layer, fs: Option<&FsReport>) -> crypto::Encryption {
    let fs_enc = fs.map(|r| {
        r.details
            .get("features")
            .is_some_and(|f| f.split(' ').any(|x| x == "encrypt"))
            || r.details.contains_key("encrypted")
    });
    let head = l.peek(0, 1 << 16).unwrap_or_default();
    let tail = l
        .peek(l.len.saturating_sub(crypto::FDE_FOOTER_BYTES), 512)
        .unwrap_or_default();
    let mut e = crypto::classify(fs_enc, &head, &tail);
    if let (Some(r), "fbe") = (fs, e.scheme) {
        let n = r
            .entries
            .iter()
            .filter(|x| {
                matches!(&x.status, Status::Unknown { reason } if reason.contains("encrypted"))
                    || x.notes.iter().any(|n| n.contains("encrypted"))
            })
            .count() as u64;
        e.encrypted_entries = Some(n);
        if n == 0 {
            e.detail = "the file system has the encryption (FBE) feature, but no encrypted files \
                        or folders were found: everything listed is readable"
                .into();
        } else {
            e.detail = format!("{} ({n} encrypted files and folders)", e.detail);
        }
    }
    e
}

/// Inspect a boot image layer.
pub fn boot_info(l: &mut Layer) -> Result<BootInfo, String> {
    let h = l.peek(0, 4096).map_err(|e| e.to_string())?;
    let len = l.len;
    let mut peek = |o: u64, n: usize| l.peek(o, n).unwrap_or_default();
    let mut header = boot::parse(&h, len, &mut peek)?;
    boot::read_vendor_table(&mut header, &mut peek);
    let mut info = BootInfo {
        kernel_version: None,
        ramdisk: None,
        dtbs: Vec::new(),
        header,
    };
    for s in info.header.sections.clone() {
        let max = s.size.min(256 << 20) as usize;
        match s.name {
            "kernel" => {
                let k = l.peek(s.offset, max).unwrap_or_default();
                info.kernel_version = compress::linux_banner(&k, 64 << 20);
            }
            "ramdisk" | "vendor_ramdisk" => {
                let r = l.peek(s.offset, max).unwrap_or_default();
                info.ramdisk = Some(match compress::unpack(&r, compress::MAX_OUT) {
                    Ok((fmt, data)) => {
                        let (entries, error) = cpio::list(&data);
                        RamdiskInfo {
                            compression: fmt.to_string(),
                            bytes: data.len() as u64,
                            entries,
                            error,
                            data,
                        }
                    }
                    Err(e) => RamdiskInfo {
                        compression: compress::format_of(&r).to_string(),
                        bytes: 0,
                        entries: Vec::new(),
                        error: Some(e),
                        data: Vec::new(),
                    },
                });
            }
            "dtb" | "recovery_dtbo" => {
                let d = l.peek(s.offset, max).unwrap_or_default();
                info.dtbs.extend(boot::list_dtbs(&d));
            }
            _ => {}
        }
    }
    Ok(info)
}

/// Everything `info` reports about the layer `--partition` names.
pub fn info(input: &Input, partition: Option<&str>, slot: u32) -> Result<Info, String> {
    let raw = input.layer()?;
    let (mut l, sp) = match partition {
        Some(p) => (android::open_partition(raw, p, slot)?, None),
        None => android::expand(raw)?,
    };
    let mut out = Info {
        tool: TOOL,
        version: VERSION,
        command: "android info",
        image: input.path.display().to_string(),
        mapfile: input.map.as_ref().map(|m| m.display().to_string()),
        path: l.path.clone(),
        bytes: l.len,
        unrescued_bytes: unrescued(&l),
        sparse: sp,
        content: Content::Unknown,
        file_system: None,
        layout: None,
        partitions: Vec::new(),
        dynamic: None,
        boot: None,
        vbmeta: None,
        backup: None,
        encryption: None,
        issues: Vec::new(),
    };
    let (content, _) = android::identify(&mut l);
    out.content = content;
    match content {
        Content::FileSystem => {
            let mut img = l.image().map_err(|e| e.to_string())?;
            let r = analyze_volume(&mut img, FsOptions::default());
            drop(img);
            if let Some(r) = &r {
                out.file_system = Some(fs_summary(r));
                if matches!(r.kind.name(), "ext4" | "F2FS") {
                    out.encryption = Some(encryption(&mut l, Some(r)));
                }
            }
        }
        Content::PartitionTable => {
            let t = android::table(&mut l).ok_or("the partition table vanished")?;
            out.layout = Some(gpt::layout(
                t.partitions.iter().filter_map(|p| p.name.as_deref()),
            ));
            for i in t.issues.iter() {
                out.issues.push(i.message.clone());
            }
            let mut super_part = None;
            for p in &t.partitions {
                let name = p.name.clone().unwrap_or_else(|| p.number.to_string());
                let mut sub = android::window(
                    input.layer().and_then(|b| Ok(android::expand(b)?.0))?,
                    p.offset,
                    p.length,
                    name.clone(),
                )?;
                let content = android::describe(&mut sub);
                let base = gpt::split_slot(&name).0.to_string();
                if content.starts_with("super") && super_part.is_none() {
                    super_part = Some(name.clone());
                }
                if base == "userdata" || base == "data" {
                    let mut img = sub.image().map_err(|e| e.to_string())?;
                    let r = analyze_volume(&mut img, FsOptions::default());
                    drop(img);
                    out.encryption = Some(encryption(&mut sub, r.as_ref()));
                }
                out.partitions.push(PartInfo {
                    number: p.number,
                    name: name.clone(),
                    offset: p.offset,
                    size: p.length,
                    role: gpt::role(&base),
                    content,
                    logical: false,
                    unrescued_bytes: unrescued(&sub),
                });
            }
            if let Some(sp) = super_part {
                match android::open_partition(input.layer()?, &sp, slot)
                    .and_then(|mut s| android::super_of(&mut s, slot))
                {
                    Ok(s) => {
                        add_logical(input, Some(&sp), &s, slot, &mut out.partitions);
                        out.dynamic = Some(s);
                    }
                    Err(e) => out.issues.push(format!("super partition {sp}: {e}")),
                }
            }
        }
        Content::Super => {
            let s = android::super_of(&mut l, slot)?;
            add_logical(input, partition, &s, slot, &mut out.partitions);
            out.dynamic = Some(s);
        }
        Content::Boot | Content::VendorBoot => out.boot = Some(boot_info(&mut l)?),
        Content::Vbmeta => {
            let len = l.len;
            out.vbmeta = Some(vbmeta::read(&mut l.reader, len)?);
        }
        Content::Backup => {
            let mut br = BufReader::new(io::Read::by_ref(&mut l.reader));
            use std::io::Seek;
            br.seek(io::SeekFrom::Start(0)).map_err(|e| e.to_string())?;
            out.backup = Some(backup::header(&mut br)?);
        }
        Content::CryptoFooter => {
            let t = l.peek(0, 512).unwrap_or_default();
            out.encryption = Some(crypto::classify(None, &[], &t));
        }
        Content::Unknown => {
            if l.len >= 64 {
                let len = l.len;
                if let Ok(v) = vbmeta::read(&mut l.reader, len) {
                    out.vbmeta = Some(v);
                }
            }
            out.encryption = Some(encryption(&mut l, None));
        }
        Content::Sparse | Content::Dtbo => {}
    }
    Ok(out)
}

fn add_logical(
    input: &Input,
    container: Option<&str>,
    s: &lp::Super,
    slot: u32,
    out: &mut Vec<PartInfo>,
) {
    for p in &s.metadata.partitions {
        let mut content = "unreadable".to_string();
        let mut bad = 0;
        let opened = match container {
            Some(c) if !s.metadata.partitions.iter().any(|q| q.name == c) => input
                .layer()
                .and_then(|b| android::open_partition(b, c, slot))
                .and_then(|l| android::open_partition(l, &p.name, slot)),
            _ => input
                .layer()
                .and_then(|b| android::open_partition(b, &p.name, slot)),
        };
        if let Ok(mut l) = opened {
            content = if l.len == 0 {
                "empty".into()
            } else {
                android::describe(&mut l)
            };
            bad = unrescued(&l);
        }
        out.push(PartInfo {
            number: 0,
            name: p.name.clone(),
            offset: p.extents.first().and_then(|e| e.linear).map_or(0, |x| x.1),
            size: p.size,
            role: gpt::role(gpt::split_slot(&p.name).0),
            content,
            logical: true,
            unrescued_bytes: bad,
        });
    }
}

/// A file system volume found in the input.
#[derive(Debug, Clone, Serialize)]
pub struct Volume {
    /// Partition name (`None`: the whole input).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partition: Option<String>,
    /// How it was reached.
    pub path: Vec<String>,
    /// The file system.
    pub file_system: FsReport,
    /// Encryption, for ext4 / F2FS volumes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encryption: Option<crypto::Encryption>,
}

/// Partition contents that are file systems `files` / `extract` read.
const FS_NAMES: [&str; 10] = [
    "ext2", "ext3", "ext4", "F2FS", "EROFS", "FAT12", "FAT16", "FAT32", "exFAT", "NTFS",
];

/// The names of the partitions (GPT and logical) holding a file system,
/// or `[None]` when the input itself is one.
pub fn volume_names(input: &Input, slot: u32) -> Result<Vec<Option<String>>, String> {
    let inf = info(input, None, slot)?;
    if inf.content == Content::FileSystem {
        return Ok(vec![None]);
    }
    let names: Vec<Option<String>> = inf
        .partitions
        .iter()
        .filter(|p| FS_NAMES.contains(&p.content.as_str()))
        .map(|p| Some(p.name.clone()))
        .collect();
    if names.is_empty() {
        return Err(format!(
            "no file system found in {} (it holds: {})",
            input.path.display(),
            describe_content(&inf)
        ));
    }
    Ok(names)
}

fn describe_content(i: &Info) -> String {
    match i.content {
        Content::Sparse => "a sparse image".into(),
        Content::Super => "dynamic partitions".into(),
        Content::Boot | Content::VendorBoot => "a boot image (see android boot)".into(),
        Content::Vbmeta => "vbmeta (see android vbmeta)".into(),
        Content::Dtbo => "a DTBO table".into(),
        Content::Backup => "an Android backup (see android backup)".into(),
        Content::PartitionTable => {
            let fs = i
                .partitions
                .iter()
                .filter(|p| FS_NAMES.contains(&p.content.as_str()))
                .count();
            match fs {
                0 => "a partition table; no partition holds a readable file system".into(),
                n => format!("a partition table; {n} partitions hold a file system"),
            }
        }
        Content::FileSystem => "a file system".into(),
        Content::CryptoFooter => "an FDE crypto footer".into(),
        Content::Unknown => match &i.encryption {
            Some(e) if e.scheme != "none" => e.detail.clone(),
            _ => "nothing recognised".into(),
        },
    }
}

/// Read one volume.
pub fn read_volume(
    input: &Input,
    partition: Option<&str>,
    slot: u32,
) -> Result<(Layer, Volume), String> {
    let mut l = input.open(partition, slot)?;
    let mut img = l.image().map_err(|e| e.to_string())?;
    let r = analyze_volume(&mut img, FsOptions::default()).ok_or_else(|| {
        format!(
            "no ext4 / F2FS / EROFS (or FAT / exFAT / NTFS) file system in {}",
            partition.unwrap_or("the image")
        )
    })?;
    drop(img);
    let enc = matches!(r.kind.name(), "ext4" | "F2FS").then(|| encryption(&mut l, Some(&r)));
    let path = l.path.clone();
    Ok((
        l,
        Volume {
            partition: partition.map(str::to_string),
            path,
            file_system: r,
            encryption: enc,
        },
    ))
}

/// A progress event.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum Progress {
    /// Copying file `index` of `total`.
    Extract {
        volume: String,
        index: u64,
        total: u64,
        path: String,
        bytes: u64,
    },
    /// `done` of `total` bytes copied / hashed.
    Bytes {
        what: &'static str,
        done: u64,
        total: u64,
    },
}

fn under(path: &str, prefix: &str) -> bool {
    prefix == "/"
        || path == prefix
        || (path.starts_with(prefix) && path.as_bytes().get(prefix.len()) == Some(&b'/'))
}

/// Copy a volume's files into `out`.
#[allow(clippy::too_many_arguments)]
pub fn extract_volume(
    l: &mut Layer,
    v: &Volume,
    out: &Path,
    path: Option<&str>,
    include_damaged: bool,
    force: bool,
    progress: &mut dyn FnMut(Progress) -> bool,
) -> Result<(ExtractReport, bool), String> {
    let mut img = l.image().map_err(|e| e.to_string())?;
    fs::create_dir_all(out).map_err(|e| format!("cannot create {}: {e}", out.display()))?;
    let eo = ExtractOptions {
        include_damaged,
        force,
    };
    let entries: Vec<&Entry> = v
        .file_system
        .entries
        .iter()
        .filter(|e| path.is_none_or(|p| under(&e.path, p)))
        .collect();
    let total = entries.iter().filter(|e| e.kind == EntryKind::File).count() as u64;
    let name = v.partition.clone().unwrap_or_default();
    let mut rep = ExtractReport::default();
    let mut index = 0;
    for e in entries {
        let mut e = e.clone();
        if e.kind == EntryKind::File {
            index += 1;
            if !progress(Progress::Extract {
                volume: name.clone(),
                index,
                total,
                path: e.path.clone(),
                bytes: e.size.unwrap_or(0),
            }) {
                return Ok((rep, true));
            }
            let wanted = matches!(e.status, Status::Intact)
                || (include_damaged && matches!(e.status, Status::Damaged { .. }));
            if wanted {
                if let Err(err) = prepare_entry(&mut img, &mut e) {
                    e.set_unknown(format!("cannot decompress: {err}"));
                }
            }
        }
        let r = extract_entries(&mut img, std::slice::from_ref(&e), out, eo, None)
            .map_err(|err| format!("cannot write into {}: {err}", out.display()))?;
        rep.written.extend(r.written);
        rep.directories += r.directories;
        rep.skipped.extend(r.skipped);
        rep.errors.extend(r.errors);
        rep.bytes_written += r.bytes_written;
    }
    Ok((rep, false))
}

fn open_new(p: &Path, force: bool) -> Result<File, String> {
    if force {
        if fs::symlink_metadata(p).is_ok_and(|m| !m.is_file()) {
            return Err(format!(
                "refusing to replace {}: not a regular file",
                p.display()
            ));
        }
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(p)
    } else {
        OpenOptions::new().write(true).create_new(true).open(p)
    }
    .map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists {
            format!("{} already exists (use --force to replace it)", p.display())
        } else {
            format!("cannot create {}: {e}", p.display())
        }
    })
}

fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
        _ => false,
    }
}

/// Copy a layer to a new raw file (`progress(done, total)` false: stop).
/// Unrescued ranges are written as zeros and returned.
pub fn copy_layer(
    l: &mut Layer,
    out: &Path,
    force: bool,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<(u64, bool), String> {
    use std::io::{Read, Seek, SeekFrom};
    let f = open_new(out, force)?;
    let mut w = BufWriter::with_capacity(1 << 20, f);
    l.reader
        .seek(SeekFrom::Start(0))
        .map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 1 << 20];
    let mut done = 0u64;
    while done < l.len {
        let n = (l.len - done).min(buf.len() as u64) as usize;
        l.reader
            .read_exact(&mut buf[..n])
            .map_err(|e| format!("read error at byte {done}: {e}"))?;
        for b in l.bad.intersect(done, done + n as u64) {
            buf[(b.start - done) as usize..(b.end - done) as usize].fill(0);
        }
        w.write_all(&buf[..n])
            .map_err(|e| format!("cannot write {}: {e}", out.display()))?;
        done += n as u64;
        if !progress(done, l.len) {
            return Ok((done, true));
        }
    }
    w.flush().map_err(|e| e.to_string())?;
    Ok((done, false))
}

/// Unpack a boot image's sections and ramdisk files into `dir`.
pub fn unpack_boot(
    l: &mut Layer,
    b: &BootInfo,
    dir: &Path,
    force: bool,
) -> Result<Vec<String>, String> {
    fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let mut written = Vec::new();
    for s in &b.header.sections {
        let data = l
            .peek(s.offset, s.size.min(1 << 31) as usize)
            .map_err(|e| e.to_string())?;
        let p = dir.join(s.name);
        open_new(&p, force)?
            .write_all(&data)
            .map_err(|e| format!("{}: {e}", p.display()))?;
        written.push(p.display().to_string());
    }
    if let Some(r) = &b.ramdisk {
        let root = dir.join("ramdisk-files");
        let mut seen = std::collections::HashSet::new();
        for e in &r.entries {
            let Some(dest) = backup::safe_join(&root, &e.path) else {
                continue;
            };
            match e.kind {
                "dir" => {
                    fs::create_dir_all(&dest).map_err(|err| format!("{}: {err}", dest.display()))?
                }
                "file" => {
                    if let Some(parent) = dest.parent() {
                        fs::create_dir_all(parent)
                            .map_err(|err| format!("{}: {err}", parent.display()))?;
                    }
                    let d = r
                        .data
                        .get(e.data_offset..e.data_offset + e.size as usize)
                        .unwrap_or(&[]);
                    // Concatenated archives (vendor ramdisk fragments) may
                    // repeat a path: the later one wins, as when unpacked at boot.
                    let again = !seen.insert(dest.clone());
                    open_new(&dest, force || again)?
                        .write_all(d)
                        .map_err(|err| format!("{}: {err}", dest.display()))?;
                    if !again {
                        written.push(dest.display().to_string());
                    }
                }
                _ => {}
            }
        }
    }
    Ok(written)
}

/// Run `android ...` (CLI entry: signal handling, progress to stderr or stdout).
pub fn run(args: &[String]) -> Done {
    let a = match parse(args) {
        Ok(Some(a)) => a,
        Ok(None) => return Done::ok(HELP.to_string()),
        Err(e) => return usage(e),
    };
    let stop = match drivesalvage_image::signal::install() {
        Ok(s) => s,
        Err(e) => return Done::fail(format!("cannot install the signal handlers: {e}")),
    };
    let cancel = || stop.load(std::sync::atomic::Ordering::Relaxed);
    if a.progress == ProgressMode::Jsonl {
        execute(&a, &cancel, &mut io::stdout())
    } else {
        execute(&a, &cancel, &mut io::stderr())
    }
}

/// `android ...` with a caller's cancel check and progress sink (the app).
pub fn run_with(args: &[String], cancel: &dyn Fn() -> bool, live: &mut dyn Write) -> Done {
    match parse(args) {
        Ok(Some(a)) => execute(&a, cancel, live),
        Ok(None) => Done::ok(HELP.to_string()),
        Err(e) => usage(e),
    }
}

fn hb(n: u64) -> String {
    human_bytes(n)
}

fn execute(a: &Args, cancel: &dyn Fn() -> bool, live: &mut dyn Write) -> Done {
    match execute_inner(a, cancel, live) {
        Ok(d) => d,
        Err(e) => Done::fail(format!("android: {e}")),
    }
}

fn emit(a: &Args, live: &mut dyn Write, p: &Progress) {
    match a.progress {
        ProgressMode::Jsonl => {
            let _ = writeln!(live, "{}", serde_json::to_string(p).unwrap_or_default());
        }
        ProgressMode::Text => {
            let line = match p {
                Progress::Extract {
                    index, total, path, ..
                } => format!("[{index}/{total}] {path}"),
                Progress::Bytes { what, done, total } => {
                    format!("{what}: {} of {}", hb(*done), hb(*total))
                }
            };
            let _ = writeln!(live, "{line}");
        }
        ProgressMode::None => {}
    }
}

fn execute_inner(
    a: &Args,
    cancel: &dyn Fn() -> bool,
    live: &mut dyn Write,
) -> Result<Done, String> {
    let input = Input::new(&a.image, a.map.as_deref(), a.no_map, a.allow_device)?;
    let part = a.partition.as_deref();
    match a.sub {
        Sub::Info => {
            let i = info(&input, part, a.slot)?;
            Ok(Done::ok(if a.json { to_json(&i) } else { render_info(&i) }))
        }
        Sub::Files | Sub::Extract => {
            let names = match part {
                Some(p) => vec![Some(p.to_string())],
                None => volume_names(&input, a.slot)?,
            };
            let mut vols = Vec::new();
            let mut extracted = Vec::new();
            let mut cancelled = false;
            let several = names.len() > 1;
            for n in &names {
                let (mut l, v) = read_volume(&input, n.as_deref(), a.slot)?;
                if a.sub == Sub::Extract && !cancelled {
                    let base = a.out.clone().unwrap_or_default();
                    let dir = match (several, n) {
                        (true, Some(n)) => base.join(drivesalvage_discfs::extract::sanitize(n)),
                        _ => base,
                    };
                    let mut prog = |p: Progress| {
                        emit(a, live, &p);
                        !cancel()
                    };
                    let (r, c) = extract_volume(
                        &mut l,
                        &v,
                        &dir,
                        a.path.as_deref(),
                        a.include_damaged,
                        a.force,
                        &mut prog,
                    )?;
                    cancelled = c;
                    extracted.push((n.clone(), dir.display().to_string(), r));
                }
                vols.push(v);
            }
            if a.json {
                #[derive(Serialize)]
                struct Out<'a> {
                    tool: &'static str,
                    version: &'static str,
                    command: &'static str,
                    image: String,
                    volumes: &'a [Volume],
                    #[serde(skip_serializing_if = "Vec::is_empty")]
                    extracted: Vec<(Option<String>, String, ExtractReport)>,
                    #[serde(skip_serializing_if = "std::ops::Not::not")]
                    cancelled: bool,
                }
                return Ok(Done::ok(to_json(&Out {
                    tool: TOOL,
                    version: VERSION,
                    command: if a.sub == Sub::Files {
                        "android files"
                    } else {
                        "android extract"
                    },
                    image: input.path.display().to_string(),
                    volumes: &vols,
                    extracted,
                    cancelled,
                })));
            }
            let mut s = String::new();
            for v in &vols {
                render_volume(&mut s, v, a.sub == Sub::Files);
            }
            for (n, dir, r) in &extracted {
                let _ = writeln!(
                    s,
                    "Extracted {}: {} files ({}) to {dir}; {} skipped, {} errors",
                    n.as_deref().unwrap_or("volume"),
                    r.written.len(),
                    hb(r.bytes_written),
                    r.skipped.len(),
                    r.errors.len()
                );
                for e in r.errors.iter().take(20) {
                    let _ = writeln!(s, "  error: {}: {}", e.path, e.reason);
                }
            }
            if cancelled {
                s.push_str("Cancelled.\n");
            }
            let failed = extracted.iter().any(|(_, _, r)| !r.errors.is_empty());
            Ok(Done {
                out: s,
                err: String::new(),
                code: u8::from(failed || cancelled),
            })
        }
        Sub::Unsparse => {
            let out = a.out.clone().unwrap_or_default();
            if same_file(&out, &input.path) {
                return Err("the output is the input".into());
            }
            let l = input.layer()?;
            let mut sr = sparse::SparseReader::new(l.reader, l.len, &input.bad)?;
            let f = open_new(&out, a.force)?;
            let mut w = BufWriter::with_capacity(1 << 20, f);
            let mut last = 0u64;
            let mut prog = |done: u64, total: u64| {
                if done - last >= 64 << 20 || done == total {
                    last = done;
                    emit(
                        a,
                        live,
                        &Progress::Bytes {
                            what: "unsparse",
                            done,
                            total,
                        },
                    );
                }
                !cancel()
            };
            let rep = sparse::unsparse(&mut sr, &mut w, &mut prog)
                .map_err(|e| format!("cannot write {}: {e}", out.display()))?;
            let f = w.into_inner().map_err(|e| e.to_string())?;
            f.set_len(rep.bytes).map_err(|e| e.to_string())?;
            f.sync_all().map_err(|e| e.to_string())?;
            let img = sr.image().clone();
            if a.json {
                return Ok(Done::ok(to_json(&serde_json::json!({
                    "tool": TOOL, "version": VERSION, "command": "android unsparse",
                    "input": input.path.display().to_string(), "output": out.display().to_string(),
                    "sparse": img, "result": rep,
                }))));
            }
            let mut s = format!(
                "Wrote {} ({}, {} of data) from {} chunks; block size {}\n",
                out.display(),
                hb(rep.bytes),
                hb(rep.data_bytes),
                img.chunks.len(),
                img.block_size
            );
            if rep.crc_checked > 0 {
                let _ = writeln!(
                    s,
                    "CRC32 chunks: {} of {} match",
                    rep.crc_ok, rep.crc_checked
                );
            }
            match rep.image_crc_ok {
                Some(true) => s.push_str("Image CRC32 matches the header.\n"),
                Some(false) => s.push_str("Image CRC32 DOES NOT match the header.\n"),
                None => {}
            }
            for i in &img.issues {
                let _ = writeln!(s, "warning: {i}");
            }
            if !rep.missing.is_empty() {
                let n: u64 = rep.missing.iter().map(|r| r.len()).sum();
                let _ = writeln!(
                    s,
                    "warning: {} of the image had no data (written as zeros)",
                    hb(n)
                );
            }
            Ok(Done {
                out: s,
                err: String::new(),
                code: u8::from(rep.cancelled),
            })
        }
        Sub::Dump => {
            let out = a.out.clone().unwrap_or_default();
            if same_file(&out, &input.path) {
                return Err("the output is the input".into());
            }
            let mut l = input.open(part, a.slot)?;
            let mut last = 0u64;
            let mut prog = |done: u64, total: u64| {
                if done - last >= 64 << 20 || done == total {
                    last = done;
                    emit(
                        a,
                        live,
                        &Progress::Bytes {
                            what: "dump",
                            done,
                            total,
                        },
                    );
                }
                !cancel()
            };
            let (n, c) = copy_layer(&mut l, &out, a.force, &mut prog)?;
            let bad = unrescued(&l);
            if a.json {
                return Ok(Done::ok(to_json(&serde_json::json!({
                    "tool": TOOL, "version": VERSION, "command": "android dump",
                    "input": input.path.display().to_string(), "partition": part,
                    "path": l.path, "output": out.display().to_string(), "bytes": n,
                    "unrescued_bytes": bad, "cancelled": c,
                }))));
            }
            let mut s = format!(
                "Wrote {} ({}) from {}\n",
                out.display(),
                hb(n),
                l.path_text()
            );
            if bad > 0 {
                let _ = writeln!(
                    s,
                    "warning: {} were not rescued and are zeros in the copy",
                    hb(bad)
                );
            }
            Ok(Done {
                out: s,
                err: String::new(),
                code: u8::from(c),
            })
        }
        Sub::Boot => {
            let mut l = input.open(part, a.slot)?;
            let b = boot_info(&mut l)?;
            let written = match &a.out {
                Some(d) => unpack_boot(&mut l, &b, d, a.force)?,
                None => Vec::new(),
            };
            if a.json {
                return Ok(Done::ok(to_json(&serde_json::json!({
                    "tool": TOOL, "version": VERSION, "command": "android boot",
                    "image": input.path.display().to_string(), "path": l.path,
                    "boot": b, "written": written,
                }))));
            }
            let mut s = String::new();
            render_boot(&mut s, &b, true);
            if !written.is_empty() {
                let _ = writeln!(
                    s,
                    "Unpacked {} files into {}",
                    written.len(),
                    a.out
                        .as_ref()
                        .map(|d| d.display().to_string())
                        .unwrap_or_default()
                );
            }
            Ok(Done::ok(s))
        }
        Sub::Vbmeta => {
            let mut l = input.open(part, a.slot)?;
            let len = l.len;
            let v = vbmeta::read(&mut l.reader, len)?;
            let mut checks = Vec::new();
            if let Some(dir) = &a.check {
                for d in &v.descriptors {
                    let name = match d {
                        vbmeta::Descriptor::Hash { partition, .. }
                        | vbmeta::Descriptor::Hashtree { partition, .. } => partition,
                        _ => continue,
                    };
                    let p = dir.join(format!("{name}.img"));
                    let c = match crate::files::regular_input("partition image", &p).and_then(|m| {
                        File::open(&p)
                            .map(|f| (f, m.len()))
                            .map_err(|e| e.to_string())
                    }) {
                        Ok((f, len)) => {
                            let mut r = BufReader::new(f);
                            let mut prog = |_: u64, _: u64| !cancel();
                            vbmeta::check(d, &mut r, len, &mut prog)
                        }
                        Err(e) => Some(vbmeta::Check {
                            partition: name.clone(),
                            kind: "missing",
                            result: e,
                        }),
                    };
                    checks.extend(c);
                }
            }
            if a.json {
                return Ok(Done::ok(to_json(&serde_json::json!({
                    "tool": TOOL, "version": VERSION, "command": "android vbmeta",
                    "image": input.path.display().to_string(), "path": l.path,
                    "vbmeta": v, "checks": checks,
                }))));
            }
            let mut s = String::new();
            render_vbmeta(&mut s, &v);
            for c in &checks {
                let _ = writeln!(s, "check {} ({}): {}", c.partition, c.kind, c.result);
            }
            let bad = checks.iter().any(|c| c.result == "MISMATCH");
            Ok(Done {
                out: s,
                err: String::new(),
                code: u8::from(bad),
            })
        }
        Sub::Backup => {
            let f = File::open(&input.path)
                .map_err(|e| format!("cannot open {}: {e}", input.path.display()))?;
            match &a.out {
                None => {
                    let (h, l) = backup::list(f)?;
                    if a.json {
                        return Ok(Done::ok(to_json(&serde_json::json!({
                            "tool": TOOL, "version": VERSION, "command": "android backup",
                            "image": input.path.display().to_string(), "header": h, "listing": l,
                        }))));
                    }
                    let mut s = format!(
                        "Android backup v{}, {}, encryption {}\n{} members; shared storage: {} files ({})\n",
                        h.version,
                        if h.compressed { "compressed" } else { "not compressed" },
                        h.encryption,
                        l.entries.len(),
                        l.shared.0,
                        hb(l.shared.1)
                    );
                    for (pkg, n, b) in &l.apps {
                        let _ = writeln!(s, "  app {pkg}: {n} members, {}", hb(*b));
                    }
                    for e in &l.entries {
                        let _ = writeln!(s, "{:>12}  {}  {}", e.size, e.kind, e.path);
                    }
                    if let Some(e) = &l.error {
                        let _ = writeln!(s, "warning: {e}");
                    }
                    Ok(Done::ok(s))
                }
                Some(dir) => {
                    let mut n = 0u64;
                    let mut prog = |_: &str, _: u64| {
                        n += 1;
                        !cancel()
                    };
                    let (h, x) = backup::extract(f, dir, a.force, &mut prog)?;
                    if a.json {
                        return Ok(Done::ok(to_json(&serde_json::json!({
                            "tool": TOOL, "version": VERSION, "command": "android backup",
                            "image": input.path.display().to_string(), "header": h, "extracted": x,
                            "output": dir.display().to_string(),
                        }))));
                    }
                    let mut s = format!(
                        "Extracted {} files ({}) and {} folders into {}; {} skipped\n",
                        x.files,
                        hb(x.bytes),
                        x.directories,
                        dir.display(),
                        x.skipped.len()
                    );
                    if let Some(e) = &x.error {
                        let _ = writeln!(s, "warning: {e}");
                    }
                    Ok(Done {
                        out: s,
                        err: String::new(),
                        code: u8::from(x.error.is_some() || x.cancelled),
                    })
                }
            }
        }
    }
}

fn render_boot(s: &mut String, b: &BootInfo, files: bool) {
    let h = &b.header;
    let _ = writeln!(
        s,
        "{} image, header v{}, page size {}",
        h.kind, h.header_version, h.page_size
    );
    if let Some(v) = &h.os_version {
        let _ = writeln!(
            s,
            "  OS version {v}, patch level {}",
            h.os_patch_level.as_deref().unwrap_or("?")
        );
    }
    if !h.name.is_empty() {
        let _ = writeln!(s, "  name: {}", h.name);
    }
    if !h.cmdline.is_empty() {
        let _ = writeln!(s, "  cmdline: {}", h.cmdline);
    }
    for x in &h.sections {
        let _ = writeln!(
            s,
            "  {:<22} {:>10} at {:<10} {}{}",
            x.name,
            hb(x.size),
            x.offset,
            x.format,
            if x.truncated { "  TRUNCATED" } else { "" }
        );
    }
    for r in &h.vendor_ramdisks {
        let _ = writeln!(
            s,
            "  vendor ramdisk {} ({}): {}",
            r.name,
            r.ramdisk_type,
            hb(r.size)
        );
    }
    if let Some(k) = &b.kernel_version {
        let _ = writeln!(s, "  kernel: {k}");
    }
    for d in &b.dtbs {
        let _ = writeln!(
            s,
            "  dtb: {} {}{}",
            d.model.as_deref().unwrap_or("(no model)"),
            d.compatible.join(", "),
            d.id.as_deref()
                .map(|i| format!(" [{i}]"))
                .unwrap_or_default()
        );
    }
    if let Some(r) = &b.ramdisk {
        let _ = writeln!(
            s,
            "  ramdisk: {}, {} unpacked, {} entries",
            r.compression,
            hb(r.bytes),
            r.entries.len()
        );
        if let Some(e) = &r.error {
            let _ = writeln!(s, "  ramdisk: {e}");
        }
        if files {
            for e in &r.entries {
                let t = e
                    .target
                    .as_deref()
                    .map(|t| format!(" -> {t}"))
                    .unwrap_or_default();
                let _ = writeln!(s, "    {:o} {:>10} {}{t}", e.mode, e.size, e.path);
            }
        }
    }
    for i in &h.issues {
        let _ = writeln!(s, "  warning: {i}");
    }
}

fn render_vbmeta(s: &mut String, v: &vbmeta::VbMeta) {
    let _ = writeln!(
        s,
        "vbmeta at byte {}: {}, rollback index {} (location {}), libavb {}, {}",
        v.offset,
        v.algorithm,
        v.rollback_index,
        v.rollback_index_location,
        v.required_libavb_version,
        v.release
    );
    if let Some(f) = &v.footer {
        let _ = writeln!(
            s,
            "  footer v{}: original image {} bytes",
            f.version, f.original_image_size
        );
    }
    if !v.flag_names.is_empty() {
        let _ = writeln!(s, "  flags: {}", v.flag_names.join(", "));
    }
    match v.hash_ok {
        Some(true) => s.push_str("  vbmeta hash: matches (signature not checked against a key)\n"),
        Some(false) => s.push_str("  vbmeta hash: DOES NOT MATCH\n"),
        None => s.push_str("  unsigned (algorithm NONE)\n"),
    }
    if let Some(k) = &v.public_key_sha256 {
        let _ = writeln!(s, "  public key sha256: {k}");
    }
    for d in &v.descriptors {
        let line = match d {
            vbmeta::Descriptor::Property { key, value } => format!("property {key} = {value}"),
            vbmeta::Descriptor::Hash {
                partition,
                image_size,
                hash_algorithm,
                digest,
                ..
            } => {
                format!("hash {partition}: {image_size} bytes, {hash_algorithm} {digest}")
            }
            vbmeta::Descriptor::Hashtree {
                partition,
                image_size,
                hash_algorithm,
                root_digest,
                fec_num_roots,
                ..
            } => format!(
                "hashtree {partition}: {image_size} bytes, {hash_algorithm} root {root_digest}{}",
                if *fec_num_roots > 0 {
                    format!(", FEC {fec_num_roots} roots")
                } else {
                    String::new()
                }
            ),
            vbmeta::Descriptor::KernelCmdline { cmdline, .. } => format!("cmdline {cmdline}"),
            vbmeta::Descriptor::ChainPartition {
                partition,
                rollback_index_location,
                public_key_sha256,
                ..
            } => {
                format!("chain {partition} (rollback location {rollback_index_location}), key sha256 {public_key_sha256}")
            }
            vbmeta::Descriptor::Unknown { tag, bytes } => {
                format!("unknown descriptor tag {tag} ({bytes} bytes)")
            }
        };
        let _ = writeln!(s, "  {line}");
    }
    for i in &v.issues {
        let _ = writeln!(s, "  warning: {i}");
    }
}

fn render_info(i: &Info) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "{}: {} ({})",
        i.image,
        hb(i.bytes),
        if i.path.is_empty() {
            "whole image".to_string()
        } else {
            i.path.join(" > ")
        }
    );
    if let Some(m) = &i.mapfile {
        let _ = writeln!(s, "  mapfile {m}: {} not rescued", hb(i.unrescued_bytes));
    }
    if let Some(sp) = &i.sparse {
        let _ = writeln!(
            s,
            "  sparse image v{}.{}: block size {}, {} chunks ({} raw, {} fill, {} don't care), expands to {}",
            sp.major, sp.minor, sp.block_size, sp.total_chunks, sp.raw_chunks, sp.fill_chunks, sp.dont_care_chunks, hb(sp.size)
        );
        for x in &sp.issues {
            let _ = writeln!(s, "  warning: {x}");
        }
    }
    let _ = writeln!(s, "  content: {}", describe_content(i));
    if let Some(f) = &i.file_system {
        let _ = writeln!(
            s,
            "  {} file system{}: {}, {} files ({} intact, {} damaged, {} unknown), {} folders",
            f.kind,
            f.label
                .as_deref()
                .map(|l| format!(" '{l}'"))
                .unwrap_or_default(),
            hb(f.size_bytes),
            f.summary.files,
            f.summary.intact_files,
            f.summary.damaged_files,
            f.summary.unknown_files,
            f.summary.directories
        );
        for (k, v) in &f.details {
            let _ = writeln!(s, "    {k}: {v}");
        }
        for x in f.issues.iter().take(10) {
            let _ = writeln!(s, "    {:?}: {}", x.severity, x.message);
        }
    }
    if let Some(l) = &i.layout {
        if l.android {
            let _ = writeln!(
                s,
                "  Android device layout{}",
                if l.ab {
                    format!(", A/B slots: {}", l.pairs.join(" "))
                } else {
                    ", no A/B slots".into()
                }
            );
        }
    }
    if !i.partitions.is_empty() {
        let _ = writeln!(
            s,
            "  {:>3}  {:<24} {:>10}  {:<28} role",
            "#", "partition", "size", "content"
        );
        for p in &i.partitions {
            let num = if p.logical {
                "lp".to_string()
            } else {
                p.number.to_string()
            };
            let _ = writeln!(
                s,
                "  {num:>3}  {:<24} {:>10}  {:<28} {}{}",
                p.name,
                hb(p.size),
                p.content,
                p.role.unwrap_or(""),
                if p.unrescued_bytes > 0 {
                    format!("  [{} not rescued]", hb(p.unrescued_bytes))
                } else {
                    String::new()
                }
            );
        }
    }
    if let Some(d) = &i.dynamic {
        let m = &d.metadata;
        let _ = writeln!(
            s,
            "  dynamic partitions: LP metadata {} from slot {} ({} copy), {} slots of {} bytes, groups: {}",
            m.version,
            m.slot,
            m.copy,
            d.geometry.metadata_slot_count,
            d.geometry.metadata_max_size,
            m.groups.iter().map(|g| g.name.as_str()).collect::<Vec<_>>().join(", ")
        );
        for x in &d.issues {
            let _ = writeln!(s, "  warning: {x}");
        }
    }
    if let Some(b) = &i.boot {
        render_boot(&mut s, b, false);
    }
    if let Some(v) = &i.vbmeta {
        render_vbmeta(&mut s, v);
    }
    if let Some(b) = &i.backup {
        let _ = writeln!(
            s,
            "  Android backup v{}, {}, encryption {}",
            b.version,
            if b.compressed { "compressed" } else { "plain" },
            b.encryption
        );
    }
    if let Some(e) = &i.encryption {
        let _ = writeln!(s, "  encryption: {}", e.detail);
    }
    for x in &i.issues {
        let _ = writeln!(s, "  warning: {x}");
    }
    s
}

fn render_volume(s: &mut String, v: &Volume, list: bool) {
    let r = &v.file_system;
    let _ = writeln!(
        s,
        "{} ({}): {}{}, {} files: {} intact, {} damaged, {} unknown",
        v.partition.as_deref().unwrap_or("volume"),
        v.path.join(" > "),
        r.kind.name(),
        r.label
            .as_deref()
            .map(|l| format!(" '{l}'"))
            .unwrap_or_default(),
        r.summary.files,
        r.summary.intact_files,
        r.summary.damaged_files,
        r.summary.unknown_files
    );
    if let Some(e) = &v.encryption {
        if e.scheme != "none" {
            let _ = writeln!(s, "  encryption: {}", e.detail);
        }
    }
    if list {
        for e in &r.entries {
            let size = e.size.map(|n| n.to_string()).unwrap_or_default();
            let kind = match e.kind {
                EntryKind::Directory => "dir",
                EntryKind::Symlink => "link",
                EntryKind::Other => "other",
                EntryKind::Lost => "LOST",
                EntryKind::File => e.status.label(),
            };
            let _ = writeln!(s, "  {kind:<8} {size:>12}  {}", e.path);
        }
    }
    for x in r.issues.iter().take(30) {
        let _ = writeln!(s, "  {:?}: {}", x.severity, x.message);
    }
}

#[cfg(test)]
mod tests;
