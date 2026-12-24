// SPDX-License-Identifier: GPL-3.0-or-later
//! Image jobs: open an image (layout, file list with status, sector map),
//! extract files, convert, verify, and create images from folders.
//!
//! Provenance: original code over the CLI library (`inspect`, `disc files`,
//! `disc extract`, `convert`, `master`).

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use serde_json::{json, Value};

use crate::sectormap::SectorMap;
use crate::{Result, Update};

fn s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// The kind of image, from its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// 2048-byte sectors (ISO 9660 / UDF): files can be listed.
    Iso,
    Cue,
    Ccd,
    /// A bare raw BIN.
    Bin,
    /// Other disc and container formats (CHD, MDS/MDF, NRG, CDI, DMG, VHD,
    /// VHDX, ISZ): read through `inspect` and `disc files` directly.
    Container,
    Other,
}

pub fn kind(p: &Path) -> Kind {
    match p
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("iso" | "udf") => Kind::Iso,
        Some("cue") => Kind::Cue,
        Some("ccd") => Kind::Ccd,
        Some("bin") => Kind::Bin,
        Some("chd" | "mds" | "mdf" | "nrg" | "cdi" | "dmg" | "vhd" | "vhdx" | "isz") => {
            Kind::Container
        }
        Some("img") => {
            // A CloneCD image has its .ccd next to it; else a plain image of
            // 2048-byte sectors (a rescued disk or disc).
            if p.with_extension("ccd").exists() {
                Kind::Ccd
            } else {
                Kind::Iso
            }
        }
        _ => Kind::Other,
    }
}

/// The ddrescue mapfile that belongs to an image, if one is next to it:
/// `NAME.map`, `NAME.EXT.map`, and for a cue sheet the BIN's map.
pub fn find_map(image: &Path) -> Option<PathBuf> {
    let mut c = vec![
        image.with_extension("map"),
        PathBuf::from(format!("{}.map", image.display())),
    ];
    if kind(image) == Kind::Cue {
        c.push(image.with_extension("bin.map"));
    }
    c.into_iter().find(|p| p.is_file())
}

/// An opened image.
#[derive(Debug, Clone)]
pub struct Opened {
    pub path: PathBuf,
    pub kind: Kind,
    /// `inspect` output for people (layout, tracks, notes).
    pub layout: String,
    pub map: Option<PathBuf>,
    /// `disc files --json` output, for 2048-byte images.
    pub files: Option<Value>,
    /// Why there is no file list.
    pub files_note: Option<String>,
    pub sector_map: Option<SectorMap>,
    /// `--session-start` of the last session, from the layout.
    pub session_start: Option<i64>,
}

/// Open an image: layout, mapfile, file list and map. Runs on a worker.
pub fn open(path: &Path) -> Result<Opened> {
    if !path.is_file() {
        return Err(crate::human::error(&format!(
            "{}: No such file or directory",
            path.display()
        )));
    }
    let k = kind(path);
    let map = find_map(path);
    let layout = match k {
        Kind::Cue | Kind::Ccd | Kind::Bin | Kind::Iso | Kind::Container => {
            let d = drivesalvage::api::run(&["inspect".into(), s(path)]);
            if d.out.is_empty() {
                d.err
            } else {
                d.out
            }
        }
        Kind::Other => "Unknown image type; trying it as an image of 2048-byte sectors.".into(),
    };
    let (files, files_note) = match k {
        Kind::Iso | Kind::Container | Kind::Other => {
            let mut a = vec!["disc".into(), "files".into(), s(path)];
            if let Some(m) = &map {
                a.extend(["--map".into(), s(m)]);
            }
            a.push("--json".into());
            let d = drivesalvage::api::run(&a);
            match serde_json::from_str::<Value>(&d.out) {
                Ok(v) => {
                    let note = v["report"]["listing"]
                        .is_null()
                        .then(|| "No readable file system found in this image.".to_owned());
                    (Some(v), note)
                }
                Err(_) => (None, Some(crate::human::error(&d.err))),
            }
        }
        _ => (
            None,
            Some(
                "Files are listed from a 2048-byte view. Convert this image to ISO \
                 (Convert, target ISO) and open the ISO to list and extract files."
                    .into(),
            ),
        ),
    };
    let sector = if matches!(k, Kind::Cue | Kind::Bin) {
        2352
    } else {
        2048
    };
    let sector_map = map
        .as_deref()
        .and_then(|m| crate::rescue::load_map(m, sector));
    Ok(Opened {
        path: path.to_owned(),
        kind: k,
        layout,
        map,
        files,
        files_note,
        sector_map,
        session_start: None,
    })
}

/// What an extraction wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extracted {
    pub files: u64,
    pub damaged: u64,
    pub bytes: u64,
    pub errors: Vec<String>,
    pub dest: PathBuf,
}

impl Extracted {
    pub fn verdict(&self) -> String {
        let mut v = format!(
            "Extracted {} files ({})",
            self.files,
            crate::human::bytes(self.bytes)
        );
        if self.damaged > 0 {
            v.push_str(&format!(
                "; {} damaged files saved with zero-filled holes (each with a .damage.json)",
                self.damaged
            ));
        }
        if !self.errors.is_empty() {
            v.push_str(&format!("; {} errors", self.errors.len()));
        }
        v
    }
}

/// How `disc files|extract` reads an image: the session whose descriptors
/// it uses, and whether it is raw (2352-byte sectors from an LBA).
#[derive(Debug, Clone, Copy, Default)]
pub struct View {
    pub session_start: Option<i64>,
    pub raw_first_lba: Option<i64>,
}

/// `disc extract` as a job. `dest` must not exist or be an empty folder.
pub fn extract(
    image: &Path,
    map: Option<&Path>,
    view: View,
    dest: &Path,
    include_damaged: bool,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<Extracted> {
    let folder = crate::jobs::state_job_folder("image-extract")?;
    let label = image
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    crate::jobs::run(
        "image-extract",
        &label,
        &folder,
        json!({"image": image, "map": map, "dest": dest, "include_damaged": include_damaged}),
        stop,
        update,
        |c| {
            let mut a = vec![
                "disc".into(),
                "extract".into(),
                s(image),
                "-o".into(),
                s(dest),
            ];
            if let Some(m) = map {
                a.extend(["--map".into(), s(m)]);
            }
            if let Some(l) = view.session_start {
                a.extend(["--session-start".into(), l.to_string()]);
            }
            if let Some(l) = view.raw_first_lba {
                a.extend(["--raw".into(), "--first-lba".into(), l.to_string()]);
            }
            if include_damaged {
                a.push("--include-damaged".into());
            }
            let (code, v) = c.cli("Extract files", &a)?;
            let x = &v["extract"];
            let written = x["written"].as_array().cloned().unwrap_or_default();
            let errors: Vec<String> = x["errors"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|e| {
                    format!(
                        "{}: {}",
                        e["path"].as_str().unwrap_or("?"),
                        e["reason"].as_str().unwrap_or("failed")
                    )
                })
                .collect();
            if code != 0 && written.is_empty() && errors.is_empty() {
                return Err(crate::human::error(
                    v["error"].as_str().unwrap_or("extract failed"),
                ));
            }
            Ok(Extracted {
                files: written.len() as u64,
                damaged: written.iter().filter(|w| w["damaged"] == true).count() as u64,
                bytes: x["bytes_written"].as_u64().unwrap_or(0),
                errors,
                dest: dest.to_owned(),
            })
        },
        Extracted::verdict,
    )
}

/// A finished command job: its verdict and the command's human output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub ok: bool,
    pub verdict: String,
    pub text: String,
}

/// `convert IN OUT [--to T] [--repair]` as a job.
pub fn convert(
    input: &Path,
    output: &Path,
    repair: bool,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<Report> {
    let folder = crate::jobs::state_job_folder("image-convert")?;
    let label = input
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    crate::jobs::run(
        "image-convert",
        &label,
        &folder,
        json!({"input": input, "output": output, "repair": repair}),
        stop,
        update,
        |c| {
            let mut a = vec!["convert".into(), s(input), s(output)];
            if repair {
                a.push("--repair".into());
            }
            let (code, v) = c.cli("Convert", &a)?;
            if v.get("result").is_none() {
                return Err(crate::human::error(&v.to_string()));
            }
            Ok(Report {
                ok: code == 0,
                verdict: if code == 0 {
                    format!("Converted to {}", output.display())
                } else {
                    format!(
                        "Converted to {}, but it holds damaged or missing sectors",
                        output.display()
                    )
                },
                text: render_convert(&v),
            })
        },
        |r: &Report| r.verdict.clone(),
    )
}

fn render_convert(v: &Value) -> String {
    let r = &v["result"];
    let mut out = Vec::new();
    for k in ["outputs", "losses", "damaged", "repaired", "notes"] {
        if let Some(a) = r[k].as_array() {
            if !a.is_empty() {
                out.push(format!("{k}:"));
                for x in a.iter().take(50) {
                    out.push(format!(
                        "  {}",
                        x.as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| x.to_string())
                    ));
                }
            }
        }
    }
    if out.is_empty() {
        serde_json::to_string_pretty(r).unwrap_or_default()
    } else {
        out.join("\n")
    }
}

/// `inspect --verify` as a job (every sector checked).
pub fn verify(image: &Path, stop: &AtomicBool, update: &mut dyn FnMut(Update)) -> Result<Report> {
    let folder = crate::jobs::state_job_folder("image-verify")?;
    let label = image
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    crate::jobs::run(
        "image-verify",
        &label,
        &folder,
        json!({"image": image}),
        stop,
        update,
        |c| {
            let a = vec!["inspect".into(), s(image), "--verify".into()];
            let t = c.step("Verify every sector", &a)?;
            let d = drivesalvage::api::run(&a);
            c.end(
                "Verify every sector",
                t,
                &json!({"code": d.code, "output": d.out}),
            )?;
            if d.code == 2 || (d.code != 0 && d.out.is_empty()) {
                return Err(crate::human::error(&d.err));
            }
            Ok(Report {
                ok: d.code == 0,
                verdict: if d.code == 0 {
                    "Every sector checks out".to_owned()
                } else {
                    "Damaged or missing sectors found; see the report".to_owned()
                },
                text: [d.out, d.err]
                    .into_iter()
                    .filter(|t| !t.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n"),
            })
        },
        |r: &Report| r.verdict.clone(),
    )
}

/// A progress callback for the image tools: fraction updates, and `false`
/// (stop) once the user cancels.
fn tool_progress<'a, F: FnMut(Update) + ?Sized>(
    title: &'a str,
    stop: &'a AtomicBool,
    update: &'a mut F,
) -> impl FnMut(u64, u64) -> bool + 'a {
    let mut last = 0u64;
    move |done, total| {
        let pct = (done * 1000).checked_div(total).unwrap_or(0);
        if pct != last || done == total {
            last = pct;
            update(Update::Fraction(
                (total > 0).then_some(done as f64 / total as f64),
                title.to_owned(),
            ));
        }
        !stop.load(std::sync::atomic::Ordering::Relaxed)
    }
}

fn tool_error(e: String) -> String {
    if e == "cancelled" {
        "Cancelled".into()
    } else {
        crate::human::error(&e)
    }
}

/// The per-track hash table of a `hash` report.
pub fn render_hashes(r: &Value) -> String {
    let mut out = vec![format!(
        "{} — {}",
        r["image"].as_str().unwrap_or_default(),
        r["game"].as_str().unwrap_or_default()
    )];
    for t in r["tracks"].as_array().into_iter().flatten() {
        let d = &t["digests"];
        out.push(format!(
            "Track {:>2}  {}  {} sectors, {} bytes",
            t["number"],
            t["rom_name"].as_str().unwrap_or_default(),
            t["sectors"],
            d["size"]
        ));
        out.push(format!(
            "    CRC32 {}  MD5 {}\n    SHA-1 {}",
            d["crc32"].as_str().unwrap_or("-"),
            d["md5"].as_str().unwrap_or("-"),
            d["sha1"].as_str().unwrap_or("-")
        ));
        if t["missing"].as_u64().unwrap_or(0) > 0 {
            out.push(format!(
                "    {} sectors missing from the image",
                t["missing"]
            ));
        }
    }
    if let Some(c) = r["cue"].as_object() {
        out.push(format!(
            "Cue sheet {}: CRC32 {}  SHA-1 {}",
            c.get("rom_name")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            c["digests"]["crc32"].as_str().unwrap_or("-"),
            c["digests"]["sha1"].as_str().unwrap_or("-")
        ));
    }
    for n in r["notes"].as_array().into_iter().flatten() {
        out.push(format!("Note: {}", n.as_str().unwrap_or_default()));
    }
    out.join("\n")
}

fn label_of(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `hash IMAGE` as a job: CRC32, MD5 and SHA-1 of every track, the way
/// redump.org records them (docs/VERIFY.md).
pub fn hashes(image: &Path, stop: &AtomicBool, update: &mut dyn FnMut(Update)) -> Result<Report> {
    let folder = crate::jobs::state_job_folder("image-hash")?;
    crate::jobs::run(
        "image-hash",
        &label_of(image),
        &folder,
        json!({"image": image}),
        stop,
        update,
        |c| {
            let t = c.step("Hash every track", &["hash".into(), s(image)])?;
            let r = drivesalvage::imagetools::hash(
                image,
                None,
                &mut tool_progress("Hashing", c.stop, c.update),
            )
            .map_err(tool_error)?;
            let v = serde_json::to_value(&r).unwrap_or_default();
            c.end("Hash every track", t, &v)?;
            let n = v["tracks"].as_array().map_or(0, Vec::len);
            let complete = v["complete"] != false;
            Ok(Report {
                ok: complete,
                verdict: if complete {
                    format!("{n} track{} hashed", if n == 1 { "" } else { "s" })
                } else {
                    "Hashed, but sectors are missing: these are not the hashes of a complete dump"
                        .into()
                },
                text: render_hashes(&v),
            })
        },
        |r: &Report| r.verdict.clone(),
    )
}

/// The verdict and text of a `verify --dat` report.
pub fn render_dat_check(v: &Value) -> (bool, String, String) {
    let tracks = v["tracks"].as_array().cloned().unwrap_or_default();
    let matched = tracks.iter().filter(|t| t["status"] == "match").count();
    let ok = v["verified"] == true;
    let game = v["game"].as_str();
    let verdict = match (ok, game) {
        (true, Some(g)) => format!("Verified: every track matches “{g}”"),
        (false, Some(g)) => format!("{matched} of {} tracks match “{g}”", tracks.len()),
        (_, None) => "No track matches any game of the DAT".into(),
    };
    let mut out = vec![format!(
        "DAT {} ({} games)",
        v["dat"].as_str().unwrap_or_default(),
        v["games"]
    )];
    for t in &tracks {
        let d = &t["digests"];
        let what = match t["status"].as_str() {
            Some("match") => format!("match: {}", t["matches"][0][1].as_str().unwrap_or_default()),
            Some("match_elsewhere") | Some("match-elsewhere") => format!(
                "matches another game: {}",
                t["matches"][0][0].as_str().unwrap_or_default()
            ),
            _ => {
                let e = &t["expected"];
                if e.is_object() {
                    format!(
                        "NO MATCH (expected {}: {} bytes, CRC32 {})",
                        e["name"].as_str().unwrap_or("?"),
                        e["size"],
                        e["crc"].as_str().unwrap_or("?")
                    )
                } else {
                    "NO MATCH".into()
                }
            }
        };
        out.push(format!(
            "Track {:>2}  CRC32 {}  {what}",
            t["number"],
            d["crc32"].as_str().unwrap_or("-")
        ));
    }
    if let Some(c) = v["cue_matches"].as_bool() {
        out.push(format!(
            "Cue sheet: {} (cue text differs between tools; not part of the verdict)",
            if c { "matches" } else { "differs" }
        ));
    }
    for n in v["notes"].as_array().into_iter().flatten() {
        out.push(format!("Note: {}", n.as_str().unwrap_or_default()));
    }
    (ok, verdict, out.join("\n"))
}

/// `verify IMAGE --dat DAT` as a job: the image's tracks against a
/// redump-style DAT file. Nothing is sent over the network.
pub fn verify_dat(
    image: &Path,
    dat: &Path,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<Report> {
    let folder = crate::jobs::state_job_folder("image-verify-dat")?;
    crate::jobs::run(
        "image-verify-dat",
        &label_of(image),
        &folder,
        json!({"image": image, "dat": dat}),
        stop,
        update,
        |c| {
            let a = vec!["verify".into(), s(image), "--dat".into(), s(dat)];
            let t = c.step("Check against the DAT", &a)?;
            let r = drivesalvage::imagetools::verify(
                image,
                dat,
                None,
                &mut tool_progress("Hashing", c.stop, c.update),
            )
            .map_err(tool_error)?;
            let v = serde_json::to_value(&r).unwrap_or_default();
            c.end("Check against the DAT", t, &v)?;
            let (ok, verdict, text) = render_dat_check(&v);
            Ok(Report { ok, verdict, text })
        },
        |r: &Report| r.verdict.clone(),
    )
}

/// `redumper import DUMP -o OUT.cue` as a job: a redumper dump (.scram and
/// its .toc/.subcode) to BIN/CUE.
pub fn redumper_import(
    dump: &Path,
    out: &Path,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<Report> {
    let folder = crate::jobs::state_job_folder("redumper-import")?;
    crate::jobs::run(
        "redumper-import",
        &label_of(dump),
        &folder,
        json!({"dump": dump, "output": out}),
        stop,
        update,
        |c| {
            let a = vec![
                "redumper".into(),
                "import".into(),
                s(dump),
                "-o".into(),
                s(out),
            ];
            let t = c.step("Import", &a)?;
            let r = drivesalvage::imagetools::redumper_import(
                dump,
                out,
                None,
                false,
                &mut tool_progress("Descrambling", c.stop, c.update),
            )
            .map_err(tool_error)?;
            let v = serde_json::to_value(&r).unwrap_or_default();
            c.end("Import", t, &v)?;
            let bad =
                v["not_descrambled"].as_u64().unwrap_or(0) + v["not_in_dump"].as_u64().unwrap_or(0);
            let mut text = vec![
                format!(
                    "Write offset {} samples ({})",
                    v["write_offset"],
                    v["offset_source"].as_str().unwrap_or_default()
                ),
                format!("{} sectors, {} descrambled", v["sectors"], v["descrambled"]),
            ];
            text.extend(
                v["outputs"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(|o| format!("Wrote {o}")),
            );
            text.extend(
                v["notes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(|n| format!("Note: {n}")),
            );
            Ok(Report {
                ok: bad == 0,
                verdict: if bad == 0 {
                    format!("Imported to {}", out.display())
                } else {
                    format!(
                        "Imported to {}, but {bad} sectors could not be descrambled or were not in the dump",
                        out.display()
                    )
                },
                text: text.join("\n"),
            })
        },
        |r: &Report| r.verdict.clone(),
    )
}

/// Output types `convert` writes, by extension: (extension, title).
pub const CONVERT_TARGETS: [(&str, &str); 6] = [
    ("cue", "BIN/CUE"),
    ("iso", "ISO (2048-byte sectors)"),
    ("ccd", "CloneCD (CCD/IMG/SUB)"),
    ("chd", "MAME CHD"),
    ("mds", "Alcohol 120% (MDS/MDF)"),
    ("nrg", "Nero (NRG)"),
];

/// What to master.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MasterOptions {
    pub folder: PathBuf,
    pub output: PathBuf,
    pub volid: String,
    pub joliet: bool,
    pub rock_ridge: bool,
    /// `--udf 1.02|2.01|2.50|2.60`, or none.
    pub udf: Option<String>,
    /// UDF together with ISO 9660 (`--bridge`).
    pub bridge: bool,
    pub iso_level: u8,
    pub boot_bios: Option<PathBuf>,
    pub boot_efi: Option<PathBuf>,
    /// `--hybrid mbr|gpt`.
    pub hybrid: Option<String>,
    pub cue: bool,
    /// `--date RFC3339`: every timestamp in the image, for reproducible output.
    pub date: Option<String>,
}

impl MasterOptions {
    pub fn new(folder: &Path, output: &Path) -> Self {
        MasterOptions {
            folder: folder.to_owned(),
            output: output.to_owned(),
            volid: String::new(),
            joliet: true,
            rock_ridge: true,
            udf: None,
            bridge: false,
            iso_level: 3,
            boot_bios: None,
            boot_efi: None,
            hybrid: None,
            cue: false,
            date: None,
        }
    }

    /// The `master` arguments (`dry_run`: layout only, nothing written).
    pub fn args(&self, dry_run: bool) -> Vec<String> {
        let mut a = vec!["master".into(), s(&self.folder)];
        if dry_run {
            a.push("--dry-run".into());
        } else {
            a.extend(["-o".into(), s(&self.output)]);
        }
        a.extend(["--iso-level".into(), self.iso_level.clamp(1, 3).to_string()]);
        if self.joliet {
            a.push("--joliet".into());
        }
        if self.rock_ridge {
            a.push("--rock-ridge".into());
        }
        if let Some(u) = &self.udf {
            a.extend(["--udf".into(), u.clone()]);
            if self.bridge {
                a.push("--bridge".into());
            }
        }
        if !self.volid.trim().is_empty() {
            a.extend(["--volid".into(), self.volid.trim().to_owned()]);
        }
        if let Some(b) = &self.boot_bios {
            a.extend(["--boot-bios".into(), s(b)]);
        }
        if let Some(b) = &self.boot_efi {
            a.extend(["--boot-efi".into(), s(b)]);
        }
        if let Some(h) = &self.hybrid {
            a.extend(["--hybrid".into(), h.clone()]);
        }
        if self.cue {
            a.push("--cue".into());
        }
        if let Some(d) = self.date.as_deref().filter(|d| !d.trim().is_empty()) {
            a.extend(["--date".into(), d.trim().to_owned()]);
        }
        a
    }
}

/// The layout `master --dry-run` would write (human text, or the error).
pub fn master_preview(o: &MasterOptions) -> std::result::Result<String, String> {
    let d = drivesalvage::api::run(&o.args(true));
    if d.code == 0 {
        Ok(d.out)
    } else {
        Err(crate::human::error(&d.err))
    }
}

/// `master` as a job.
pub fn master(
    o: &MasterOptions,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<Report> {
    let folder = crate::jobs::state_job_folder("create-image")?;
    let label = o
        .output
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    crate::jobs::run(
        "create-image",
        &label,
        &folder,
        json!({"folder": o.folder, "output": o.output, "options": o.args(false)}),
        stop,
        update,
        |c| {
            let t = c.step("Write image", &o.args(false))?;
            let d = drivesalvage::api::run(&o.args(false));
            c.end(
                "Write image",
                t,
                &json!({"code": d.code, "output": d.out, "error": d.err}),
            )?;
            if d.code != 0 {
                return Err(crate::human::error(&d.err));
            }
            Ok(Report {
                ok: true,
                verdict: format!("Created {}", o.output.display()),
                text: d.out,
            })
        },
        |r: &Report| r.verdict.clone(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::AtomicBool;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ds-ui-img-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn hashes_and_a_dat_check() {
        let d = tmp("hash");
        let iso = d.join("game.iso");
        let data: Vec<u8> = (0..2048u32 * 40).map(|i| (i % 251) as u8).collect();
        fs::write(&iso, &data).unwrap();
        let stop = AtomicBool::new(false);
        let mut fractions = 0;
        let h = hashes(&iso, &stop, &mut |u| {
            if matches!(u, Update::Fraction(Some(_), _)) {
                fractions += 1;
            }
        })
        .unwrap();
        assert!(h.ok, "{}", h.verdict);
        assert_eq!(h.verdict, "1 track hashed");
        assert!(
            h.text.contains("SHA-1") && h.text.contains("CRC32"),
            "{}",
            h.text
        );
        assert!(fractions > 0);
        // A DAT made from this image verifies it; a changed copy does not.
        let dat = d.join("game.dat");
        let r = drivesalvage::api::run(&["hash".into(), s(&iso), "--dat-out".into(), s(&dat)]);
        assert_eq!(r.code, 0, "{}", r.err);
        let v = verify_dat(&iso, &dat, &stop, &mut |_| {}).unwrap();
        assert!(v.ok, "{}\n{}", v.verdict, v.text);
        assert!(v.verdict.starts_with("Verified"), "{}", v.verdict);
        let other = d.join("other.iso");
        let mut changed = data.clone();
        changed[5000] ^= 1;
        fs::write(&other, changed).unwrap();
        let v = verify_dat(&other, &dat, &stop, &mut |_| {}).unwrap();
        assert!(!v.ok);
        assert_eq!(v.verdict, "No track matches any game of the DAT");
        assert!(v.text.contains("NO MATCH"), "{}", v.text);
        // Cancelled at once; a missing dump is an error, not a panic.
        let e = hashes(&iso, &AtomicBool::new(true), &mut |_| {}).unwrap_err();
        assert!(e.contains("Cancel"), "{e}");
        assert!(
            redumper_import(&d.join("none.scram"), &d.join("x.cue"), &stop, &mut |_| {}).is_err()
        );
        assert_eq!(kind(Path::new("a.CHD")), Kind::Container);
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn kinds_and_maps() {
        let d = tmp("kinds");
        assert_eq!(kind(Path::new("a.ISO")), Kind::Iso);
        assert_eq!(kind(Path::new("a.cue")), Kind::Cue);
        assert_eq!(kind(&d.join("x.img")), Kind::Iso);
        fs::write(d.join("x.ccd"), "").unwrap();
        assert_eq!(kind(&d.join("x.img")), Kind::Ccd);
        fs::write(d.join("a.cue"), "").unwrap();
        fs::write(d.join("a.bin.map"), "").unwrap();
        assert_eq!(find_map(&d.join("a.cue")), Some(d.join("a.bin.map")));
        fs::write(d.join("b-data.iso"), "").unwrap();
        fs::write(d.join("b-data.map"), "").unwrap();
        assert_eq!(find_map(&d.join("b-data.iso")), Some(d.join("b-data.map")));
        fs::remove_dir_all(d).unwrap();
    }

    /// Master a folder, damage the image's map, open it, extract with and
    /// without damaged files, convert and verify: every image job end to end.
    #[test]
    fn create_open_extract_convert_verify() {
        let d = tmp("e2e");
        let src = d.join("src");
        fs::create_dir_all(src.join("photos")).unwrap();
        fs::write(src.join("photos/a.jpg"), vec![7u8; 10_000]).unwrap();
        fs::write(src.join("b.txt"), vec![1u8; 70_000]).unwrap();
        let iso = d.join("disc.iso");
        let mut o = MasterOptions::new(&src, &iso);
        o.volid = "TEST".into();
        o.date = Some("2024-01-01T00:00:00Z".into());
        let preview = master_preview(&o).unwrap();
        assert!(!preview.is_empty());
        let stop = AtomicBool::new(false);
        let r = master(&o, &stop, &mut |_| {}).unwrap();
        assert!(r.ok);
        // Creating again refuses: never overwrite.
        assert!(master(&o, &stop, &mut |_| {}).is_err());
        // A mapfile with one bad 2048-byte sector in b.txt: find its extent.
        let opened = open(&iso).unwrap();
        let files = opened.files.clone().unwrap();
        let rows = crate::damage::rows(&files, &[]);
        assert_eq!(rows.len(), 2);
        assert!(rows
            .iter()
            .all(|r| r.state == crate::damage::FileState::Intact));
        let b = rows.iter().find(|r| r.path.ends_with("b.txt")).unwrap();
        let off = b.disc_offset.unwrap();
        let size = fs::metadata(&iso).unwrap().len();
        let bad = off + 4096;
        fs::write(
            d.join("disc.map"),
            format!(
                "0 +\n0x0 {bad:#x} +\n{bad:#x} 0x800 -\n{:#x} {:#x} +\n",
                bad + 2048,
                size - bad - 2048
            ),
        )
        .unwrap();
        let opened = open(&iso).unwrap();
        assert_eq!(opened.map.as_deref(), Some(d.join("disc.map").as_path()));
        let m = opened.sector_map.as_ref().unwrap();
        assert_eq!(m.count(crate::sectormap::Cell::Bad), 1);
        let rows = crate::damage::rows(opened.files.as_ref().unwrap(), &[]);
        let c = crate::damage::counts(&rows);
        assert_eq!((c.intact, c.damaged), (1, 1));
        let x = extract(
            &iso,
            opened.map.as_deref(),
            View::default(),
            &d.join("out1"),
            false,
            &stop,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!((x.files, x.damaged), (1, 0));
        let x = extract(
            &iso,
            opened.map.as_deref(),
            View::default(),
            &d.join("out2"),
            true,
            &stop,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!((x.files, x.damaged), (2, 1));
        let holed = fs::read(d.join("out2/b.txt")).unwrap();
        assert_eq!(holed.len(), 70_000);
        assert!(holed[4096..6144].iter().all(|b| *b == 0));
        assert!(d.join("out2/b.txt.damage.json").exists());
        // Convert to BIN/CUE and verify it.
        let cue = d.join("disc.cue");
        let r = convert(&iso, &cue, false, &stop, &mut |_| {}).unwrap();
        assert!(r.ok, "{}", r.text);
        let v = verify(&cue, &stop, &mut |_| {}).unwrap();
        assert!(v.ok, "{}", v.text);
        let opened = open(&cue).unwrap();
        assert!(opened.files.is_none() && opened.files_note.is_some());
        assert!(!opened.layout.is_empty());
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn hostile_images_do_not_panic() {
        let d = tmp("hostile");
        let mut x = 99u64;
        for (i, len) in [0usize, 1, 2047, 2048, 40_000, 400_000]
            .into_iter()
            .enumerate()
        {
            let mut b = vec![0u8; len];
            for v in b.iter_mut() {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                *v = (x >> 56) as u8;
            }
            // A plausible ISO 9660 descriptor at sector 16 for the larger ones.
            if len > 40_000 {
                b[32768..32774].copy_from_slice(b"\x01CD001");
            }
            for ext in ["iso", "cue", "bin", "img"] {
                let p = d.join(format!("h{i}.{ext}"));
                fs::write(&p, &b).unwrap();
                let _ = open(&p);
            }
        }
        assert!(open(&d.join("missing.iso")).is_err());
        fs::remove_dir_all(d).unwrap();
    }
}
