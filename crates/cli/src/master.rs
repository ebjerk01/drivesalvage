// SPDX-License-Identifier: GPL-3.0-or-later
//! `master`: build an ISO 9660 / Joliet / Rock Ridge / UDF / El Torito image
//! file from a directory, with `drivesalvage-master`.
//!
//! Provenance: original code over `drivesalvage-master` (written from the public
//! standards cited there). The source directory is only read; outputs never
//! replace an input, never lie inside the source tree, and never replace an
//! existing file without `--force`. Nothing is written to any medium.

use std::fmt::Write as _;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::{to_json, Done, TOOL, VERSION};
use drivesalvage_master::{
    plan, BootEntry, BootImage, Hybrid, Options, Oversize, PartitionScheme, Plan, Progress,
    ScanOptions, Source, Summary, Time, Tree, UdfRevision,
};

/// How the times of the image are chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimePolicy {
    /// The files' own times; the volume gets the current time.
    Now,
    /// Every time set to this one (`--date`).
    Fixed(Time),
    /// Times clamped to `SOURCE_DATE_EPOCH`, which is also the volume time.
    SourceDateEpoch,
}

/// Parsed `master` arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MasterArgs {
    pub dir: PathBuf,
    pub output: Option<PathBuf>,
    pub iso_level: u8,
    pub joliet: bool,
    pub rock_ridge: bool,
    pub udf: Option<UdfRevision>,
    pub bridge: bool,
    pub volume_id: Option<String>,
    pub publisher: Option<String>,
    pub preparer: Option<String>,
    pub application: Option<String>,
    pub time: TimePolicy,
    pub normalize_ownership: bool,
    pub boot_bios: Vec<PathBuf>,
    pub boot_efi: Vec<PathBuf>,
    pub boot_info_table: bool,
    pub boot_load_size: Option<u16>,
    pub hybrid: Option<PartitionScheme>,
    pub mbr_code: Option<PathBuf>,
    pub scan: ScanFlags,
    pub oversize: Oversize,
    pub cue: bool,
    pub force: bool,
    pub json: bool,
    pub dry_run: bool,
}

/// Directory scan switches.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanFlags {
    pub follow_symlinks: bool,
    pub no_hidden: bool,
    pub include_special: bool,
    pub max_file_size: Option<u64>,
}

fn usage(msg: impl Into<String>) -> Done {
    Done {
        out: String::new(),
        err: format!("{}\n\n{}", msg.into(), crate::args::HELP),
        code: 2,
    }
}

/// Parses the words after `master`. `Ok(None)` means help.
pub fn parse_master(args: &[String]) -> Result<Option<MasterArgs>, String> {
    let mut a = MasterArgs {
        dir: PathBuf::new(),
        output: None,
        iso_level: 2,
        joliet: false,
        rock_ridge: false,
        udf: None,
        bridge: false,
        volume_id: None,
        publisher: None,
        preparer: None,
        application: None,
        time: TimePolicy::Now,
        normalize_ownership: false,
        boot_bios: Vec::new(),
        boot_efi: Vec::new(),
        boot_info_table: false,
        boot_load_size: None,
        hybrid: None,
        mbr_code: None,
        scan: ScanFlags::default(),
        oversize: Oversize::Error,
        cue: false,
        force: false,
        json: false,
        dry_run: false,
    };
    let (mut date, mut sde) = (false, false);
    let pos = crate::convert::scan("master", args, |f, value| {
        match f {
            "-o" | "--output" => a.output = Some(value()?.into()),
            "--iso-level" => {
                let v = value()?;
                a.iso_level = match v.as_str() {
                    "1" => 1,
                    "2" => 2,
                    "3" => 3,
                    _ => return Err(format!("--iso-level must be 1, 2 or 3, not '{v}'")),
                };
            }
            "-J" | "--joliet" => a.joliet = true,
            "-R" | "--rock-ridge" => a.rock_ridge = true,
            "--udf" => {
                let v = value()?;
                a.udf = Some(UdfRevision::parse(&v).ok_or_else(|| {
                    format!("unknown --udf '{v}' (expected 1.02, 2.01, 2.50 or 2.60)")
                })?);
            }
            "--bridge" => a.bridge = true,
            "--volid" => a.volume_id = Some(value()?),
            "--publisher" => a.publisher = Some(value()?),
            "--preparer" => a.preparer = Some(value()?),
            "--application" => a.application = Some(value()?),
            "--date" => {
                a.time = TimePolicy::Fixed(Time::parse(&value()?)?);
                date = true;
            }
            "--source-date-epoch" => {
                a.time = TimePolicy::SourceDateEpoch;
                sde = true;
            }
            "--normalize-ownership" => a.normalize_ownership = true,
            "--boot-bios" => a.boot_bios.push(value()?.into()),
            "--boot-efi" => a.boot_efi.push(value()?.into()),
            "--boot-info-table" => a.boot_info_table = true,
            "--boot-load-size" => {
                let v = value()?;
                let n: u16 = v
                    .parse()
                    .ok()
                    .filter(|&n| n > 0)
                    .ok_or_else(|| format!("--boot-load-size must be 1..65535, not '{v}'"))?;
                a.boot_load_size = Some(n);
            }
            "--hybrid" => {
                let v = value()?;
                a.hybrid = Some(match v.as_str() {
                    "mbr" => PartitionScheme::Mbr,
                    "gpt" => PartitionScheme::Gpt,
                    _ => return Err(format!("unknown --hybrid '{v}' (expected mbr or gpt)")),
                });
            }
            "--mbr-code" => a.mbr_code = Some(value()?.into()),
            "--follow-symlinks" => a.scan.follow_symlinks = true,
            "--no-hidden" => a.scan.no_hidden = true,
            "--include-special" => a.scan.include_special = true,
            "--max-file-size" => {
                a.scan.max_file_size = Some(crate::args::parse_u64("--max-file-size", &value()?)?)
            }
            "--oversize" => {
                let v = value()?;
                a.oversize = match v.as_str() {
                    "error" => Oversize::Error,
                    "skip" => Oversize::Skip,
                    "udf-only" => Oversize::UdfOnly,
                    _ => {
                        return Err(format!(
                            "unknown --oversize '{v}' (expected error, skip or udf-only)"
                        ))
                    }
                };
            }
            "--cue" => a.cue = true,
            "--force" => a.force = true,
            "--json" => a.json = true,
            "--dry-run" => a.dry_run = true,
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    let Some(pos) = pos else { return Ok(None) };
    a.dir = match pos.as_slice() {
        [d] => d.into(),
        [] => return Err("master: missing <DIR>".into()),
        _ => return Err("master: only one <DIR> may be given".into()),
    };
    if date && sde {
        return Err("master: --date and --source-date-epoch exclude each other".into());
    }
    if a.output.is_none() && !a.dry_run {
        return Err("master: missing -o <IMAGE> (or use --dry-run)".into());
    }
    if let Some(o) = &a.output {
        let is_cue = o.extension().is_some_and(|e| e.eq_ignore_ascii_case("cue"));
        if a.cue && !is_cue {
            return Err(
                "master: with --cue, -o names the .cue file (the .bin goes beside it)".into(),
            );
        }
        a.cue |= is_cue;
    }
    if a.bridge && a.udf.is_none() {
        a.udf = Some(UdfRevision::V102);
    }
    if a.udf.is_some() && !a.bridge {
        let iso_only = [
            (a.joliet, "--joliet"),
            (a.rock_ridge, "--rock-ridge"),
            (
                !a.boot_bios.is_empty() || !a.boot_efi.is_empty(),
                "--boot-*",
            ),
            (a.hybrid.is_some(), "--hybrid"),
        ];
        if let Some((_, f)) = iso_only.iter().find(|x| x.0) {
            return Err(format!(
                "master: {f} needs ISO 9660; add --bridge for an ISO 9660 + UDF image"
            ));
        }
    }
    if a.mbr_code.is_some() && a.hybrid.is_none() {
        return Err("master: --mbr-code needs --hybrid".into());
    }
    if (a.boot_info_table || a.boot_load_size.is_some()) && a.boot_bios.is_empty() {
        return Err("master: --boot-info-table and --boot-load-size need --boot-bios".into());
    }
    Ok(Some(a))
}

/// A boot image: a file of the tree when it lies in DIR, else an outside file
/// recorded hidden.
fn boot_image(dir: &Path, tree: &Tree, img: &Path) -> Result<BootImage, String> {
    let canon_dir = std::fs::canonicalize(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let candidates = [dir.join(img), img.to_path_buf()];
    for c in candidates.iter().filter(|c| c.exists()) {
        let canon = std::fs::canonicalize(c).map_err(|e| format!("{}: {e}", c.display()))?;
        if let Ok(rel) = canon.strip_prefix(&canon_dir) {
            let rel = rel.to_string_lossy().replace('\\', "/");
            if tree.get(&rel).is_some() {
                return Ok(BootImage::Tree(rel));
            }
        }
    }
    let md = std::fs::metadata(img).map_err(|e| format!("boot image {}: {e}", img.display()))?;
    if !md.is_file() {
        return Err(format!(
            "boot image {} is not a regular file",
            img.display()
        ));
    }
    Ok(BootImage::External {
        name: img
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "boot.img".into()),
        source: Source::Path(img.to_path_buf()),
    })
}

pub(crate) fn build(a: &MasterArgs) -> Result<(Plan, Vec<String>, &'static str), String> {
    let scan = Tree::from_dir(
        &a.dir,
        &ScanOptions {
            follow_symlinks: a.scan.follow_symlinks,
            exclude_hidden: a.scan.no_hidden,
            include_special: a.scan.include_special,
            max_file_size: a.scan.max_file_size,
        },
    )
    .map_err(|e| e.to_string())?;
    let mut tree = scan.tree;
    let (volume_time, time_source) = match a.time {
        TimePolicy::Fixed(t) => {
            tree.set_times(t);
            (t, "--date")
        }
        TimePolicy::SourceDateEpoch => {
            let t = Time::source_date_epoch()?
                .ok_or("--source-date-epoch: SOURCE_DATE_EPOCH is not set")?;
            tree.clamp_times(t);
            (t, "SOURCE_DATE_EPOCH")
        }
        TimePolicy::Now => (Time::now(), "current time"),
    };
    if a.normalize_ownership {
        tree.normalize_ownership();
    }
    let mut o = Options::new(volume_time);
    o.iso9660 = a.udf.is_none() || a.bridge;
    o.iso_level = a.iso_level;
    o.joliet = a.joliet;
    o.rock_ridge = a.rock_ridge;
    o.udf = a.udf;
    o.oversize = a.oversize;
    if let Some(v) = &a.volume_id {
        o.ids.volume = v.clone();
    } else if let Some(n) = std::fs::canonicalize(&a.dir)
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
    {
        o.ids.volume = n;
    }
    for (field, v) in [
        (&mut o.ids.publisher, &a.publisher),
        (&mut o.ids.preparer, &a.preparer),
        (&mut o.ids.application, &a.application),
    ] {
        if let Some(v) = v {
            field.clone_from(v);
        }
    }
    for img in &a.boot_bios {
        o.boot.push(BootEntry {
            image: boot_image(&a.dir, &tree, img)?,
            boot_info_table: a.boot_info_table,
            load_size: a.boot_load_size,
            ..BootEntry::bios("")
        });
    }
    for img in &a.boot_efi {
        o.boot.push(BootEntry {
            image: boot_image(&a.dir, &tree, img)?,
            ..BootEntry::efi("")
        });
    }
    if let Some(scheme) = a.hybrid {
        let mbr_code = match &a.mbr_code {
            Some(p) => {
                // A regular file of at most 512 bytes (its first 440 are used); a
                // device path is refused before it is opened.
                let b = crate::files::read_regular("MBR boot code file", p, 512)?;
                Some(b[..b.len().min(440)].to_vec())
            }
            None => None,
        };
        o.hybrid = Some(Hybrid { scheme, mbr_code });
    }
    let p = plan(&tree, &o).map_err(|e| e.to_string())?;
    Ok((p, scan.warnings, time_source))
}

fn human(n: u64) -> String {
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

fn render(s: &Summary, time_source: &str, outputs: &[PathBuf], dry_run: bool) -> String {
    let mut o = String::new();
    let _ = writeln!(o, "{:<16}{}", "File systems:", s.file_systems.join(", "));
    let _ = writeln!(o, "{:<16}{}", "Volume:", s.volume_id);
    let _ = writeln!(o, "{:<16}{} ({time_source})", "Volume time:", s.volume_time);
    let _ = writeln!(
        o,
        "{:<16}{} files, {} directories, {} symbolic links, {} special",
        "Contents:", s.files, s.directories, s.symlinks, s.special
    );
    let _ = writeln!(
        o,
        "{:<16}{} ({} bytes)",
        "File data:",
        human(s.data_bytes),
        s.data_bytes
    );
    let _ = writeln!(
        o,
        "{:<16}{} sectors of 2048 bytes = {} ({} bytes)",
        "Image size:",
        s.sectors,
        human(s.bytes),
        s.bytes
    );
    if s.renamed > 0 {
        let _ = writeln!(
            o,
            "{:<16}{} names shortened or changed",
            "Renamed:", s.renamed
        );
    }
    if s.relocated_dirs > 0 {
        let _ = writeln!(
            o,
            "{:<16}{} directories (Rock Ridge relocation)",
            "Relocated:", s.relocated_dirs
        );
    }
    if s.udf_embedded > 0 {
        let _ = writeln!(
            o,
            "{:<16}{} small files inside their UDF entries",
            "Embedded:", s.udf_embedded
        );
    }
    for b in &s.boot {
        let _ = writeln!(
            o,
            "{:<16}{:?} {} at sector {}, {} bytes, loads {} x 512 bytes{}",
            "Boot:",
            b.platform,
            b.image,
            b.sector,
            b.size,
            b.load_sectors,
            if b.boot_info_table {
                ", boot info table"
            } else {
                ""
            }
        );
    }
    let _ = writeln!(o, "Layout:");
    let _ = writeln!(o, "  {:>10} {:>10}  area", "sector", "sectors");
    for a in &s.areas {
        let _ = writeln!(o, "  {:>10} {:>10}  {}", a.first_sector, a.sectors, a.name);
    }
    for w in &s.warnings {
        let _ = writeln!(o, "WARNING: {w}");
    }
    if dry_run {
        let _ = writeln!(o, "Dry run: nothing written.");
    } else {
        for p in outputs {
            let _ = writeln!(o, "Wrote {}", p.display());
        }
    }
    o
}

#[derive(Serialize)]
struct Report<'a> {
    summary: &'a Summary,
    time_source: &'a str,
    dry_run: bool,
    outputs: Vec<String>,
    bytes_written: u64,
}

#[derive(Serialize)]
struct Envelope<'a> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    result: Report<'a>,
}

fn run_master(a: &MasterArgs) -> Done {
    let (p, scan_warnings, time_source) = match build(a) {
        Ok(x) => x,
        Err(e) => return Done::fail(e),
    };
    let mut summary = p.summary().clone();
    summary.warnings.splice(0..0, scan_warnings);
    let mut outputs = Vec::new();
    let mut bytes_written = 0;
    if !a.dry_run {
        let out = a.output.as_ref().expect("checked by the parser");
        let tty = !a.json && std::io::stderr().is_terminal();
        let mut last = u64::MAX;
        let mut progress = |x: Progress| {
            if !tty || x.total == 0 {
                return;
            }
            let pct = x.done * 100 / x.total;
            if pct != last {
                last = pct;
                eprint!(
                    "\rwriting: {pct:3}% ({} of {})",
                    human(x.done),
                    human(x.total)
                );
                if x.done == x.total {
                    eprintln!();
                }
            }
        };
        let r = if a.cue {
            p.write_cue(out, a.force, &mut progress)
        } else {
            p.write_iso(out, a.force, &mut progress)
        };
        match r {
            Ok(w) => {
                outputs = w.outputs;
                bytes_written = w.bytes;
            }
            Err(e) => return Done::fail(e.to_string()),
        }
    }
    if a.json {
        Done::ok(to_json(&Envelope {
            tool: TOOL,
            version: VERSION,
            command: "master",
            result: Report {
                summary: &summary,
                time_source,
                dry_run: a.dry_run,
                outputs: outputs.iter().map(|p| p.display().to_string()).collect(),
                bytes_written,
            },
        }))
    } else {
        Done::ok(render(&summary, time_source, &outputs, a.dry_run))
    }
}

/// Runs `master`.
pub fn master_cmd(args: &[String]) -> Done {
    match parse_master(args) {
        Ok(None) => Done::ok(crate::args::HELP.to_string()),
        Ok(Some(a)) => run_master(&a),
        Err(e) => usage(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;
    use drivesalvage_discfs::{analyze, BadRanges, DiscImage};

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parses_arguments() {
        let a = parse_master(&s(&[
            "dir",
            "-o",
            "x.iso",
            "--iso-level=3",
            "-J",
            "--rock-ridge",
            "--udf",
            "2.50",
            "--bridge",
            "--volid",
            "MY_DISC",
            "--date",
            "2024-01-02T03:04:05Z",
            "--boot-bios",
            "b.img",
            "--boot-info-table",
            "--boot-efi",
            "e.img",
            "--hybrid",
            "gpt",
            "--force",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(a.iso_level, 3);
        assert!(a.joliet && a.rock_ridge && a.bridge && a.force && a.boot_info_table);
        assert_eq!(a.udf, Some(UdfRevision::V250));
        assert_eq!(a.volume_id.as_deref(), Some("MY_DISC"));
        assert_eq!(a.time, TimePolicy::Fixed(Time::from_unix(1_704_164_645)));
        assert_eq!(a.hybrid, Some(PartitionScheme::Gpt));
        assert!(!a.cue);
        // --bridge alone means UDF 1.02; a .cue output means BIN/CUE.
        let a = parse_master(&s(&["d", "-o", "x.cue", "--bridge"]))
            .unwrap()
            .unwrap();
        assert_eq!(a.udf, Some(UdfRevision::V102));
        assert!(a.cue);
        assert_eq!(parse_master(&s(&["--help"])), Ok(None));
        let a = parse_master(&s(&["d", "--dry-run"])).unwrap().unwrap();
        assert!(a.dry_run && a.output.is_none());
        for (bad, msg) in [
            (&["d"][..], "missing -o"),
            (&["-o", "x"][..], "missing <DIR>"),
            (&["d", "e", "-o", "x"][..], "only one"),
            (&["d", "-o", "x", "--iso-level", "4"][..], "--iso-level"),
            (&["d", "-o", "x", "--udf", "3.0"][..], "--udf"),
            (&["d", "-o", "x", "--udf", "2.60", "-J"][..], "--bridge"),
            (&["d", "-o", "x.iso", "--cue"][..], ".cue"),
            (&["d", "-o", "x", "--date", "yesterday"][..], "RFC 3339"),
            (
                &["d", "-o", "x", "--date", "0", "--source-date-epoch"][..],
                "exclude",
            ),
            (&["d", "-o", "x", "--mbr-code", "m"][..], "--hybrid"),
            (&["d", "-o", "x", "--boot-info-table"][..], "--boot-bios"),
            (&["d", "-o", "x", "--burn"][..], "unknown option"),
        ] {
            let e = parse_master(&s(bad)).unwrap_err();
            assert!(e.contains(msg), "{bad:?}: {e}");
        }
    }

    fn source(t: &TempDir) -> PathBuf {
        let d = t.join("src");
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("a.txt"), b"hello").unwrap();
        std::fs::write(d.join("sub/b.bin"), vec![7u8; 70_000]).unwrap();
        std::fs::write(d.join("boot.img"), vec![0xEB; 4096]).unwrap();
        d
    }

    fn run(v: &[&str]) -> Done {
        master_cmd(&s(v))
    }

    #[test]
    fn writes_reproducible_images_and_refuses_unsafe_outputs() {
        let t = TempDir::new("master");
        let src = source(&t);
        let srcs = src.to_str().unwrap();
        let out1 = t.join("one.iso");
        let out2 = t.join("two.iso");
        for out in [&out1, &out2] {
            let d = run(&[
                srcs,
                "-o",
                out.to_str().unwrap(),
                "-J",
                "-R",
                "--bridge",
                "--udf",
                "2.60",
                "--date",
                "2020-01-01T00:00:00Z",
                "--normalize-ownership",
                "--boot-bios",
                "boot.img",
                "--boot-info-table",
                "--hybrid",
                "mbr",
            ]);
            assert_eq!(d.code, 0, "{}", d.err);
            assert!(d.out.contains("Wrote"), "{}", d.out);
        }
        let a = std::fs::read(&out1).unwrap();
        assert!(
            a == std::fs::read(&out2).unwrap(),
            "--date output is reproducible"
        );
        let mut img =
            DiscImage::new(std::fs::File::open(&out1).unwrap(), 0, BadRanges::new()).unwrap();
        let r = analyze(&mut img);
        let paths: Vec<&str> = r.entries.iter().map(|e| e.path.as_str()).collect();
        for p in ["/a.txt", "/sub", "/sub/b.bin", "/boot.img"] {
            assert!(paths.contains(&p), "{paths:?}");
        }
        assert_eq!(r.cross_check.unwrap().mismatches.len(), 0);

        // Existing output: refused without --force, untouched.
        let d = run(&[srcs, "-o", out1.to_str().unwrap()]);
        assert_eq!(d.code, 1);
        assert!(std::fs::read(&out1).unwrap() == a);
        // Inside the source tree: refused, nothing created.
        let inside = src.join("x.iso");
        let d = run(&[srcs, "-o", inside.to_str().unwrap(), "--force"]);
        assert_eq!(d.code, 1);
        assert!(d.err.contains("inside the source tree"), "{}", d.err);
        assert!(!inside.exists());
        // --mbr-code must be a small regular file: a device node is refused.
        let out3 = t.join("three.iso");
        let d = run(&[
            srcs,
            "-o",
            out3.to_str().unwrap(),
            "--hybrid",
            "mbr",
            "--mbr-code",
            "/dev/null",
        ]);
        assert_eq!(d.code, 1, "{}", d.out);
        assert!(d.err.contains("not a regular file"), "{}", d.err);
        assert!(!out3.exists());
    }

    #[test]
    fn dry_run_json_and_cue() {
        let t = TempDir::new("master-dry");
        let src = source(&t);
        let srcs = src.to_str().unwrap();
        let out = t.join("never.iso");
        let d = run(&[
            srcs,
            "-o",
            out.to_str().unwrap(),
            "--dry-run",
            "--json",
            "--udf",
            "2.50",
        ]);
        assert_eq!(d.code, 0, "{}", d.err);
        assert!(!out.exists());
        let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(v["command"], "master");
        assert_eq!(v["result"]["dry_run"], true);
        assert_eq!(v["result"]["summary"]["files"], 3);
        assert_eq!(v["result"]["summary"]["file_systems"][0], "UDF 2.50");
        let d = run(&[srcs, "--dry-run"]);
        assert!(
            d.out.contains("Layout:") && d.out.contains("Dry run"),
            "{}",
            d.out
        );

        let cue = t.join("disc.cue");
        let d = run(&[srcs, "-o", cue.to_str().unwrap(), "-R"]);
        assert_eq!(d.code, 0, "{}", d.err);
        assert!(cue.exists() && t.join("disc.bin").exists());
        let bin = std::fs::metadata(t.join("disc.bin")).unwrap().len();
        assert_eq!(bin % 2352, 0);
    }
}
