// SPDX-License-Identifier: GPL-3.0-or-later
//! `ecc create|augment|verify|repair|info`: Reed-Solomon error-correction data
//! for images (`drivesalvage-ecc`), and `dsr repair --ecc` / `ecc repair
//! --project` for recovery projects.
//!
//! # Safety
//!
//! These commands open no device: images, ECC files and mapfiles must be
//! regular files and are opened read-only. Outputs are written to a temporary
//! file and moved into place at the end; an existing output is replaced only
//! with `--force`. `repair --in-place` writes repaired blocks into the image the
//! operator names, and nothing else. Ctrl-C stops and removes partial outputs.
//!
//! Provenance: original code over `drivesalvage-ecc` and `drivesalvage-dsr`.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use drivesalvage_dsr::{Derived, Project};
use drivesalvage_ecc::{
    augment, create_sidecar, dvd, mark_repaired, medium_capacity, parse_redundancy, repair, verify,
    AugmentOptions, Control, CreateOptions, CreateReport, EccSource, Error, ImageSpec, Progress,
    RepairOutput, RepairReport, VerifyReport, MEDIA,
};
use drivesalvage_image::Mapfile;
use serde::Serialize;
use serde_json::{json, Value};

use crate::args::ProgressMode;
use crate::files::{check_new_output, regular_input};
use crate::render::line;
use crate::{to_json, Done, TOOL, VERSION};

/// A parsed `ecc` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EccCmd {
    Create {
        image: PathBuf,
        out: Option<PathBuf>,
        roots: u16,
        block_size: Option<u32>,
    },
    Augment {
        image: PathBuf,
        out: PathBuf,
        capacity: u64,
        roots: Option<u16>,
    },
    Verify {
        image: PathBuf,
        ecc: Option<PathBuf>,
        map: Option<PathBuf>,
        scan: bool,
    },
    Repair {
        image: PathBuf,
        ecc: Option<PathBuf>,
        map: Option<PathBuf>,
        out: Option<PathBuf>,
        in_place: bool,
        map_out: Option<PathBuf>,
        scan: bool,
    },
    RepairProject {
        dir: PathBuf,
        ecc: Option<PathBuf>,
        scan: bool,
        /// Raw CD projects: the data track holding the ECC data (default:
        /// the one where it is found).
        track: Option<u8>,
    },
    Info {
        file: PathBuf,
        scan: bool,
    },
    /// `create|augment --method rs02`: a dvdisaster RS02 augmented image.
    CreateRs02 {
        image: PathBuf,
        out: PathBuf,
        roots: Option<u16>,
        capacity: Option<u64>,
    },
}

/// Options shared by every `ecc` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Common {
    pub json: bool,
    pub force: bool,
    pub threads: usize,
    pub progress: ProgressMode,
}

fn num<T: std::str::FromStr>(flag: &str, v: &str) -> Result<T, String> {
    v.parse()
        .map_err(|_| format!("{flag}: '{v}' is not a valid number"))
}

/// Parse the words after `ecc` (or `dsr repair`, with `project_cmd`).
/// `Ok(None)` means help.
pub fn parse(args: &[String]) -> Result<Option<(EccCmd, Common)>, String> {
    let mut it = args.iter().map(String::as_str);
    let sub = match it.next() {
        Some(s @ ("create" | "augment" | "verify" | "repair" | "info")) => s,
        Some("-h" | "--help") | None => return Ok(None),
        Some(s) => {
            return Err(format!(
                "ecc: unknown subcommand '{s}' (expected create, augment, verify, repair or info)"
            ))
        }
    };
    parse_sub(sub, &mut it, false)
}

/// Parse `dsr repair <DIR.dsr> [--ecc FILE] ...`.
pub fn parse_dsr_repair(args: &[String]) -> Result<Option<(EccCmd, Common)>, String> {
    let mut it = args.iter().map(String::as_str);
    parse_sub("repair", &mut it, true)
}

fn parse_sub<'a>(
    sub: &str,
    it: &mut impl Iterator<Item = &'a str>,
    dsr: bool,
) -> Result<Option<(EccCmd, Common)>, String> {
    let cmd = if dsr {
        "dsr repair".to_string()
    } else {
        format!("ecc {sub}")
    };
    let mut c = Common {
        json: false,
        force: false,
        threads: 0,
        progress: ProgressMode::Text,
    };
    let mut pos: Vec<&str> = Vec::new();
    let (mut out, mut ecc, mut map, mut map_out, mut project) = (None, None, None, None, None);
    let (mut roots, mut block_size, mut capacity) = (None, None, None);
    let (mut in_place, mut scan, mut only_pos) = (false, false, false);
    let mut rs02 = false;
    let mut track: Option<u8> = None;
    while let Some(w) = it.next() {
        if only_pos || !w.starts_with('-') || w == "-" {
            pos.push(w);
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
        match (sub, flag) {
            (_, "--") => only_pos = true,
            (_, "-h" | "--help") => return Ok(None),
            (_, "--json") => c.json = switch("--json")?,
            (_, "--force") => c.force = switch("--force")?,
            (_, "--threads") => {
                c.threads = num("--threads", &value("--threads")?)?;
                if !(1..=256).contains(&c.threads) {
                    return Err("--threads must be 1 to 256".into());
                }
            }
            (_, "--progress") => {
                c.progress = match value("--progress")?.as_str() {
                    "text" => ProgressMode::Text,
                    "jsonl" => ProgressMode::Jsonl,
                    "none" => ProgressMode::None,
                    o => return Err(format!("unknown --progress '{o}' (text, jsonl or none)")),
                }
            }
            ("create" | "augment" | "repair", "-o" | "--output") => {
                out = Some(PathBuf::from(value("-o")?))
            }
            ("create", "--redundancy" | "-r") => {
                roots = Some(parse_redundancy(&value("--redundancy")?)?)
            }
            ("augment", "--roots") => {
                let r: u16 = num("--roots", &value("--roots")?)?;
                if !(8..=170).contains(&r) {
                    return Err("--roots must be 8 to 170".into());
                }
                roots = Some(r);
            }
            ("create", "--block-size") => {
                block_size = Some(num::<u32>("--block-size", &value("--block-size")?)?)
            }
            ("augment", "--medium") => {
                let m = value("--medium")?;
                capacity = Some(medium_capacity(&m).ok_or_else(|| {
                    let names: Vec<&str> = MEDIA.iter().map(|x| x.0).collect();
                    format!("unknown --medium '{m}' (expected {})", names.join(", "))
                })?);
            }
            ("augment", "--capacity") => {
                capacity = Some(num::<u64>("--capacity", &value("--capacity")?)?)
            }
            ("verify" | "repair", "--ecc") => ecc = Some(PathBuf::from(value("--ecc")?)),
            ("verify" | "repair", "--map") => map = Some(PathBuf::from(value("--map")?)),
            ("repair", "--map-out") => map_out = Some(PathBuf::from(value("--map-out")?)),
            ("repair", "--in-place") => in_place = switch("--in-place")?,
            ("repair", "--project") if !dsr => project = Some(PathBuf::from(value("--project")?)),
            ("repair", "--track") => {
                let n: u8 = num("--track", &value("--track")?)?;
                if !(1..=99).contains(&n) {
                    return Err("--track must be 1 to 99".into());
                }
                track = Some(n);
            }
            ("verify" | "repair" | "info", "--scan") => scan = switch("--scan")?,
            ("create" | "augment", "--method") => {
                rs02 = match value("--method")?.to_ascii_lowercase().as_str() {
                    "rs02" => true,
                    "drivesalvage" | "ds" => false,
                    o => return Err(format!("unknown --method '{o}' (drivesalvage or rs02)")),
                }
            }
            (_, f) => return Err(format!("{cmd}: unknown option '{f}'")),
        }
    }
    let one = |what: &str| -> Result<PathBuf, String> {
        match pos.as_slice() {
            [p] => Ok(PathBuf::from(p)),
            [] => Err(format!("{cmd}: missing <{what}>")),
            _ => Err(format!("{cmd}: only one <{what}> may be given")),
        }
    };
    if rs02 {
        if block_size.is_some() {
            return Err(format!(
                "{cmd} --method rs02: --block-size does not apply (2048)"
            ));
        }
        if let Some(r) = roots {
            if !(8..=170).contains(&r) {
                return Err(format!(
                    "{cmd} --method rs02: RS02 takes 8 to 170 roots, not {r}"
                ));
            }
        }
        let image = one("IMAGE")?;
        let out = out.ok_or_else(|| {
            format!("{cmd} --method rs02: missing -o <OUT> (the augmented image)")
        })?;
        let (roots, capacity) = match sub {
            "create" => (
                Some(roots.unwrap_or(drivesalvage_ecc::create::ROOTS_NORMAL)),
                None,
            ),
            _ => (
                roots,
                Some(capacity.ok_or("ecc augment: give --medium NAME or --capacity SECTORS")?),
            ),
        };
        return Ok(Some((
            EccCmd::CreateRs02 {
                image,
                out,
                roots,
                capacity,
            },
            c,
        )));
    }
    let cmd_v = match sub {
        "create" => EccCmd::Create {
            image: one("IMAGE")?,
            out,
            roots: roots.unwrap_or(drivesalvage_ecc::create::ROOTS_NORMAL),
            block_size,
        },
        "augment" => EccCmd::Augment {
            image: one("IMAGE")?,
            out: out.ok_or("ecc augment: missing -o <OUT>")?,
            capacity: capacity.ok_or("ecc augment: give --medium NAME or --capacity SECTORS")?,
            roots,
        },
        "verify" => EccCmd::Verify {
            image: one("IMAGE")?,
            ecc,
            map,
            scan,
        },
        "repair" if dsr || project.is_some() => {
            let dir = match (dsr, project) {
                (true, _) => one("DIR.dsr")?,
                (false, Some(p)) => {
                    if !pos.is_empty() {
                        return Err("ecc repair --project: give no IMAGE".into());
                    }
                    p
                }
                _ => unreachable!(),
            };
            if out.is_some() || in_place || map.is_some() || map_out.is_some() {
                return Err(format!(
                    "{cmd}: a project is repaired in place; -o, --in-place, --map and --map-out \
                     do not apply"
                ));
            }
            EccCmd::RepairProject {
                dir,
                ecc,
                scan,
                track,
            }
        }
        "repair" if track.is_some() => {
            return Err("ecc repair: --track applies to a project (--project DIR.dsr)".into())
        }
        "repair" => {
            if out.is_some() == in_place {
                return Err("ecc repair: give -o <OUT> (a new image) or --in-place".into());
            }
            EccCmd::Repair {
                image: one("IMAGE")?,
                ecc,
                map,
                out,
                in_place,
                map_out,
                scan,
            }
        }
        _ => EccCmd::Info {
            file: one("FILE")?,
            scan,
        },
    };
    Ok(Some((cmd_v, c)))
}

fn usage(msg: impl Into<String>) -> Done {
    Done {
        out: String::new(),
        err: format!("{}\n\n{}", msg.into(), crate::args::HELP),
        code: 2,
    }
}

/// `ecc ...`: parse and run.
pub fn run(args: &[String]) -> Done {
    match parse(args) {
        Ok(None) => Done::ok(crate::args::HELP.to_string()),
        Ok(Some((c, common))) => run_cmd(&c, &common),
        Err(e) => usage(e),
    }
}

/// `dsr repair ...`: parse and run.
pub fn run_dsr_repair(args: &[String]) -> Done {
    match parse_dsr_repair(args) {
        Ok(None) => Done::ok(crate::args::HELP.to_string()),
        Ok(Some((c, common))) => run_cmd(&c, &common),
        Err(e) => usage(e),
    }
}

fn run_cmd(c: &EccCmd, common: &Common) -> Done {
    let stop = match drivesalvage_image::signal::install() {
        Ok(s) => s,
        Err(e) => return Done::fail(format!("cannot install the signal handlers: {e}")),
    };
    let mode = common.progress;
    let last = Mutex::new((Instant::now(), String::new()));
    let printer = move |p: &Progress| match mode {
        ProgressMode::None => {}
        ProgressMode::Jsonl => {
            let mut o = std::io::stdout().lock();
            let _ = writeln!(o, "{}", json!({"type": "progress", "progress": p}));
        }
        ProgressMode::Text => {
            let Ok(mut l) = last.lock() else { return };
            let done = p.done >= p.total;
            if !done && l.0.elapsed().as_millis() < 500 && l.1 == p.phase {
                return;
            }
            *l = (Instant::now(), p.phase.to_string());
            let pct = if p.total == 0 {
                100.0
            } else {
                p.done as f64 * 100.0 / p.total as f64
            };
            eprintln!(
                "{:<9} {:5.1}%  {} / {} {}",
                p.phase, pct, p.done, p.total, p.unit
            );
        }
    };
    let ctl = Control {
        cancel: Some(stop),
        progress: Some(&printer),
        threads: common.threads,
    };
    match execute(c, common, &ctl) {
        Ok(d) => d,
        Err(e) => {
            if let Some(sig) = drivesalvage_image::signal::received() {
                return Done {
                    out: String::new(),
                    err: format!("stopped by signal {sig}; partial outputs were removed"),
                    code: (128 + sig).clamp(0, 255) as u8,
                };
            }
            Done::fail(e)
        }
    }
}

#[derive(Serialize)]
struct Out<'a, T: Serialize> {
    tool: &'static str,
    version: &'static str,
    command: &'a str,
    result: T,
}

fn envelope<T: Serialize>(command: &str, result: T) -> String {
    to_json(&Out {
        tool: TOOL,
        version: VERSION,
        command,
        result,
    })
}

pub(crate) fn e2s(e: Error) -> String {
    match e {
        Error::Dvdisaster => "this is a dvdisaster ecc file".into(),
        e => e.to_string(),
    }
}

fn load_map(map: &Option<PathBuf>) -> Result<Option<Mapfile>, String> {
    match map {
        None => Ok(None),
        Some(p) => {
            regular_input("mapfile", p)?;
            Mapfile::load(p)
                .map(Some)
                .map_err(|e| format!("mapfile {}: {e}", p.display()))
        }
    }
}

pub(crate) fn is_dvdisaster(p: &Path) -> bool {
    let mut b = [0u8; 12];
    std::fs::File::open(p)
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b))
        .is_ok()
        && &b == b"*dvdisaster*"
}

/// Which dvdisaster ECC data an image uses.
enum DvdSource {
    /// An RS01/RS03 ecc file.
    File(PathBuf),
    /// An RS03 augmented image.
    Rs03,
    /// An RS02 augmented image.
    Rs02,
}

/// `Some` when the ECC data is dvdisaster's: an ecc file, or (no `--ecc`) an
/// RS02/RS03 augmented image without a drivesalvage ECC area.
fn dvd_source(image: &Path, ecc: Option<&Path>, scan: bool) -> Option<DvdSource> {
    match ecc {
        Some(e) => is_dvdisaster(e).then(|| DvdSource::File(e.to_path_buf())),
        None => {
            let ours = drivesalvage_ecc::Ecc::open_augmented(image, scan);
            if !matches!(ours, Err(Error::NotFound(_))) {
                None
            } else if drivesalvage_ecc::rs02::detect(image, scan).is_ok() {
                Some(DvdSource::Rs02)
            } else {
                dvd::open(image, None).is_ok().then_some(DvdSource::Rs03)
            }
        }
    }
}

fn source(ecc: &Option<PathBuf>, scan: bool) -> EccSource {
    match ecc {
        Some(p) => EccSource::Sidecar(p.clone()),
        None => EccSource::Augmented { scan },
    }
}

fn exit_for(status: &str) -> u8 {
    match status {
        "good" | "repaired" | "nothing-to-do" => 0,
        _ => 1,
    }
}

/// Run one parsed command (the library entry point for the app).
pub fn execute(c: &EccCmd, common: &Common, ctl: &Control) -> Result<Done, String> {
    match c {
        EccCmd::CreateRs02 {
            image,
            out,
            roots,
            capacity,
        } => {
            regular_input("image", image)?;
            if !common.force {
                check_new_output("augmented image", out, &[image])?;
            }
            let plan = drivesalvage_ecc::rs02::Plan {
                capacity: *capacity,
                roots: roots.map(usize::from),
            };
            let r =
                drivesalvage_ecc::rs02::create(image, out, plan, common.force, ctl).map_err(e2s)?;
            Ok(Done::ok(if common.json {
                envelope("ecc create", &r)
            } else {
                drivesalvage_ecc::rs02::render_create(&r)
            }))
        }
        EccCmd::Create {
            image,
            out,
            roots,
            block_size,
        } => {
            regular_input("image", image)?;
            let out = out.clone().unwrap_or_else(|| {
                let mut s = image.as_os_str().to_os_string();
                s.push(".ecc");
                PathBuf::from(s)
            });
            if !common.force {
                check_new_output("ECC file", &out, &[image])?;
            }
            let bs = block_size.unwrap_or_else(|| default_block_size(image));
            let opts = CreateOptions {
                roots: *roots,
                block_size: bs,
                overwrite: common.force,
                ..CreateOptions::default()
            };
            let r = create_sidecar(image, &out, &opts, ctl).map_err(e2s)?;
            Ok(Done::ok(if common.json {
                envelope("ecc create", &r)
            } else {
                render_create(&r)
            }))
        }
        EccCmd::Augment {
            image,
            out,
            capacity,
            roots,
        } => {
            regular_input("image", image)?;
            if !common.force {
                check_new_output("augmented image", out, &[image])?;
            }
            let mut o = AugmentOptions::new(*capacity);
            o.roots = *roots;
            o.overwrite = common.force;
            let r = augment(image, out, &o, ctl).map_err(e2s)?;
            Ok(Done::ok(if common.json {
                envelope("ecc augment", &r)
            } else {
                render_create(&r)
            }))
        }
        EccCmd::Verify {
            image,
            ecc,
            map,
            scan,
        } => {
            let mapfile = load_map(map)?;
            if let Some(e) = dvd_source(image, ecc.as_deref(), *scan) {
                let r = match e {
                    DvdSource::Rs02 => {
                        drivesalvage_ecc::rs02::verify(image, mapfile.as_ref(), *scan, ctl)
                    }
                    DvdSource::Rs03 => dvd::verify(image, None, mapfile.as_ref(), ctl),
                    DvdSource::File(f) => dvd::verify(image, Some(&f), mapfile.as_ref(), ctl),
                }
                .map_err(e2s)?;
                let code = exit_for(r.status);
                let out = if common.json {
                    envelope("ecc verify", &r)
                } else {
                    dvd::render_verify(&r)
                };
                return Ok(Done {
                    out,
                    err: String::new(),
                    code,
                });
            }
            let spec = ImageSpec {
                path: image.clone(),
                first_block: 0,
                map: mapfile,
            };
            let r = verify(&spec, &source(ecc, *scan), ctl).map_err(e2s)?;
            Ok(Done {
                out: if common.json {
                    envelope("ecc verify", &r)
                } else {
                    render_verify(&r)
                },
                err: String::new(),
                code: exit_for(r.status),
            })
        }
        EccCmd::Repair {
            image,
            ecc,
            map,
            out,
            in_place,
            map_out,
            scan,
        } => {
            let mapfile = load_map(map)?;
            if let Some(o) = out {
                if !common.force {
                    check_new_output("repaired image", o, &[image])?;
                }
            }
            if let Some(mo) = map_out {
                if !common.force {
                    check_new_output("mapfile", mo, &[image])?;
                }
                if mapfile.is_none() {
                    return Err("--map-out needs --map (the mapfile to update)".into());
                }
            }
            let target = match out {
                Some(o) => RepairOutput::NewFile {
                    path: o.clone(),
                    overwrite: common.force,
                },
                None => {
                    let _ = in_place;
                    RepairOutput::InPlace
                }
            };
            if let Some(e) = dvd_source(image, ecc.as_deref(), *scan) {
                if map_out.is_some() {
                    return Err("--map-out applies to drivesalvage ECC data only".into());
                }
                let m = mapfile.as_ref();
                let r = match e {
                    DvdSource::Rs02 => {
                        drivesalvage_ecc::rs02::repair(image, m, &target, *scan, ctl)
                    }
                    DvdSource::Rs03 => dvd::repair(image, None, m, &target, ctl),
                    DvdSource::File(f) => dvd::repair(image, Some(&f), m, &target, ctl),
                }
                .map_err(e2s)?;
                let code = exit_for(r.status);
                let out = if common.json {
                    envelope("ecc repair", &r)
                } else {
                    dvd::render_repair(&r)
                };
                return Ok(Done {
                    out,
                    err: String::new(),
                    code,
                });
            }
            let spec = ImageSpec {
                path: image.clone(),
                first_block: 0,
                map: mapfile.clone(),
            };
            let r = repair(&spec, &source(ecc, *scan), &target, ctl).map_err(e2s)?;
            let mut notes = String::new();
            if let (Some(mo), Some(m)) = (map_out, &mapfile) {
                let p = r.before.params;
                let nm = mark_repaired(m, &r.repaired, u64::from(p.block_size), p.data_bytes, 0);
                write_new_text(mo, &nm.to_canonical_string(), common.force)?;
                notes.push_str(&format!("updated mapfile written to {}\n", mo.display()));
            }
            Ok(Done {
                out: if common.json {
                    envelope("ecc repair", &r)
                } else {
                    render_repair(&r) + &notes
                },
                err: String::new(),
                code: exit_for(r.status),
            })
        }
        EccCmd::RepairProject {
            dir,
            ecc,
            scan,
            track,
        } => {
            // Raw CD reads: the ECC data protects one data track's 2048-byte
            // blocks; repair through a view of each data track.
            if crate::ecc_track::applies(dir, ecc.as_deref()) {
                use crate::ecc_track::Outcome;
                let (o, extra) =
                    crate::ecc_track::repair_project(dir, ecc.as_deref(), *scan, *track, ctl)?;
                let code = exit_for(o.status());
                return Ok(match o {
                    Outcome::Ds(r) => project_done(common, &*r, render_repair(&r), &extra, code),
                    Outcome::Rs02(r) => {
                        project_done(common, &*r, dvd::render_repair(&r), &extra, code)
                    }
                });
            }
            if track.is_some() {
                return Err(
                    "--track applies to projects of raw 2352-byte CD sectors (with ECC data made \
                     from an ISO)"
                        .into(),
                );
            }
            if ecc.is_none() {
                if let Some(res) = repair_project_rs02(dir, *scan, ctl) {
                    let (r, extra) = res?;
                    let code = exit_for(r.status);
                    return Ok(project_done(
                        common,
                        &r,
                        dvd::render_repair(&r),
                        &extra,
                        code,
                    ));
                }
            }
            let (r, extra) = repair_project(dir, ecc.as_deref(), *scan, ctl)?;
            let code = exit_for(r.status);
            Ok(project_done(common, &r, render_repair(&r), &extra, code))
        }
        EccCmd::Info { file, scan } => {
            regular_input("file", file)?;
            if is_dvdisaster(file) {
                let h = dvd::info(file).map_err(e2s)?;
                return Ok(Done::ok(if common.json {
                    envelope("ecc info", &h)
                } else {
                    dvd::render_info(&h)
                }));
            }
            let ecc = match drivesalvage_ecc::Ecc::open_sidecar(file) {
                Ok(e) => e,
                Err(_) => match drivesalvage_ecc::Ecc::open_augmented(file, *scan) {
                    Ok(e) => e,
                    Err(_) => {
                        let r = drivesalvage_ecc::rs02::detect(file, *scan).map_err(|_| {
                            format!(
                                "{} is neither a drivesalvage ECC file nor an image with an ECC \
                                 area (drivesalvage or dvdisaster RS02){}",
                                file.display(),
                                if *scan { "" } else { " (try --scan)" }
                            )
                        })?;
                        return Ok(Done::ok(if common.json {
                            envelope(
                                "ecc info",
                                json!({"header": r.header, "layout": r.layout, "found_at": r.found_at}),
                            )
                        } else {
                            let mut s = dvd::render_info(&r.header);
                            line(&mut s, "header found at", format!("sector {}", r.found_at));
                            s
                        }));
                    }
                },
            };
            let h = &ecc.header;
            let p = h.params;
            let lay = p.layout();
            let v = json!({
                "location": ecc.location,
                "kind": h.kind,
                "format_version": drivesalvage_ecc::format::VERSION,
                "params": p,
                "layout": lay,
                "redundancy_percent": p.redundancy() * 100.0,
                "area_start": h.area_start,
                "digest": hex(&h.digest),
                "created_unix": h.created_unix,
                "creator": h.creator,
                "headers_ok": ecc.headers_ok,
            });
            Ok(Done::ok(if common.json {
                envelope("ecc info", v)
            } else {
                let mut s = String::new();
                line(&mut s, "ECC data", &ecc.location);
                line(&mut s, "kind", format!("{:?}", h.kind).to_lowercase());
                line(
                    &mut s,
                    "protects",
                    format!(
                        "{} bytes ({} blocks of {})",
                        p.data_bytes, p.data_blocks, p.block_size
                    ),
                );
                line(
                    &mut s,
                    "code",
                    format!(
                        "RS({}, {}) over {} rows",
                        p.n(),
                        p.data_layers,
                        p.layer_blocks
                    ),
                );
                line(
                    &mut s,
                    "redundancy",
                    format!("{} roots, {:.1} %", p.parity_layers, p.redundancy() * 100.0),
                );
                line(&mut s, "ECC size", format!("{} blocks", lay.total));
                if h.kind == drivesalvage_ecc::Kind::Augmented {
                    line(
                        &mut s,
                        "ECC area starts",
                        format!("sector {}", h.area_start),
                    );
                    line(
                        &mut s,
                        "image size",
                        format!("{} sectors", h.area_start + lay.total),
                    );
                }
                line(&mut s, "digest", hex(&h.digest));
                line(&mut s, "creator", &h.creator);
                line(
                    &mut s,
                    "header copies",
                    format!(
                        "first {}, last {}",
                        ok(ecc.headers_ok[0]),
                        ok(ecc.headers_ok[1])
                    ),
                );
                s
            }))
        }
    }
}

/// The output of a project repair: the repair report, then the data track
/// used (raw CD projects), the new pass and resolution, and notes.
fn project_done<T: Serialize>(
    common: &Common,
    r: &T,
    text: String,
    extra: &Value,
    code: u8,
) -> Done {
    let out = if common.json {
        envelope("ecc repair", json!({ "repair": r, "project": extra }))
    } else {
        let mut s = String::new();
        if let Some(t) = extra.get("track") {
            line(
                &mut s,
                "data track",
                format!(
                    "{} (session {}, LBA {}-{}, 2048-byte user data of {} sectors)",
                    t["track"],
                    t["session"],
                    t["first_lba"],
                    t["end_lba"].as_i64().unwrap_or(0) - 1,
                    if t["mode"] == "mode2-form1" {
                        "Mode 2 Form 1"
                    } else {
                        "Mode 1"
                    }
                ),
            );
        }
        s.push_str(&text);
        if let Some(d) = extra.get("derived") {
            line(&mut s, "project pass", d["pass"].clone());
            line(
                &mut s,
                "new resolution",
                format!("generation {}", d["generation"]),
            );
            line(&mut s, "ECC-recovered sectors", d["recovered"].clone());
        }
        if let Some(n) = extra.get("note").and_then(Value::as_str) {
            s.push_str(&format!("note: {n}\n"));
        }
        s
    };
    Done {
        out,
        err: String::new(),
        code,
    }
}

fn ok(b: bool) -> &'static str {
    if b {
        "intact"
    } else {
        "damaged"
    }
}

pub(crate) fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// 2352 for raw CD images (`.bin`, `.img` of a size that is a multiple of 2352
/// but not of 2048), 2048 otherwise.
pub fn default_block_size(image: &Path) -> u32 {
    let ext = image
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let len = std::fs::metadata(image).map_or(0, |m| m.len());
    let raw =
        len.is_multiple_of(2352) && (ext == "bin" || (ext == "img" && !len.is_multiple_of(2048)));
    if raw {
        2352
    } else {
        2048
    }
}

fn write_new_text(path: &Path, text: &str, overwrite: bool) -> Result<(), String> {
    let nf = drivesalvage_ecc::io::NewFile::create(path, overwrite).map_err(e2s)?;
    std::io::Write::write_all(&mut &nf.file, text.as_bytes())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    nf.commit().map_err(e2s)
}

/// Repair a `.dsr` project's resolved image with ECC data: the rebuilt sectors
/// become a project pass of kind `ecc-repair`, the project is merged, and the
/// new resolution marks them `"ecc_recovered": true`.
pub fn repair_project(
    dir: &Path,
    ecc: Option<&Path>,
    scan: bool,
    ctl: &Control,
) -> Result<(RepairReport, Value), String> {
    let mut p = Project::open(dir).map_err(|e| e.to_string())?;
    let resolved = p.manifest().resolved.clone().ok_or_else(|| {
        format!(
            "{}: the project has no resolved image yet; run dsr merge first",
            dir.display()
        )
    })?;
    let file = |role: &str| -> Result<PathBuf, String> {
        let f = resolved
            .file(role)
            .ok_or_else(|| format!("the resolution lists no {role} file"))?;
        p.path_of(&f.path).map_err(|e| e.to_string())
    };
    let image = file("image")?;
    let map = Mapfile::load(&file("mapfile")?).map_err(|e| format!("resolved mapfile: {e}"))?;
    let src = match ecc {
        Some(e) => {
            if is_dvdisaster(e) {
                return Err(
                    "dvdisaster ecc files can repair images (ecc repair IMAGE --ecc FILE), \
                            not projects yet; export the image, repair it and import it"
                        .into(),
                );
            }
            EccSource::Sidecar(e.to_path_buf())
        }
        None => EccSource::Augmented { scan },
    };
    let ss = p.sector_size();
    let header =
        match drivesalvage_ecc::check::open(&image, &src) {
            Ok(e) => e.header,
            Err(Error::NotFound(_)) if ecc.is_none() => {
                let unread: u64 = map
                    .blocks
                    .iter()
                    .filter(|b| b.status != drivesalvage_image::BlockStatus::Finished)
                    .map(|b| b.size)
                    .sum::<u64>()
                    / ss.max(1) as u64;
                return Err(format!(
                "no ECC data found: looked for a drivesalvage ECC area and dvdisaster RS02 data \
                 in the resolved image ({ss}-byte sectors, LBA {}-{}, {unread} sectors \
                 unreadable){}",
                resolved.first_lba,
                resolved.end_lba - 1,
                match (scan, unread > 0) {
                    (false, true) => ". The ECC data may be in an unreadable area; try --scan \
                                      (searches every sector)",
                    (false, false) => ". Try --scan to search every sector",
                    (true, true) => ". A search of every sector found no ECC header either; \
                                     both header copies may be in the unreadable areas",
                    (true, false) => ". A search of every sector found no ECC header either",
                }
            ));
            }
            Err(e) => return Err(e2s(e)),
        };
    if header.params.block_size as usize != ss {
        return Err(format!(
            "the ECC data has {}-byte blocks, the project {}-byte sectors; they must match \
             (make ECC data for raw CD images with --block-size 2352)",
            header.params.block_size, ss
        ));
    }
    let mut note = None;
    if !p.resolved_is_current() {
        note = Some(
            "the resolution was older than the observations; the merge after the repair updated it",
        );
    }
    let spec = ImageSpec {
        path: image,
        first_block: resolved.first_lba,
        map: Some(map),
    };
    let r = repair(&spec, &src, &RepairOutput::Collect, ctl).map_err(e2s)?;
    let mut extra = json!({});
    if !r.blocks.is_empty() {
        let name = match ecc {
            Some(e) => e
                .file_name()
                .map_or("ecc".into(), |n| n.to_string_lossy().into_owned()),
            None => "augmented".into(),
        };
        let sectors = r
            .blocks
            .iter()
            .map(|(i, d)| {
                let mut v = d.clone();
                v.resize(ss, 0);
                (*i as i64, v)
            })
            .collect();
        let d = Derived {
            kind: "ecc-repair".into(),
            identity: format!("ecc:{name}"),
            method: "ecc-rs".into(),
            source: json!({
                "ecc": ecc.map(|e| e.display().to_string()),
                "kind": header.kind,
                "digest": hex(&header.digest),
                "params": header.params,
            }),
            mark: "ecc_recovered".into(),
            sectors,
        };
        let dr = p.add_derived(&d).map_err(|e| e.to_string())?;
        extra["derived"] = serde_json::to_value(&dr).unwrap_or(Value::Null);
    }
    if let Some(n) = note {
        extra["note"] = json!(n);
    }
    Ok((r, extra))
}

/// `dsr repair` / `ecc repair --project` with the RS02 data inside the
/// project's resolved image; `None` when the image has no RS02 data (or has a
/// drivesalvage ECC area, which takes precedence).
fn repair_project_rs02(
    dir: &Path,
    scan: bool,
    ctl: &Control,
) -> Option<Result<(dvd::DvdRepairReport, Value), String>> {
    let mut p = Project::open(dir).ok()?;
    let resolved = p.manifest().resolved.clone()?;
    let image = p.path_of(&resolved.file("image")?.path).ok()?;
    if !matches!(
        drivesalvage_ecc::Ecc::open_augmented(&image, scan),
        Err(Error::NotFound(_))
    ) {
        return None;
    }
    let found = drivesalvage_ecc::rs02::detect(&image, scan).ok()?;
    Some((|| {
        if p.sector_size() != 2048 || resolved.first_lba != 0 {
            return Err(format!(
                "the RS02 data needs a project of 2048-byte sectors starting at LBA 0 \
                 (this one: {}-byte sectors from LBA {})",
                p.sector_size(),
                resolved.first_lba
            ));
        }
        let mf = resolved
            .file("mapfile")
            .ok_or("the resolution lists no mapfile")?;
        let map = Mapfile::load(&p.path_of(&mf.path).map_err(|e| e.to_string())?)
            .map_err(|e| format!("resolved mapfile: {e}"))?;
        let r =
            drivesalvage_ecc::rs02::repair(&image, Some(&map), &RepairOutput::Collect, scan, ctl)
                .map_err(e2s)?;
        let mut extra = json!({});
        if !r.blocks.is_empty() {
            let d = Derived {
                kind: "ecc-repair".into(),
                identity: "ecc:dvdisaster-rs02".into(),
                method: "ecc-rs".into(),
                source: json!({
                    "ecc": null,
                    "kind": "dvdisaster-rs02",
                    "medium_md5": found.header.medium_sum,
                    "layout": found.layout,
                }),
                mark: "ecc_recovered".into(),
                sectors: r
                    .blocks
                    .iter()
                    .map(|(i, d)| (*i as i64, d.clone()))
                    .collect(),
            };
            let dr = p.add_derived(&d).map_err(|e| e.to_string())?;
            extra["derived"] = serde_json::to_value(&dr).unwrap_or(Value::Null);
        }
        Ok((r, extra))
    })())
}

fn mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1e6)
}

fn render_create(r: &CreateReport) -> String {
    let mut s = String::new();
    let p = &r.params;
    line(&mut s, "output", &r.output);
    line(&mut s, "kind", format!("{:?}", r.kind).to_lowercase());
    line(
        &mut s,
        "protects",
        format!(
            "{} ({} blocks of {} bytes)",
            mb(p.data_bytes),
            p.data_blocks,
            p.block_size
        ),
    );
    line(
        &mut s,
        "redundancy",
        format!(
            "{} roots, {:.1} %: any {} damaged blocks per row of {} are repairable",
            p.parity_layers,
            r.redundancy_percent,
            p.parity_layers,
            p.n()
        ),
    );
    line(
        &mut s,
        "layers",
        format!(
            "{} data + {} parity, {} blocks each",
            p.data_layers, p.parity_layers, p.layer_blocks
        ),
    );
    line(
        &mut s,
        "longest scratch",
        format!(
            "{} contiguous blocks ({})",
            u64::from(p.parity_layers) * p.layer_blocks,
            mb(u64::from(p.parity_layers) * p.layer_blocks * u64::from(p.block_size))
        ),
    );
    line(&mut s, "ECC size", mb(r.ecc_bytes));
    if let Some(c) = r.capacity_blocks {
        line(
            &mut s,
            "image size",
            format!("{} sectors of {c} on the medium", r.output_bytes / 2048),
        );
    }
    line(&mut s, "digest", &r.digest);
    line(
        &mut s,
        "time",
        format!(
            "{:.2} s ({:.0} MB/s; encoding {:.0} MB/s, {} threads, {})",
            r.seconds, r.mb_per_s, r.encode_mb_per_s, r.threads, r.kernel
        ),
    );
    s
}

fn ranges(v: &[[u64; 2]], more: bool) -> String {
    let mut s: Vec<String> = v
        .iter()
        .take(8)
        .map(|r| {
            if r[1] - r[0] == 1 {
                r[0].to_string()
            } else {
                format!("{}-{}", r[0], r[1] - 1)
            }
        })
        .collect();
    if v.len() > 8 || more {
        s.push("...".into());
    }
    s.join(", ")
}

fn render_verify(r: &VerifyReport) -> String {
    let mut s = String::new();
    line(&mut s, "image", &r.image);
    line(&mut s, "ECC data", &r.ecc);
    line(&mut s, "status", r.status);
    let d = &r.data;
    line(
        &mut s,
        "blocks",
        format!(
            "{} good of {} ({} bytes each)",
            d.good, d.blocks, r.params.block_size
        ),
    );
    if d.damaged + d.missing + d.unread > 0 {
        line(
            &mut s,
            "damaged",
            format!(
                "{} checksum errors, {} missing (image too short), {} unread (mapfile)",
                d.damaged, d.missing, d.unread
            ),
        );
        line(
            &mut s,
            "damaged blocks",
            ranges(&r.damaged_ranges, r.damaged_ranges_truncated),
        );
    }
    if d.unverified > 0 {
        line(
            &mut s,
            "unverified",
            format!("{} blocks (their checksums are lost)", d.unverified),
        );
    }
    if r.damaged_rows > 0 {
        line(
            &mut s,
            "rows",
            format!(
                "{} damaged of {}, worst {} erasures (up to {} repairable)",
                r.damaged_rows, r.rows, r.worst_row_erasures, r.params.parity_layers
            ),
        );
        line(
            &mut s,
            "repairable",
            format!("{} blocks", r.repairable_blocks),
        );
        if r.unrepairable_blocks > 0 {
            line(
                &mut s,
                "NOT repairable",
                format!(
                    "{} blocks: {}",
                    r.unrepairable_blocks,
                    ranges(&r.unrepairable_ranges, false)
                ),
            );
        }
    }
    let h = &r.ecc_health;
    let mut eh = format!("parity {} damaged of {}", h.parity_damaged, h.parity_blocks);
    if h.table_damaged_a + h.table_damaged_b > 0 {
        eh.push_str(&format!(
            ", checksum table blocks damaged {}+{}, lost {}",
            h.table_damaged_a, h.table_damaged_b, h.table_lost
        ));
    }
    if !h.headers_ok.iter().all(|&x| x) {
        eh.push_str(", a header copy is damaged");
    }
    line(&mut s, "ECC health", eh);
    line(
        &mut s,
        "digest",
        match &r.digest_actual {
            Some(a) if *a == r.digest_expected => "matches the original".to_string(),
            Some(_) => "DIFFERS from the original".to_string(),
            None => "not checked (blocks are missing or unread)".to_string(),
        },
    );
    s
}

fn render_repair(r: &RepairReport) -> String {
    let mut s = render_verify(&r.before);
    s.push_str("-- repair\n");
    line(&mut s, "result", r.status);
    line(&mut s, "output", &r.output);
    line(
        &mut s,
        "repaired",
        format!(
            "{} blocks{}",
            r.repaired_blocks,
            if r.repaired_parity_blocks > 0 {
                format!(" (+ {} ECC blocks)", r.repaired_parity_blocks)
            } else {
                String::new()
            }
        ),
    );
    if r.unrepaired_blocks > 0 {
        line(
            &mut s,
            "NOT repaired",
            format!("{} blocks", r.unrepaired_blocks),
        );
        for f in r.failures.iter().take(8) {
            let why = match f.reason {
                "too-many-erasures" => "too many damaged blocks in their rows",
                "inconsistent" => "more damage than the checksums located",
                "checksum-mismatch" => "decoded data failed its checksum",
                _ => "no checksum or spare parity to confirm the result",
            };
            line(
                &mut s,
                "  blocks",
                format!("{}: {why}", ranges(&[f.blocks], false)),
            );
        }
    }
    if let Some(okd) = r.digest_ok {
        line(
            &mut s,
            "digest",
            if okd {
                "matches the original: the image is restored exactly"
            } else {
                "DIFFERS"
            },
        );
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;
    use std::fs;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    fn rand_bytes(n: usize, mut seed: u64) -> Vec<u8> {
        (0..n)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed as u8
            })
            .collect()
    }

    fn s(p: &Path) -> &str {
        p.to_str().unwrap()
    }

    #[test]
    fn cli_create_verify_repair() {
        let t = TempDir::new("ecc");
        let img = rand_bytes(2048 * 700, 5);
        let ip = t.join("disc.iso");
        fs::write(&ip, &img).unwrap();
        let d = run(&args(&["create", s(&ip), "--progress", "none", "--json"]));
        assert_eq!(d.code, 0, "{}", d.err);
        let v: Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(v["result"]["params"]["parity_layers"], 32);
        let ep = t.join("disc.iso.ecc");
        assert!(ep.exists());
        // Never overwritten without --force.
        let d = run(&args(&["create", s(&ip), "--progress", "none"]));
        assert_eq!(d.code, 1);
        assert!(d.err.contains("exists"), "{}", d.err);
        let d = run(&args(&[
            "verify",
            s(&ip),
            "--ecc",
            s(&ep),
            "--progress",
            "none",
        ]));
        assert_eq!(d.code, 0, "{}{}", d.out, d.err);
        assert!(d.out.contains("matches the original"));
        // A scratch and a ddrescue mapfile that marks it.
        let mut dmg = img.clone();
        dmg[2048 * 100..2048 * 150].fill(0);
        let dp = t.join("read.iso");
        fs::write(&dp, &dmg).unwrap();
        let mp = t.join("read.map");
        fs::write(
            &mp,
            format!(
                "0x0 + 1\n0x0 {:#x} +\n{:#x} {:#x} -\n{:#x} {:#x} +\n",
                2048 * 100,
                2048 * 100,
                2048 * 50,
                2048 * 150,
                2048 * 550
            ),
        )
        .unwrap();
        let d = run(&args(&[
            "verify",
            s(&dp),
            "--ecc",
            s(&ep),
            "--map",
            s(&mp),
            "--progress",
            "none",
        ]));
        assert_eq!(d.code, 1);
        assert!(d.out.contains("repairable"));
        let out = t.join("fixed.iso");
        let mo = t.join("fixed.map");
        let d = run(&args(&[
            "repair",
            s(&dp),
            "--ecc",
            s(&ep),
            "--map",
            s(&mp),
            "-o",
            s(&out),
            "--map-out",
            s(&mo),
            "--progress",
            "none",
        ]));
        assert_eq!(d.code, 0, "{}{}", d.out, d.err);
        assert_eq!(fs::read(&out).unwrap(), img);
        let m = Mapfile::load(&mo).unwrap();
        assert_eq!(m.blocks.len(), 1);
        // Info.
        let d = run(&args(&["info", s(&ep)]));
        assert_eq!(d.code, 0);
        assert!(d.out.contains("32 roots"));
        // Augment for a CD and verify the result in place.
        let ap = t.join("aug.iso");
        let d = run(&args(&[
            "augment",
            s(&ip),
            "-o",
            s(&ap),
            "--capacity",
            "2000",
            "--progress",
            "none",
        ]));
        assert_eq!(d.code, 0, "{}", d.err);
        let d = run(&args(&["verify", s(&ap), "--progress", "none"]));
        assert_eq!(d.code, 0, "{}{}", d.out, d.err);
        let d = run(&args(&["info", s(&ap)]));
        assert!(d.out.contains("augmented"), "{}", d.out);
    }

    #[test]
    fn dsr_repair_with_ecc() {
        use drivesalvage_dsr::{CreateOptions as DsrCreate, ImageImport, MergeOptions};
        let t = TempDir::new("eccdsr");
        let img = rand_bytes(2048 * 400, 9);
        let ip = t.join("disc.iso");
        fs::write(&ip, &img).unwrap();
        let ep = t.join("disc.ecc");
        let d = run(&args(&[
            "create",
            s(&ip),
            "-o",
            s(&ep),
            "--progress",
            "none",
        ]));
        assert_eq!(d.code, 0, "{}", d.err);
        // The disc as read: 30 unreadable sectors.
        let mut dmg = img.clone();
        dmg[2048 * 200..2048 * 230].fill(0);
        let dp = t.join("read.iso");
        fs::write(&dp, &dmg).unwrap();
        let mp = t.join("read.map");
        fs::write(
            &mp,
            format!(
                "0x0 + 1\n0x0 {:#x} +\n{:#x} {:#x} -\n{:#x} {:#x} +\n",
                2048 * 200,
                2048 * 200,
                2048 * 30,
                2048 * 230,
                2048 * 170
            ),
        )
        .unwrap();
        let dir = t.join("disc.dsr");
        let mut p = Project::create(&dir, &DsrCreate::new("dvd", 2048)).unwrap();
        p.import_image(
            &dp,
            &mp,
            &ImageImport {
                first_lba: 0,
                drive: None,
            },
        )
        .unwrap();
        p.merge(&MergeOptions::default()).unwrap();
        drop(p);
        let d = run_dsr_repair(&args(&[
            s(&dir),
            "--ecc",
            s(&ep),
            "--progress",
            "none",
            "--json",
        ]));
        assert_eq!(d.code, 0, "{}{}", d.out, d.err);
        let v: Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(v["result"]["repair"]["repaired_blocks"], 30);
        assert_eq!(v["result"]["project"]["derived"]["recovered"], 30);
        let p = Project::open_read_only(&dir).unwrap();
        let r = p.manifest().resolved.clone().unwrap();
        assert_eq!(r.summary["ecc_recovered"], 30);
        let image = p.path_of(&r.file("image").unwrap().path).unwrap();
        assert_eq!(fs::read(image).unwrap(), img);
        let report =
            fs::read_to_string(p.path_of(&r.file("report").unwrap().path).unwrap()).unwrap();
        let marked = report
            .lines()
            .filter(|l| l.contains("\"ecc_recovered\":true"))
            .count();
        assert_eq!(marked, 30);
        // The project still verifies (checksums of the rewritten files).
        let vr = drivesalvage_dsr::verify(&dir).unwrap();
        assert!(vr.errors.is_empty(), "{:?}", vr.errors);
        // Running it again finds nothing to do.
        let d = run_dsr_repair(&args(&[s(&dir), "--ecc", s(&ep), "--progress", "none"]));
        assert_eq!(d.code, 0, "{}{}", d.out, d.err);
        assert!(d.out.contains("nothing-to-do"), "{}", d.out);
    }

    fn p(s: &[&str]) -> Result<Option<(EccCmd, Common)>, String> {
        parse(&s.iter().map(|x| x.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn parses() {
        let (c, o) = p(&["create", "a.iso", "--redundancy", "high", "--json"])
            .unwrap()
            .unwrap();
        assert_eq!(
            c,
            EccCmd::Create {
                image: "a.iso".into(),
                out: None,
                roots: 64,
                block_size: None
            }
        );
        assert!(o.json);
        let (c, _) = p(&["augment", "a.iso", "-o", "b.iso", "--medium", "dvd"])
            .unwrap()
            .unwrap();
        assert!(matches!(
            c,
            EccCmd::Augment {
                capacity: 2_295_104,
                ..
            }
        ));
        let (c, _) = p(&["repair", "a.iso", "--ecc", "a.ecc", "--in-place"])
            .unwrap()
            .unwrap();
        assert!(matches!(c, EccCmd::Repair { in_place: true, .. }));
        let (c, _) = p(&["repair", "--project", "d.dsr", "--ecc", "a.ecc"])
            .unwrap()
            .unwrap();
        assert!(matches!(c, EccCmd::RepairProject { .. }));
        let (c, _) = parse_dsr_repair(&["d.dsr".into(), "--ecc".into(), "x.ecc".into()])
            .unwrap()
            .unwrap();
        assert!(matches!(c, EccCmd::RepairProject { .. }));
        assert!(p(&["repair", "a.iso", "--ecc", "a.ecc"]).is_err());
        assert!(p(&["repair", "a.iso", "-o", "x", "--in-place"]).is_err());
        assert!(p(&["augment", "a.iso", "-o", "b"]).is_err());
        assert!(p(&["augment", "a.iso", "-o", "b", "--medium", "floppy"]).is_err());
        assert!(p(&["create", "a", "--redundancy", "300"]).is_err());
        assert!(p(&["create", "a", "b"]).is_err());
        assert!(p(&["frob"]).is_err());
        assert!(p(&["verify", "a", "--bogus"]).is_err());
        assert_eq!(p(&["--help"]), Ok(None));
        // RS02.
        let (c, _) = p(&["create", "a.iso", "--method", "rs02", "-o", "b.iso"])
            .unwrap()
            .unwrap();
        assert_eq!(
            c,
            EccCmd::CreateRs02 {
                image: "a.iso".into(),
                out: "b.iso".into(),
                roots: Some(32),
                capacity: None
            }
        );
        let (c, _) = p(&[
            "augment", "a.iso", "-o", "b.iso", "--medium", "cd", "--method", "RS02",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(
            c,
            EccCmd::CreateRs02 {
                image: "a.iso".into(),
                out: "b.iso".into(),
                roots: None,
                capacity: Some(359_847)
            }
        );
        assert!(p(&["create", "a.iso", "--method", "rs02"]).is_err());
        assert!(p(&["create", "a.iso", "--method", "rs02", "-o", "b", "-r", "4"]).is_err());
        assert!(p(&["create", "a.iso", "--method", "rs09", "-o", "b"]).is_err());
        assert!(p(&["augment", "a.iso", "--method", "rs02", "-o", "b"]).is_err());
    }

    #[test]
    fn cli_rs02_round_trip_and_project() {
        use drivesalvage_dsr::{CreateOptions as DsrCreate, ImageImport, MergeOptions};
        let t = TempDir::new("eccrs02");
        let img = rand_bytes(2048 * 900, 21);
        let ip = t.join("disc.iso");
        fs::write(&ip, &img).unwrap();
        let ap = t.join("disc-rs02.iso");
        let d = run(&args(&[
            "augment",
            s(&ip),
            "--method",
            "rs02",
            "--capacity",
            "1500",
            "-o",
            s(&ap),
            "--progress",
            "none",
            "--json",
        ]));
        assert_eq!(d.code, 0, "{}", d.err);
        let v: Value = serde_json::from_str(&d.out).unwrap();
        let sectors = v["result"]["output_sectors"].as_u64().unwrap();
        assert!(sectors <= 1500 && sectors > 900);
        let aug = fs::read(&ap).unwrap();
        let d = run(&args(&["info", s(&ap)]));
        assert_eq!(d.code, 0, "{}", d.err);
        assert!(d.out.contains("dvdisaster RS02"), "{}", d.out);
        let d = run(&args(&["verify", s(&ap), "--progress", "none"]));
        assert_eq!(d.code, 0, "{}{}", d.out, d.err);
        assert!(
            d.out.contains("status:") && d.out.contains("good"),
            "{}",
            d.out
        );
        // Read back with an unreadable stretch, into a .dsr project.
        let mut dmg = aug.clone();
        dmg[2048 * 300..2048 * 340].fill(0);
        let dp = t.join("read.iso");
        fs::write(&dp, &dmg).unwrap();
        let d = run(&args(&["verify", s(&dp), "--progress", "none"]));
        assert_eq!(d.code, 1);
        assert!(d.out.contains("repairable"), "{}", d.out);
        let fixed = t.join("fixed.iso");
        let d = run(&args(&[
            "repair",
            s(&dp),
            "-o",
            s(&fixed),
            "--progress",
            "none",
        ]));
        assert_eq!(d.code, 0, "{}{}", d.out, d.err);
        assert!(fs::read(&fixed).unwrap() == aug);
        let mp = t.join("read.map");
        let total = dmg.len() as u64;
        fs::write(
            &mp,
            format!(
                "0x0 + 1\n0x0 {:#x} +\n{:#x} {:#x} -\n{:#x} {:#x} +\n",
                2048 * 300,
                2048 * 300,
                2048 * 40,
                2048 * 340,
                total - 2048 * 340
            ),
        )
        .unwrap();
        let dir = t.join("disc.dsr");
        let mut p = Project::create(&dir, &DsrCreate::new("dvd", 2048)).unwrap();
        p.import_image(
            &dp,
            &mp,
            &ImageImport {
                first_lba: 0,
                drive: None,
            },
        )
        .unwrap();
        p.merge(&MergeOptions::default()).unwrap();
        drop(p);
        let d = run_dsr_repair(&args(&[s(&dir), "--progress", "none", "--json"]));
        assert_eq!(d.code, 0, "{}{}", d.out, d.err);
        let v: Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(v["result"]["repair"]["repaired"], 40);
        assert_eq!(v["result"]["project"]["derived"]["recovered"], 40);
        let p = Project::open_read_only(&dir).unwrap();
        let r = p.manifest().resolved.clone().unwrap();
        let image = p.path_of(&r.file("image").unwrap().path).unwrap();
        assert_eq!(&fs::read(image).unwrap()[..2048 * 900], &img[..]);
    }
}
