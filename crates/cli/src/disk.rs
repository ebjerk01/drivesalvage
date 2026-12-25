// SPDX-License-Identifier: GPL-3.0-or-later
//! `disk parts`, `disk files`, `disk extract` and `disk info`: the partitions
//! and files of a rescued disk image (or a memory card / USB stick image),
//! which files are intact or damaged, deleted files that can still be
//! recovered, and copying them out.
//!
//! Provenance: original code over `drivesalvage-diskfs` (partition tables,
//! FAT, exFAT and the other disk file systems, each written from its public
//! specification) and `drivesalvage-image` (GNU ddrescue mapfiles). The image
//! and the mapfile are opened read-only, only after `stat` shows regular
//! files; VHD, VHDX, DMG, ISZ, qcow2, VMDK, VDI and E01 containers are read
//! through `drivesalvage-formats`.

use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;

use drivesalvage_discfs::report::join_path;
use drivesalvage_discfs::{
    extract_entries, BadRanges, DiscImage, Entry, EntryKind, ExtractOptions, ExtractReport,
    Severity,
};
use drivesalvage_diskfs::partition::{self, Partition, PartitionTable};
use drivesalvage_diskfs::{analyze_volume, FsOptions, FsReport};
use drivesalvage_formats::container::Reader;
use drivesalvage_image::mapfile::BlockStatus;
use drivesalvage_image::stats::human_bytes;

use crate::files::regular_input;
use crate::salvage::ProgressMode;
use crate::{to_json, Done, TOOL, VERSION};

/// The readers and the entry types, for the desktop app (which depends on
/// this crate only).
pub use drivesalvage_discfs::{Entry as FsEntry, EntryKind as FsEntryKind, Recovery, Status};
pub use drivesalvage_diskfs as diskfs;

/// Most entries printed per volume in the human listing of `disk files`.
const SHOW_ENTRIES: usize = 100_000;
/// Most issues printed per volume.
const SHOW_ISSUES: usize = 30;

pub const HELP: &str = "\
drivesalvage disk - partitions and files of a rescued disk image

USAGE:
    drivesalvage disk parts <IMAGE> [--map MAPFILE] [--search] [--json]
    drivesalvage disk files <IMAGE> [--map MAPFILE] [--partition N | --offset BYTES]
                       [--search] [--deleted] [--json]
    drivesalvage disk extract <IMAGE> -o <DIR> [--map MAPFILE]
                       [--partition N | --offset BYTES] [--search] [--deleted]
                       [--include-damaged] [--path PREFIX] [--force] [--json]
                       [--progress text|jsonl|none]
    drivesalvage disk info <IMAGE> [--map MAPFILE] [--search] [--json]
    ... any of them with [--unlock] [--key-file F | --password-stdin] [--pim N]
                       [--truecrypt] [--system] [--hash H]: an encrypted volume

IMAGE is a disk image: what `drivesalvage image` (or GNU ddrescue) rescued, a
raw .img/.dd of a disk, memory card or USB stick, or a VHD, VHDX, DMG, ISZ,
qcow2, VMDK, VDI or E01 (EnCase) image. The mapfile says which bytes were rescued; without --map, a
mapfile next to the image (IMAGE.map, or the same name ending in .map) is
used when there is one (--no-map: none).

An Acronis True Image .tibx backup opens as the disk it holds (or its first
partition when the partition table was not backed up): --backup-version N,
--backup-disk N and --backup-part N choose another; an encrypted backup takes
--key-file F or --password-stdin. Damaged chunks are found by their checksums
(no mapfile). See docs/ACRONIS.md.

    parts      The partition table (MBR with logical partitions, GPT; or a
               file system without a table) and the file system in each
               partition. --search also looks for lost partitions (a wiped
               or damaged table) by their boot sectors and superblocks.
    files      Every file and folder, with whether its data was rescued
               (intact / DAMAGED with the unreadable bytes / UNKNOWN when its
               metadata is lost). --deleted also lists deleted files the file
               system still has records of, rated good / partial / poor (how
               likely their data is still there).
    extract    Copy the intact files into DIR, keeping the tree. With
               --include-damaged, damaged files too (holes zero-filled, a
               <name>.damage.json sidecar each). With --deleted, recoverable
               deleted files go to DIR/_deleted/... with a
               <name>.recovery.json sidecar (rating and notes); those rated
               poor are skipped. --path copies only that file or folder.
               Several volumes go to DIR/partition-N/. Never overwrites
               without --force; never writes to the image or the mapfile.
    info       Partitions, file system per partition and totals, in plain
               words.

OPTIONS:
    --map MAPFILE    GNU ddrescue mapfile of the image.
    --no-map         Do not look for a mapfile next to the image.
    --partition N    Only partition N (as `disk parts` numbers it).
    --offset BYTES   Only the volume at this byte offset in the image.
    --search         Also search for lost partitions.
    --deleted        Also list / extract deleted files.
    -o, --output DIR Where `extract` writes.
    --include-damaged, --path PREFIX, --force: see extract.
    --progress P     text lines on stderr (default), jsonl on stdout, none.
    --json           Machine-readable output.
    --unlock         The volume (--partition N / --offset BYTES, else the one at
                     the start or the only encrypted partition) is encrypted
                     (LUKS1, LUKS2, VeraCrypt, TrueCrypt, BitLocker): unlock it
                     with your key and read the decrypted volume. The key comes
                     from --key-file F, --password-stdin (first line of stdin)
                     or a terminal prompt; see drivesalvage unlock --help.

See docs/DISKFS.md and docs/ENCRYPTED.md.
";

/// Which `disk` subcommand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sub {
    /// `disk parts`.
    Parts,
    /// `disk files`.
    Files,
    /// `disk extract`.
    Extract,
    /// `disk info`.
    Info,
}

/// Which volumes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Select {
    /// Every recognised volume.
    #[default]
    All,
    /// Partition number N.
    Partition(u32),
    /// The volume at this byte offset.
    Offset(u64),
}

/// Parsed `disk` arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskArgs {
    pub sub: Sub,
    pub image: PathBuf,
    pub map: Option<PathBuf>,
    pub no_map: bool,
    pub select: Select,
    pub search: bool,
    pub deleted: bool,
    pub json: bool,
    pub out: Option<PathBuf>,
    pub include_damaged: bool,
    pub path: Option<String>,
    pub force: bool,
    pub progress: ProgressMode,
    /// Encrypted volume: where the key comes from (`--unlock` ...).
    pub unlock: crate::unlock::KeyArgs,
    /// Acronis `.tibx`: which version, disk or partition (`--backup-*`).
    pub backup: crate::acronis::Pick,
}

fn usage(msg: impl Into<String>) -> Done {
    Done {
        out: String::new(),
        err: format!("{}\n\n{HELP}", msg.into()),
        code: 2,
    }
}

/// Parse the words after `disk`. `Ok(None)` means help was asked for.
pub fn parse(args: &[String]) -> Result<Option<DiskArgs>, String> {
    let mut it = args.iter().map(String::as_str);
    let sub = match it.next() {
        Some("parts") => Sub::Parts,
        Some("files") => Sub::Files,
        Some("extract") => Sub::Extract,
        Some("info") => Sub::Info,
        Some("-h" | "--help" | "help") | None => return Ok(None),
        Some(s) => {
            return Err(format!(
                "disk: unknown subcommand '{s}' (expected parts, files, extract or info)"
            ))
        }
    };
    let cmd = match sub {
        Sub::Parts => "disk parts",
        Sub::Files => "disk files",
        Sub::Extract => "disk extract",
        Sub::Info => "disk info",
    };
    let mut a = DiskArgs {
        sub,
        image: PathBuf::new(),
        map: None,
        no_map: false,
        select: Select::All,
        search: false,
        deleted: false,
        json: false,
        out: None,
        include_damaged: false,
        path: None,
        force: false,
        progress: ProgressMode::Text,
        unlock: crate::unlock::KeyArgs::default(),
        backup: crate::acronis::Pick::default(),
    };
    let mut image = None;
    let mut only_positional = false;
    while let Some(w) = it.next() {
        if only_positional || !w.starts_with('-') || w == "-" {
            if image.replace(PathBuf::from(w)).is_some() {
                return Err(format!("{cmd}: only one <IMAGE> may be given"));
            }
            continue;
        }
        let (flag, inline) = match w.split_once('=') {
            Some((f, v)) if w.starts_with("--") => (f, Some(v)),
            _ => (w, None),
        };
        let mut value = |name: &str| -> Result<String, String> {
            match inline {
                Some(v) => Ok(v.to_string()),
                None => it
                    .next()
                    .map(str::to_string)
                    .ok_or_else(|| format!("{name} needs a value")),
            }
        };
        let switch = |name: &str| -> Result<bool, String> {
            match inline {
                Some(_) => Err(format!("{name} takes no value")),
                None => Ok(true),
            }
        };
        let volumes = sub != Sub::Parts && sub != Sub::Info;
        let extract = sub == Sub::Extract;
        match flag {
            "--" => only_positional = true,
            "-h" | "--help" => return Ok(None),
            "--json" => a.json = switch("--json")?,
            "--map" => a.map = Some(PathBuf::from(value("--map")?)),
            "--no-map" => a.no_map = switch("--no-map")?,
            "--search" => a.search = switch("--search")?,
            "--partition" => {
                let v = value("--partition")?;
                let n = v
                    .parse::<u32>()
                    .map_err(|_| format!("--partition: '{v}' is not a partition number"))?;
                if a.select != Select::All {
                    return Err(format!("{cmd}: give --partition or --offset, not both"));
                }
                a.select = Select::Partition(n);
            }
            "--offset" => {
                let n = crate::args::parse_u64("--offset", &value("--offset")?)?;
                if a.select != Select::All {
                    return Err(format!("{cmd}: give --partition or --offset, not both"));
                }
                a.select = Select::Offset(n);
            }
            "--deleted" if volumes => a.deleted = switch("--deleted")?,
            "-o" | "--output" if extract => a.out = Some(PathBuf::from(value("-o")?)),
            "--include-damaged" if extract => a.include_damaged = switch("--include-damaged")?,
            "--force" if extract => a.force = switch("--force")?,
            "--path" if extract => {
                let p = value("--path")?;
                let p = format!("/{}", p.trim_matches('/'));
                a.path = Some(p);
            }
            "--progress" if extract => {
                a.progress = match value("--progress")?.as_str() {
                    "text" => ProgressMode::Text,
                    "jsonl" => ProgressMode::Jsonl,
                    "none" => ProgressMode::None,
                    v => {
                        return Err(format!(
                            "unknown --progress '{v}' (expected text, jsonl or none)"
                        ))
                    }
                }
            }
            f if crate::unlock::KEY_FLAGS.contains(&f) => {
                a.unlock.apply(f, inline.is_some(), &mut value)?
            }
            f if crate::acronis::PICK_FLAGS.contains(&f) => a.backup.apply(f, &value(f)?)?,
            f => {
                if let Some(e) = crate::unlock::refuse_password_flag(f) {
                    return Err(e);
                }
                return Err(format!("{cmd}: unknown option '{f}'"));
            }
        }
    }
    a.image = image.ok_or_else(|| format!("{cmd}: missing <IMAGE>"))?;
    if sub == Sub::Extract && a.out.is_none() {
        return Err("disk extract: missing -o <DIR>".into());
    }
    if a.map.is_some() && a.no_map {
        return Err(format!("{cmd}: give --map or --no-map, not both"));
    }
    if matches!(sub, Sub::Parts | Sub::Info) && a.select != Select::All && !a.unlock.wanted() {
        return Err(format!(
            "{cmd}: --partition and --offset choose the encrypted volume with --unlock; \
             without it they apply to files and extract"
        ));
    }
    Ok(Some(a))
}

/// An opened disk image.
pub struct Opened {
    /// The image, byte-addressed from its start.
    pub img: DiscImage<Reader>,
    /// The mapfile used.
    pub map: Option<PathBuf>,
    /// The mapfile was found next to the image (not given).
    pub map_found: bool,
    /// Container format (`vhd`, `vhdx`, `dmg`, `isz`), when not a raw image.
    pub container: Option<&'static str>,
    /// Bytes of the image (decoded).
    pub size: u64,
    /// Bytes the mapfile marks as rescued, when there is one.
    pub rescued_bytes: Option<u64>,
}

/// A mapfile next to `image`: `IMAGE.map`, or the image's name with its
/// extension replaced by `.map` (as `drivesalvage image` and the desktop
/// app name them).
pub fn find_map(image: &Path) -> Option<PathBuf> {
    let mut a = image.as_os_str().to_owned();
    a.push(".map");
    [PathBuf::from(a), image.with_extension("map")]
        .into_iter()
        .find(|p| p != image && p.is_file())
}

/// Open a disk image read-only, with its mapfile (`map`, else one found
/// next to it when `auto_map`).
pub fn open(image: &Path, map: Option<&Path>, auto_map: bool) -> Result<Opened, String> {
    regular_input("image", image)?;
    // A volume file (`raid assemble --volume`): the array or LV it names,
    // read through its members, with what cannot be rebuilt as bad ranges.
    if drivesalvage_raid::volume::is_volume_file(image) {
        if map.is_some() {
            return Err(format!(
                "--map applies to a raw image; {} is a volume file (its members' mapfiles are used)",
                image.display()
            ));
        }
        let spec = drivesalvage_raid::volume::read_file(image)?;
        let v = drivesalvage_raid::volume::open(&spec)?;
        let bad = v.source.bad().clone();
        let rescued = v
            .source
            .size()
            .saturating_sub(bad.total_below(v.source.size()));
        let reader: Reader = Box::new(drivesalvage_raid::Reader::new(v.source));
        let img = DiscImage::new(reader, 0, bad)
            .map_err(|e| format!("cannot read volume {}: {e}", image.display()))?;
        let size = img.size();
        return Ok(Opened {
            img,
            map: None,
            map_found: false,
            container: Some("volume"),
            size,
            rescued_bytes: Some(rescued),
        });
    }
    let (reader, container): (Reader, Option<&'static str>) =
        match drivesalvage_formats::container::open(image)
            .map_err(|e| format!("cannot open image {}: {e}", image.display()))?
        {
            Some((info, r)) => (r, Some(info.kind.name())),
            None => {
                let f = File::open(image)
                    .map_err(|e| format!("cannot open image {}: {e}", image.display()))?;
                (Box::new(BufReader::with_capacity(1 << 16, f)), None)
            }
        };
    let (map, map_found) = match map {
        Some(m) => (Some(m.to_path_buf()), false),
        None if auto_map => match find_map(image) {
            Some(m) => (Some(m), true),
            None => (None, false),
        },
        None => (None, false),
    };
    if container.is_some() && map.is_some() && !map_found {
        return Err(format!(
            "--map applies to a raw image; {} is a {} container",
            image.display(),
            container.unwrap_or("")
        ));
    }
    let (bad, rescued) = match &map {
        Some(m) if container.is_none() => {
            let mf = crate::map::load(m)?;
            let rescued = mf
                .blocks
                .iter()
                .filter(|b| b.status == BlockStatus::Finished)
                .map(|b| b.size)
                .sum::<u64>();
            (BadRanges::from_mapfile(&mf, 0), Some(rescued))
        }
        _ => (BadRanges::new(), None),
    };
    let map = if container.is_some() { None } else { map };
    let img = DiscImage::new(reader, 0, bad)
        .map_err(|e| format!("cannot read image {}: {e}", image.display()))?;
    let size = img.size();
    Ok(Opened {
        img,
        map,
        map_found,
        container,
        size,
        rescued_bytes: rescued,
    })
}

/// One volume of the image, read.
#[derive(Debug, Clone, Serialize)]
pub struct Volume {
    /// Where it is.
    pub partition: Partition,
    /// Its file system (absent when none was recognised).
    pub file_system: Option<FsReport>,
}

/// A progress event.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum Progress {
    /// Searching for lost partitions: `done` of `total` bytes.
    Search {
        /// Bytes searched.
        done: u64,
        /// Bytes in the image.
        total: u64,
    },
    /// Reading volume `index` (1-based) of `total`.
    Volume {
        /// 1-based.
        index: u64,
        /// Volumes to read.
        total: u64,
        /// Byte offset in the image.
        offset: u64,
    },
    /// Copying file `index` (1-based) of `total`.
    Extract {
        /// 1-based.
        index: u64,
        /// Files to copy.
        total: u64,
        /// Path in the volume.
        path: String,
        /// Size.
        bytes: u64,
    },
}

/// The partition table and the volumes `select` chooses, read (with deleted
/// files when `deleted`). `progress` returning false cancels.
pub fn scan(
    o: &mut Opened,
    search: bool,
    select: Select,
    deleted: bool,
    progress: &mut dyn FnMut(Progress) -> bool,
) -> Result<(PartitionTable, Vec<Volume>), String> {
    let mut cancelled = false;
    let table = partition::read_with(&mut o.img, search, &mut |done, total| {
        let go = progress(Progress::Search { done, total });
        cancelled |= !go;
        go
    });
    if cancelled {
        return Err("cancelled".into());
    }
    let chosen: Vec<Partition> = match select {
        Select::All => table.partitions.clone(),
        Select::Partition(n) => {
            let p = table
                .partitions
                .iter()
                .find(|p| p.number == n && !p.found_by_search)
                .ok_or_else(|| {
                    format!(
                        "no partition {n} (the image has {}; see `disk parts`)",
                        numbers(&table)
                    )
                })?;
            vec![p.clone()]
        }
        Select::Offset(off) => match table.partitions.iter().find(|p| p.offset == off) {
            Some(p) => vec![p.clone()],
            // Not in the table: read whatever starts there.
            None => vec![Partition {
                number: 0,
                offset: off,
                length: o.size.saturating_sub(off),
                type_id: "offset".into(),
                type_name: Some("given with --offset".into()),
                name: None,
                found_by_search: false,
                guid: None,
                bootable: false,
                logical: false,
                fs: None,
                notes: Vec::new(),
            }],
        },
    };
    let total = chosen.len() as u64;
    let mut out = Vec::new();
    for (i, p) in chosen.into_iter().enumerate() {
        if !progress(Progress::Volume {
            index: i as u64 + 1,
            total,
            offset: p.offset,
        }) {
            return Err("cancelled".into());
        }
        let fs = if p.offset < o.size {
            let mut v = partition::volume(&mut o.img, p.offset, p.length)
                .map_err(|e| format!("cannot read the volume at byte {}: {e}", p.offset))?;
            analyze_volume(&mut v, FsOptions { deleted })
        } else {
            None
        };
        out.push(Volume {
            partition: p,
            file_system: fs,
        });
    }
    Ok((table, out))
}

fn numbers(t: &PartitionTable) -> String {
    let v: Vec<String> = t
        .partitions
        .iter()
        .filter(|p| !p.found_by_search)
        .map(|p| p.number.to_string())
        .collect();
    if v.is_empty() {
        "no numbered partitions".into()
    } else {
        format!("partition(s) {}", v.join(", "))
    }
}

/// What to copy out of a volume.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtractOpts {
    /// Also damaged files (holes zero-filled, with a sidecar).
    pub include_damaged: bool,
    /// Replace existing files.
    pub force: bool,
    /// Also deleted files rated good or partial (under `_deleted/`).
    pub deleted: bool,
    /// Only this path (file or folder) and what is below it.
    pub path: Option<String>,
}

/// The outcome of copying a volume's files.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Extracted {
    /// Files written, skipped and failed.
    pub report: ExtractReport,
    /// Deleted files written.
    pub deleted_written: u64,
    /// Deleted files not written because their rating is poor.
    pub deleted_poor: u64,
    /// Stopped before the end.
    pub cancelled: bool,
}

fn under(path: &str, prefix: &str) -> bool {
    prefix == "/"
        || path == prefix
        || (path.starts_with(prefix) && path.as_bytes().get(prefix.len()) == Some(&b'/'))
}

/// The entries of a report as written by `extract`: live entries as they
/// are, deleted ones under `/_deleted`. `pick` chooses entries (all when
/// `None`).
pub fn plan(r: &FsReport, opts: &ExtractOpts, pick: Option<&dyn Fn(&Entry) -> bool>) -> Vec<Entry> {
    let wanted = |e: &Entry| {
        opts.path.as_deref().is_none_or(|p| under(&e.path, p)) && pick.is_none_or(|f| f(e))
    };
    let mut v: Vec<Entry> = r.entries.iter().filter(|e| wanted(e)).cloned().collect();
    if opts.deleted {
        for e in r.deleted.iter().filter(|e| wanted(e)) {
            let mut d = e.clone();
            d.components.insert(0, "_deleted".into());
            d.path = join_path(&d.components);
            v.push(d);
        }
    }
    v
}

/// Copy the entries `plan` chose from volume `v` of `o` into `out`.
/// `progress` returning false stops after the current file.
pub fn extract(
    o: &mut Opened,
    v: &Volume,
    entries: &[Entry],
    out: &Path,
    opts: &ExtractOpts,
    progress: &mut dyn FnMut(Progress) -> bool,
) -> Result<Extracted, String> {
    let mut vol = partition::volume(&mut o.img, v.partition.offset, v.partition.length)
        .map_err(|e| format!("cannot read the volume at byte {}: {e}", v.partition.offset))?;
    fs::create_dir_all(out).map_err(|e| format!("cannot create {}: {e}", out.display()))?;
    let eo = ExtractOptions {
        include_damaged: opts.include_damaged,
        force: opts.force,
    };
    let mut res = Extracted::default();
    let files = entries.iter().filter(|e| e.kind == EntryKind::File).count() as u64;
    let mut index = 0;
    for e in entries {
        if e.kind == EntryKind::File {
            index += 1;
            if !progress(Progress::Extract {
                index,
                total: files,
                path: e.path.clone(),
                bytes: e.size.unwrap_or(0),
            }) {
                res.cancelled = true;
                break;
            }
        }
        if e.deleted && e.recovery == Some(Recovery::Poor) {
            if e.kind == EntryKind::File {
                res.deleted_poor += 1;
                res.report
                    .skipped
                    .push(drivesalvage_discfs::extract::NotWritten {
                        path: e.path.clone(),
                        reason: "deleted, and its space has been reused (recovery: poor)".into(),
                    });
            }
            continue;
        }
        // Compressed EROFS files are decompressed only now (android).
        let mut ready = e.clone();
        if let Err(err) = drivesalvage_diskfs::prepare_entry(&mut vol, &mut ready) {
            ready.set_unknown(format!("cannot decompress: {err}"));
        }
        let e = &ready;
        let r = extract_entries(&mut vol, std::slice::from_ref(e), out, eo, None)
            .map_err(|err| format!("cannot write into {}: {err}", out.display()))?;
        if e.deleted {
            for w in &r.written {
                res.deleted_written += 1;
                let mut side = PathBuf::from(&w.output).into_os_string();
                side.push(".recovery.json");
                let text = to_json(&serde_json::json!({
                    "path": e.path.trim_start_matches("/_deleted"),
                    "deleted": true,
                    "recovery": e.recovery,
                    "size": e.size,
                    "notes": e.notes,
                    "meaning": "good: every cluster of the file was still free, the data is very \
                                likely intact; partial: some of its space was reused or its \
                                layout was guessed, parts may be wrong",
                }));
                let made = if opts.force {
                    OpenOptions::new()
                        .write(true)
                        .create(true)
                        .truncate(true)
                        .open(&side)
                } else {
                    OpenOptions::new().write(true).create_new(true).open(&side)
                };
                if let Err(err) = made.and_then(|mut f| f.write_all(text.as_bytes())) {
                    res.report
                        .errors
                        .push(drivesalvage_discfs::extract::NotWritten {
                            path: e.path.clone(),
                            reason: format!("cannot write its recovery sidecar: {err}"),
                        });
                }
            }
        }
        merge(&mut res.report, r);
    }
    Ok(res)
}

/// The first `max` bytes of entry `e` of the volume at partition `p`
/// (previews). Fails on unrescued bytes.
pub fn read_file(o: &mut Opened, p: &Partition, e: &Entry, max: u64) -> Result<Vec<u8>, String> {
    let mut vol = partition::volume(&mut o.img, p.offset, p.length)
        .map_err(|err| format!("cannot read the volume at byte {}: {err}", p.offset))?;
    drivesalvage_discfs::read_entry_data(&mut vol, e, max)
}

fn merge(a: &mut ExtractReport, b: ExtractReport) {
    a.written.extend(b.written);
    a.directories += b.directories;
    a.skipped.extend(b.skipped);
    a.errors.extend(b.errors);
    a.bytes_written += b.bytes_written;
}

/// Totals over the volumes, for people.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Totals {
    pub files: u64,
    pub intact: u64,
    pub damaged: u64,
    pub unknown: u64,
    pub photos_intact: u64,
    pub photos_damaged: u64,
    pub videos_intact: u64,
    pub deleted_good: u64,
    pub deleted_partial: u64,
    pub deleted_poor: u64,
    pub bytes: u64,
    pub reconstructed: u64,
}

/// Whether a file name looks like a photo (camera or picture format).
pub fn is_photo(path: &str) -> bool {
    ext_in(
        path,
        &[
            "jpg", "jpeg", "png", "heic", "heif", "gif", "bmp", "tif", "tiff", "webp", "cr2",
            "cr3", "nef", "arw", "dng", "raf", "orf", "rw2", "srw", "pef",
        ],
    )
}

/// Whether a file name looks like a video.
pub fn is_video(path: &str) -> bool {
    ext_in(
        path,
        &[
            "mp4", "mov", "avi", "mts", "m2ts", "3gp", "mkv", "wmv", "mpg", "mpeg", "m4v",
        ],
    )
}

fn ext_in(path: &str, list: &[&str]) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, e)| list.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// Count the files of the volumes.
pub fn totals(vols: &[Volume]) -> Totals {
    let mut t = Totals::default();
    for r in vols.iter().filter_map(|v| v.file_system.as_ref()) {
        for e in r.entries.iter().filter(|e| e.kind == EntryKind::File) {
            t.files += 1;
            t.bytes += e.size.unwrap_or(0);
            if e.reconstructed {
                t.reconstructed += 1;
            }
            match e.status {
                Status::Intact => {
                    t.intact += 1;
                    if is_photo(&e.path) {
                        t.photos_intact += 1;
                    }
                    if is_video(&e.path) {
                        t.videos_intact += 1;
                    }
                }
                Status::Damaged { .. } => {
                    t.damaged += 1;
                    if is_photo(&e.path) {
                        t.photos_damaged += 1;
                    }
                }
                Status::Unknown { .. } => t.unknown += 1,
            }
        }
        for e in r.deleted.iter().filter(|e| e.kind == EntryKind::File) {
            match e.recovery {
                Some(Recovery::Good) => t.deleted_good += 1,
                Some(Recovery::Partial) => t.deleted_partial += 1,
                _ => t.deleted_poor += 1,
            }
        }
    }
    t
}

fn n(x: u64) -> String {
    // 1234567 -> 1,234,567
    let s = x.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn plural(x: u64, one: &str, many: &str) -> String {
    format!("{} {}", n(x), if x == 1 { one } else { many })
}

/// One plain-language sentence: "1,204 photos intact, 12 damaged, 37
/// deleted files can probably be recovered".
pub fn plain_summary(t: &Totals, deleted_listed: bool) -> String {
    let mut parts = Vec::new();
    if t.files == 0 {
        parts.push("no files found".to_string());
    } else if t.photos_intact + t.photos_damaged > t.files / 2 {
        parts.push(format!(
            "{} intact",
            plural(t.photos_intact, "photo", "photos")
        ));
        let others = t.intact - t.photos_intact;
        if others > 0 {
            parts.push(format!(
                "{} intact",
                plural(others, "other file", "other files")
            ));
        }
    } else {
        parts.push(format!("{} intact", plural(t.intact, "file", "files")));
    }
    if t.damaged > 0 {
        parts.push(format!("{} damaged", n(t.damaged)));
    }
    if t.unknown > 0 {
        parts.push(format!("{} whose place on the disk is lost", n(t.unknown)));
    }
    if deleted_listed {
        let rec = t.deleted_good + t.deleted_partial;
        if rec > 0 {
            let mut s = format!(
                "{} can probably be recovered",
                plural(rec, "deleted file", "deleted files")
            );
            if t.deleted_partial > 0 {
                let _ = write!(s, " ({} only in part)", n(t.deleted_partial));
            }
            parts.push(s);
        } else {
            parts.push("no recoverable deleted files".into());
        }
    }
    parts.join(", ")
}

/// `disk ...`: parse and run (signals stop long work; progress on stderr,
/// or stdout with `--progress jsonl`).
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
    let key = if a.unlock.wanted() {
        match crate::unlock::read_key(&a.unlock, &a.image.display().to_string()) {
            Ok(k) => Some(k),
            Err(e) => return Done::fail(e),
        }
    } else {
        None
    };
    if a.progress == ProgressMode::Jsonl {
        execute(&a, key.as_ref(), &cancel, &mut io::stdout())
    } else {
        execute(&a, key.as_ref(), &cancel, &mut io::stderr())
    }
}

/// `disk ...` with a caller's cancel check and progress sink (for the
/// desktop app: [`crate::api::disk`]). An encrypted volume's key can only
/// come from `--key-file` here (no terminal, standard input is the caller's).
pub fn run_with(args: &[String], cancel: &dyn Fn() -> bool, live: &mut dyn Write) -> Done {
    match parse(args) {
        Ok(Some(a)) => {
            let key = if a.unlock.wanted() {
                if a.unlock.key_file.is_none() {
                    return Done::fail(
                        "unlock: give the key with --key-file here (no prompt or standard input)",
                    );
                }
                match crate::unlock::read_key(&a.unlock, "") {
                    Ok(k) => Some(k),
                    Err(e) => return Done::fail(e),
                }
            } else {
                None
            };
            execute(&a, key.as_ref(), cancel, live)
        }
        Ok(None) => Done::ok(HELP.to_string()),
        Err(e) => usage(e),
    }
}

#[derive(Serialize)]
struct Output<'a> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    image: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    container: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mapfile: Option<String>,
    image_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    rescued_bytes: Option<u64>,
    table: &'a PartitionTable,
    #[serde(skip_serializing_if = "Option::is_none")]
    volumes: Option<&'a [Volume]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    totals: Option<Totals>,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    extract: Option<Vec<VolumeExtract>>,
}

#[derive(Serialize)]
struct VolumeExtract {
    offset: u64,
    output: String,
    #[serde(flatten)]
    result: Extracted,
}

/// Run parsed `disk` arguments; `key` unlocks an encrypted volume
/// (`--unlock`).
pub fn execute(
    a: &DiskArgs,
    key: Option<&crate::unlock::Key>,
    cancel: &dyn Fn() -> bool,
    live: &mut dyn Write,
) -> Done {
    // An Acronis .tibx: the chosen version's disk or partition (its key, if
    // any, opens the backup, not a volume inside it).
    let tibx = crate::acronis::is_tibx(&a.image);
    if !tibx && a.backup.any() {
        return Done::fail(format!(
            "--backup-version, --backup-disk and --backup-part apply to Acronis .tibx backups; \
             {} is not one",
            a.image.display()
        ));
    }
    let opened = if tibx {
        let key = key.map(|k| crate::acronis::password_of(k, &a.unlock));
        crate::acronis::open_disk(&a.image, a.map.as_deref(), &a.backup, key.as_ref(), true)
    } else {
        open(&a.image, a.map.as_deref(), !a.no_map)
    };
    let key = if tibx { None } else { key };
    let mut o = match opened {
        Ok(o) => o,
        Err(e) => return Done::fail(e),
    };
    // An encrypted volume: from here on `o` is its decrypted view (a whole
    // volume, so no partition is selected in it).
    let mut chosen = a.select;
    if let Some(key) = key {
        let opts = match a.unlock.options() {
            Ok(x) => x,
            Err(e) => return usage(e),
        };
        o = match crate::unlock::open_volume(o, a.select, key, &opts) {
            Ok(u) => {
                if a.progress == ProgressMode::Text {
                    let _ = writeln!(live, "disk: {}", crate::unlock::describe(&u));
                }
                u.opened
            }
            Err(e) => return Done::fail(e),
        };
        chosen = Select::All;
    }
    let mode = a.progress;
    let mut last_step = u64::MAX;
    let mut say = |p: &Progress, live: &mut dyn Write| {
        let _ = match mode {
            ProgressMode::Jsonl => writeln!(
                live,
                "{}",
                serde_json::json!({"type": "progress", "progress": p})
            ),
            ProgressMode::Text => match p {
                Progress::Search { done, total }
                    if (done.saturating_mul(20) / (*total).max(1)) != last_step =>
                {
                    last_step = done.saturating_mul(20) / (*total).max(1);
                    writeln!(
                        live,
                        "disk: searching for lost partitions, {} of {}",
                        human_bytes(*done),
                        human_bytes(*total)
                    )
                }
                Progress::Extract {
                    index,
                    total,
                    path,
                    bytes,
                } if a.sub == Sub::Extract => writeln!(
                    live,
                    "disk: [{index}/{total}] {path} ({})",
                    human_bytes(*bytes)
                ),
                _ => Ok(()),
            },
            ProgressMode::None => Ok(()),
        };
    };
    let deleted = a.deleted || a.sub == Sub::Info;
    let select = if matches!(a.sub, Sub::Parts) {
        Select::All
    } else {
        chosen
    };
    let scanned = {
        let mut cb = |p: Progress| {
            say(&p, live);
            !cancel()
        };
        if a.sub == Sub::Parts {
            let mut cancelled = false;
            let t = partition::read_with(&mut o.img, a.search, &mut |done, total| {
                cb(Progress::Search { done, total });
                cancelled |= cancel();
                !cancelled
            });
            if cancelled {
                Err("cancelled".to_string())
            } else {
                Ok((t, Vec::new()))
            }
        } else {
            scan(&mut o, a.search, select, deleted, &mut cb)
        }
    };
    let (table, vols) = match scanned {
        Ok(x) => x,
        Err(e) => return Done::fail(e),
    };
    let mut out = Output {
        tool: TOOL,
        version: VERSION,
        command: match a.sub {
            Sub::Parts => "disk parts",
            Sub::Files => "disk files",
            Sub::Extract => "disk extract",
            Sub::Info => "disk info",
        },
        image: a.image.display().to_string(),
        container: o.container,
        mapfile: o.map.as_ref().map(|m| m.display().to_string()),
        image_bytes: o.size,
        rescued_bytes: o.rescued_bytes,
        table: &table,
        volumes: None,
        totals: None,
        summary: None,
        extract: None,
    };
    let readable = vols.iter().any(|v| v.file_system.is_some());
    match a.sub {
        Sub::Parts => {
            let code = u8::from(table.partitions.is_empty());
            let text = if a.json {
                to_json(&out)
            } else {
                let mut s = header(a, &o);
                s.push_str(&render_table(&table));
                s
            };
            Done {
                out: text,
                err: String::new(),
                code,
            }
        }
        Sub::Files | Sub::Info => {
            let t = totals(&vols);
            let summary = plain_summary(&t, deleted);
            let text = if a.json {
                out.volumes = Some(&vols);
                out.totals = Some(t);
                out.summary = Some(summary);
                to_json(&out)
            } else {
                let mut s = header(a, &o);
                s.push_str(&render_table(&table));
                for v in &vols {
                    s.push_str(&render_volume(v, a.sub == Sub::Files));
                }
                let _ = writeln!(s, "\nIn short: {summary}.");
                s
            };
            Done {
                out: text,
                err: if readable {
                    String::new()
                } else {
                    "no readable file system found (try --search, or check the mapfile)".into()
                },
                code: u8::from(!readable),
            }
        }
        Sub::Extract => {
            let Some(dir) = &a.out else {
                return Done::fail("disk extract: missing -o <DIR>");
            };
            if !readable {
                return Done::fail(
                    "no readable file system found (try --search, or check the mapfile)",
                );
            }
            let opts = ExtractOpts {
                include_damaged: a.include_damaged,
                force: a.force,
                deleted: a.deleted,
                path: a.path.clone(),
            };
            let several = vols.iter().filter(|v| v.file_system.is_some()).count() > 1;
            let mut results = Vec::new();
            let mut cancelled = false;
            for v in vols.iter() {
                let Some(r) = &v.file_system else { continue };
                let target = if several {
                    dir.join(volume_dir(&v.partition))
                } else {
                    dir.clone()
                };
                let entries = plan(r, &opts, None);
                let mut cb = |p: Progress| {
                    say(&p, live);
                    !cancel()
                };
                match extract(&mut o, v, &entries, &target, &opts, &mut cb) {
                    Ok(x) => {
                        cancelled |= x.cancelled;
                        results.push(VolumeExtract {
                            offset: v.partition.offset,
                            output: target.display().to_string(),
                            result: x,
                        });
                    }
                    Err(e) => return Done::fail(e),
                }
                if cancelled {
                    break;
                }
            }
            let errors: usize = results.iter().map(|r| r.result.report.errors.len()).sum();
            let text = if a.json {
                out.extract = Some(results);
                to_json(&out)
            } else {
                render_extract(&results, cancelled)
            };
            Done {
                out: text,
                err: if cancelled {
                    "cancelled: the files copied so far are complete".into()
                } else {
                    String::new()
                },
                code: u8::from(errors > 0 || cancelled),
            }
        }
    }
}

/// The folder a volume is extracted to when there are several.
pub fn volume_dir(p: &Partition) -> String {
    if p.number > 0 && !p.found_by_search {
        format!("partition-{}", p.number)
    } else {
        format!("volume-at-{}", p.offset)
    }
}

fn header(a: &DiskArgs, o: &Opened) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "Image:    {} ({}{})",
        a.image.display(),
        human_bytes(o.size),
        o.container
            .map(|c| format!(", {c} container"))
            .unwrap_or_default()
    );
    match (&o.map, o.rescued_bytes) {
        (Some(m), Some(r)) => {
            let pct = if o.size > 0 {
                r as f64 * 100.0 / o.size as f64
            } else {
                0.0
            };
            let _ = writeln!(
                s,
                "Mapfile:  {}{} ({pct:.2}% of the image rescued)",
                m.display(),
                if o.map_found {
                    " (found next to the image)"
                } else {
                    ""
                }
            );
        }
        _ => {
            let _ = writeln!(s, "Mapfile:  none (every byte is assumed rescued)");
        }
    }
    s
}

fn render_table(t: &PartitionTable) -> String {
    let mut s = String::new();
    let scheme = match t.scheme.as_str() {
        "mbr" => "MBR".to_string(),
        "gpt" => "GPT".to_string(),
        "none" => "none (a file system starts at the first byte)".to_string(),
        _ => "none found".to_string(),
    };
    let _ = writeln!(
        s,
        "Table:    {scheme}{}",
        t.disk_id
            .as_ref()
            .map(|d| format!(" (disk id {d})"))
            .unwrap_or_default()
    );
    if !t.partitions.is_empty() {
        s.push_str("\n    #         start        size  file system  type\n");
        for p in &t.partitions {
            let num = if p.found_by_search {
                "-".to_string()
            } else {
                p.number.to_string()
            };
            let mut ty = p.type_name.clone().unwrap_or_else(|| p.type_id.clone());
            if let Some(n) = &p.name {
                let _ = write!(ty, " \"{n}\"");
            }
            if p.bootable {
                ty.push_str(", bootable");
            }
            if p.logical {
                ty.push_str(", logical");
            }
            let _ = writeln!(
                s,
                "  {num:>3}  {:>12}  {:>10}  {:<12} {ty}",
                p.offset,
                human_bytes(p.length),
                p.fs.map(|k| k.name()).unwrap_or("?"),
            );
            for n in &p.notes {
                let _ = writeln!(s, "       note: {n}");
            }
        }
        let _ = writeln!(s, "  (start in bytes)");
    }
    for i in &t.issues {
        let _ = writeln!(s, "{}: {}", sev(i.severity), i.message);
    }
    s
}

fn sev(s: Severity) -> &'static str {
    match s {
        Severity::Error => "ERROR",
        Severity::Warning => "warning",
        Severity::Info => "note",
    }
}

fn status_text(e: &Entry) -> String {
    match &e.status {
        Status::Intact => "intact".into(),
        Status::Damaged { bad_bytes, .. } => {
            format!("DAMAGED ({} unreadable)", human_bytes(*bad_bytes))
        }
        Status::Unknown { reason } => format!("UNKNOWN ({reason})"),
    }
}

fn render_volume(v: &Volume, list: bool) -> String {
    let mut s = String::new();
    let p = &v.partition;
    let where_ = if p.found_by_search {
        format!("volume found at byte {}", p.offset)
    } else if p.number == 0 {
        format!("volume at byte {}", p.offset)
    } else {
        format!("partition {}", p.number)
    };
    let Some(r) = &v.file_system else {
        let _ = writeln!(s, "\n== {where_}: no file system recognised");
        return s;
    };
    let _ = writeln!(
        s,
        "\n== {where_}: {}{}{}, {}, {} clusters",
        r.kind.name(),
        r.label
            .as_ref()
            .map(|l| format!(" \"{l}\""))
            .unwrap_or_default(),
        r.id.as_ref().map(|i| format!(" ({i})")).unwrap_or_default(),
        human_bytes(r.size_bytes),
        human_bytes(r.cluster_bytes)
    );
    if list {
        for e in r.entries.iter().take(SHOW_ENTRIES) {
            let kind = match e.kind {
                EntryKind::Directory => "dir ",
                EntryKind::Lost => "LOST",
                _ => "    ",
            };
            let _ = writeln!(
                s,
                "  {kind} {:>10}  {}{}  {}",
                e.size
                    .filter(|_| e.kind == EntryKind::File)
                    .map(human_bytes)
                    .unwrap_or_default(),
                e.path,
                if e.reconstructed {
                    "  [found by scan]"
                } else {
                    ""
                },
                if e.kind == EntryKind::Directory {
                    String::new()
                } else {
                    status_text(e)
                }
            );
        }
        if r.entries.len() > SHOW_ENTRIES {
            let _ = writeln!(
                s,
                "  ... {} more (use --json for the full list)",
                r.entries.len() - SHOW_ENTRIES
            );
        }
        if !r.deleted.is_empty() {
            let _ = writeln!(s, "  -- deleted --");
            for e in r.deleted.iter().take(SHOW_ENTRIES) {
                let rating = match e.recovery {
                    Some(Recovery::Good) => "good",
                    Some(Recovery::Partial) => "partial",
                    _ => "poor",
                };
                let _ = writeln!(
                    s,
                    "  {} {:>10}  {}  deleted, recovery {rating}{}",
                    if e.kind == EntryKind::Directory {
                        "dir "
                    } else {
                        "    "
                    },
                    e.size
                        .filter(|_| e.kind == EntryKind::File)
                        .map(human_bytes)
                        .unwrap_or_default(),
                    e.path,
                    match &e.status {
                        Status::Damaged { bad_bytes, .. } => {
                            format!(", {} unreadable", human_bytes(*bad_bytes))
                        }
                        _ => String::new(),
                    }
                );
            }
        }
    }
    let sm = &r.summary;
    let _ = writeln!(
        s,
        "  {} file(s), {} folder(s): {} intact, {} damaged, {} unknown; {} in files",
        n(sm.files),
        n(sm.directories),
        n(sm.intact_files),
        n(sm.damaged_files),
        n(sm.unknown_files),
        human_bytes(sm.total_bytes)
    );
    if !r.deleted.is_empty() {
        let (g, p, x) = r.deleted.iter().filter(|e| e.kind == EntryKind::File).fold(
            (0, 0, 0),
            |(g, p, x), e| match e.recovery {
                Some(Recovery::Good) => (g + 1, p, x),
                Some(Recovery::Partial) => (g, p + 1, x),
                _ => (g, p, x + 1),
            },
        );
        let _ = writeln!(
            s,
            "  deleted files: {} good, {} partial, {} poor",
            n(g),
            n(p),
            n(x)
        );
    }
    for i in r.issues.iter().take(SHOW_ISSUES) {
        let _ = writeln!(s, "  {}: {}", sev(i.severity), i.message);
    }
    if r.issues.len() > SHOW_ISSUES {
        let _ = writeln!(s, "  ... {} more issue(s)", r.issues.len() - SHOW_ISSUES);
    }
    s
}

fn render_extract(results: &[VolumeExtract], cancelled: bool) -> String {
    let mut s = String::new();
    for r in results {
        let x = &r.result;
        let damaged = x.report.written.iter().filter(|w| w.damaged).count();
        let _ = writeln!(
            s,
            "{}: {} file(s) written ({}), {} damaged with zero-filled holes, {} deleted file(s) \
             recovered; {} skipped, {} error(s)",
            r.output,
            n(x.report.written.len() as u64),
            human_bytes(x.report.bytes_written),
            damaged,
            x.deleted_written,
            x.report.skipped.len(),
            x.report.errors.len()
        );
        for e in x.report.errors.iter().take(50) {
            let _ = writeln!(s, "  error: {}: {}", e.path, e.reason);
        }
        let damaged_skips = x
            .report
            .skipped
            .iter()
            .filter(|k| k.reason.starts_with("damaged"))
            .count();
        if damaged_skips > 0 {
            let _ = writeln!(
                s,
                "  {damaged_skips} damaged file(s) skipped (add --include-damaged to copy them \
                 with zero-filled holes)"
            );
        }
        if x.deleted_poor > 0 {
            let _ = writeln!(
                s,
                "  {} deleted file(s) skipped: their space has been reused",
                x.deleted_poor
            );
        }
    }
    if cancelled {
        s.push_str("Cancelled before the end.\n");
    }
    s
}

#[cfg(test)]
mod tests;
