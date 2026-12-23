// SPDX-License-Identifier: GPL-3.0-or-later
//! Salvage: how much of every damaged file of a disc image is still usable
//! (decoded photo rows, playable audio frames), a preview of what decodes
//! and a shortened copy that ordinary programs open; optionally PhotoRec
//! carves the whole image (docs/SALVAGE.md). The image and its map are only
//! read; everything goes into a new output folder.
//!
//! Provenance: original code over `drivesalvage::salvage::salvage`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use drivesalvage::salvage::{
    self as engine, PhotorecMode, PhotorecOutcome, Progress, SalvageOptions, SalvageReport,
};
use serde_json::json;

use crate::{human, jobs, Result, Update};

/// What to salvage.
#[derive(Debug, Clone)]
pub struct Options {
    pub image: PathBuf,
    /// The rescue or backup map; without one every sector counts as read.
    pub map: Option<PathBuf>,
    /// A new or empty folder.
    pub out: PathBuf,
    /// Also preview intact photos and media files.
    pub all: bool,
    /// Carve the whole image with PhotoRec when it is installed.
    pub photorec: bool,
}

/// Whether PhotoRec (package testdisk) is on PATH.
pub fn photorec_installed() -> bool {
    drivesalvage_salvage::photorec::find().is_some()
}

/// `NAME-salvage` next to the image, numbered when that exists and is not
/// empty.
pub fn default_out(image: &Path) -> PathBuf {
    let dir = image.parent().unwrap_or(Path::new("."));
    let stem = image
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "image".into());
    let free = |p: &Path| {
        !p.exists()
            || fs::read_dir(p)
                .map(|mut d| d.next().is_none())
                .unwrap_or(false)
    };
    let mut p = dir.join(format!("{stem}-salvage"));
    let mut n = 2;
    while !free(&p) {
        p = dir.join(format!("{stem}-salvage-{n}"));
        n += 1;
    }
    p
}

/// One analysed file, for the results list.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    /// Path on the disc.
    pub path: String,
    pub damaged: bool,
    /// What is usable, in words.
    pub summary: String,
    /// Share of the file that decoded, when the format is known.
    pub percent: Option<f64>,
    pub preview: Option<PathBuf>,
    pub partial: Option<PathBuf>,
    pub error: Option<String>,
}

/// The rows of a report: damaged files first, worst first.
pub fn rows(r: &SalvageReport) -> Vec<Row> {
    let mut v: Vec<Row> = r
        .files
        .iter()
        .map(|f| {
            let a = f.analysis.as_ref();
            let mut summary = a.map(|a| a.summary.clone()).unwrap_or_default();
            if summary.is_empty() {
                summary = if f.status == "damaged" {
                    format!("{} unreadable bytes", f.bad_bytes)
                } else {
                    "Intact".into()
                };
            }
            Row {
                path: f.path.clone(),
                damaged: f.status == "damaged",
                summary,
                percent: a.and_then(|a| a.usable.as_ref()).map(|u| u.percent),
                preview: f.preview.as_ref().map(PathBuf::from),
                partial: f.partial.as_ref().map(PathBuf::from),
                error: f.error.clone(),
            }
        })
        .collect();
    v.sort_by(|a, b| {
        b.damaged
            .cmp(&a.damaged)
            .then(
                a.percent
                    .unwrap_or(-1.0)
                    .total_cmp(&b.percent.unwrap_or(-1.0)),
            )
            .then(a.path.cmp(&b.path))
    });
    v
}

/// PhotoRec's part in words, and the folder it carved into.
pub fn photorec_text(o: &PhotorecOutcome) -> (String, Option<PathBuf>) {
    match o {
        PhotorecOutcome::Off => ("PhotoRec was not run".into(), None),
        PhotorecOutcome::NotInstalled => (
            "PhotoRec is not installed (package testdisk); only the file system was used".into(),
            None,
        ),
        PhotorecOutcome::Skipped => ("PhotoRec was not run (stopped before)".into(), None),
        PhotorecOutcome::Failed { error } => (format!("PhotoRec failed: {error}"), None),
        PhotorecOutcome::Ran(p) => {
            let kinds: Vec<String> = p
                .by_extension
                .iter()
                .take(6)
                .map(|e| format!("{} {}", e.files, e.extension))
                .collect();
            let mut s = format!(
                "PhotoRec carved {} file{} ({})",
                p.files,
                if p.files == 1 { "" } else { "s" },
                human::bytes(p.bytes)
            );
            if !kinds.is_empty() {
                s.push_str(&format!(": {}", kinds.join(", ")));
            }
            if p.timed_out {
                s.push_str("; stopped at the time limit");
            } else if p.cancelled {
                s.push_str("; stopped");
            }
            s.push_str(". Carved files from damaged areas can be corrupt.");
            (s, Some(PathBuf::from(&p.directory)))
        }
    }
}

/// The verdict: whether nothing was lost, and one line for people.
pub fn verdict(r: &SalvageReport) -> (bool, String) {
    let plural = |n: u64, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    if r.cancelled {
        return (
            false,
            format!(
                "Stopped after {}; what was saved so far is in the folder",
                plural(r.analysed, "file", "files")
            ),
        );
    }
    if r.damaged_files == 0 {
        return (
            true,
            "No damaged files: every file on the disc is intact".into(),
        );
    }
    let mut s = format!(
        "{}: {} and {} saved",
        plural(r.damaged_files, "damaged file", "damaged files"),
        plural(
            r.partials,
            "shortened usable copy",
            "shortened usable copies"
        ),
        plural(r.previews, "preview", "previews"),
    );
    if !r.errors.is_empty() {
        s.push_str(&format!(
            " · {}",
            plural(r.errors.len() as u64, "problem", "problems")
        ));
    }
    (false, s)
}

/// What a salvage job returns.
#[derive(Debug, Clone)]
pub struct Salvaged {
    /// No damaged files and no problems.
    pub ok: bool,
    /// Stopped by the user.
    pub cancelled: bool,
    pub verdict: String,
    pub out: PathBuf,
    pub rows: Vec<Row>,
    pub photorec: String,
    /// PhotoRec's output folder, when it ran.
    pub carved: Option<PathBuf>,
    pub errors: Vec<String>,
}

/// Run the salvage as a job (work log in the app's state folder; the output
/// folder holds only the results).
pub fn run(o: &Options, stop: &AtomicBool, update: &mut dyn FnMut(Update)) -> Result<Salvaged> {
    let folder = jobs::state_job_folder("salvage")?;
    let label = o
        .image
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    jobs::run(
        "salvage",
        &label,
        &folder,
        json!({"image": o.image, "map": o.map, "out": o.out, "all": o.all, "photorec": o.photorec}),
        stop,
        update,
        |c| {
            let mut so = SalvageOptions::new(o.image.clone(), o.map.clone(), o.out.clone());
            so.all = o.all;
            so.photorec = if o.photorec {
                PhotorecMode::Auto
            } else {
                PhotorecMode::Off
            };
            let mut argv: Vec<String> = vec![
                "disc".into(),
                "salvage".into(),
                o.image.to_string_lossy().into_owned(),
            ];
            if let Some(m) = &o.map {
                argv.extend(["--map".into(), m.to_string_lossy().into_owned()]);
            }
            argv.extend(["-o".into(), o.out.to_string_lossy().into_owned()]);
            if o.all {
                argv.push("--all".into());
            }
            if !o.photorec {
                argv.push("--no-photorec".into());
            }
            let t = c.step("Salvage damaged files", &argv)?;
            let r = {
                let up = &mut *c.update;
                let mut on = |p: Progress| {
                    up(match p {
                        Progress::Listed { files } => Update::Fraction(
                            Some(0.0),
                            format!(
                                "{files} file{} to analyse",
                                if files == 1 { "" } else { "s" }
                            ),
                        ),
                        Progress::File {
                            index,
                            total,
                            path,
                            bytes,
                        } => Update::Fraction(
                            Some(index.saturating_sub(1) as f64 / total.max(1) as f64),
                            format!("{index} of {total}: {path} ({})", human::bytes(bytes)),
                        ),
                        Progress::Photorec { elapsed_s } => Update::Fraction(
                            None,
                            format!("PhotoRec is carving the whole image… {elapsed_s:.0} s"),
                        ),
                    })
                };
                engine::salvage(&so, &mut on, c.stop)?
            };
            // The same report file as `disc salvage` writes.
            let env = json!({
                "tool": "drivesalvage",
                "version": env!("CARGO_PKG_VERSION"),
                "command": "disc salvage",
                "image": o.image,
                "mapfile": o.map,
                "offset": 0,
                "report": &r,
            });
            let text = serde_json::to_string_pretty(&env).map_err(|e| e.to_string())? + "\n";
            fs::create_dir_all(&o.out).map_err(|e| e.to_string())?;
            fs::write(o.out.join("salvage-report.json"), text).map_err(|e| e.to_string())?;
            c.end(
                "Salvage damaged files",
                t,
                &json!({"damaged_files": r.damaged_files, "analysed": r.analysed,
                        "previews": r.previews, "partials": r.partials,
                        "cancelled": r.cancelled, "errors": r.errors}),
            )?;
            let (ok, verdict) = verdict(&r);
            let (photorec, carved) = photorec_text(&r.photorec);
            Ok(Salvaged {
                ok: ok && r.errors.is_empty(),
                cancelled: r.cancelled,
                verdict,
                out: o.out.clone(),
                rows: rows(&r),
                photorec,
                carved,
                errors: r.errors.clone(),
            })
        },
        |s| s.verdict.clone(),
    )
}

/// Repair one damaged or cut-off media file (`drivesalvage salvage FILE`):
/// MP4/MOV (with an optional reference recording), WAV, AIFF, MPEG-TS, AVI
/// or a photo. Writes the repaired copy to `o.out` and returns the report
/// (docs/SALVAGE.md, "One file").
pub fn repair_file(
    o: &drivesalvage::salvage_file::FileOptions,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<drivesalvage::salvage_file::FileReport> {
    use drivesalvage::salvage_file::{salvage_file, Progress as P};
    let mut on = |p: P| {
        update(match p {
            P::Analysing { bytes } => {
                Update::Fraction(None, format!("Reading the file ({})", human::bytes(bytes)))
            }
            P::Writing { done, total } => Update::Fraction(
                Some(done as f64 / total.max(1) as f64),
                format!("Writing the repaired copy ({})", human::bytes(total)),
            ),
            P::Verifying { elapsed_s } => Update::Fraction(
                None,
                format!("Checking the copy with FFmpeg… {elapsed_s:.0} s"),
            ),
        })
    };
    salvage_file(o, &mut on, stop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use drivesalvage_master::{plan, Options as IsoOptions, ScanOptions, Time, Tree};
    use drivesalvage_salvage::testkit::{jpeg_encode, JpegSpec};

    #[test]
    fn a_damaged_photo_is_partly_saved() {
        let tmp = std::env::temp_dir().join(format!("ds-ui-salvage-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("source/DCIM")).unwrap();
        let (w, h) = (256usize, 256usize);
        let rgb: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let (x, y) = (i % w, i / w);
                [
                    (x * 255 / w) as u8,
                    (y * 255 / h) as u8,
                    ((x ^ y) & 0xff) as u8,
                ]
            })
            .collect();
        let jpg = jpeg_encode(w, h, &rgb, &JpegSpec::color420());
        assert!(jpg.len() > 3 * 2048, "{}", jpg.len());
        fs::write(tmp.join("source/DCIM/photo.jpg"), &jpg).unwrap();
        fs::write(tmp.join("source/notes.txt"), "intact").unwrap();
        let mut tree = Tree::from_dir(&tmp.join("source"), &ScanOptions::default())
            .unwrap()
            .tree;
        let time = Time::parse("2024-01-01T00:00:00Z").unwrap();
        tree.set_times(time);
        let image = tmp.join("disc.iso");
        plan(&tree, &IsoOptions::new(time))
            .unwrap()
            .write_iso(&image, false, &mut |_| {})
            .unwrap();
        // The photo's last full sector is unreadable.
        let bytes = fs::read(&image).unwrap();
        let start = bytes
            .windows(64)
            .position(|x| x == &jpg[..64])
            .expect("photo in the image") as u64;
        assert_eq!(start % 2048, 0);
        let bad = start + (jpg.len() as u64 / 2048 - 1) * 2048;
        let size = bytes.len() as u64;
        let map = tmp.join("disc.map");
        fs::write(
            &map,
            format!(
                "0x0 +\n0x0 {bad:#x} +\n{bad:#x} 0x800 -\n{:#x} {:#x} +\n",
                bad + 2048,
                size - bad - 2048
            ),
        )
        .unwrap();
        assert_eq!(default_out(&image), tmp.join("disc-salvage"));
        let o = Options {
            image: image.clone(),
            map: Some(map),
            out: default_out(&image),
            all: false,
            photorec: false,
        };
        let mut steps = 0;
        let s = run(&o, &AtomicBool::new(false), &mut |u| {
            if matches!(u, Update::Fraction(..)) {
                steps += 1;
            }
        })
        .unwrap();
        assert!(steps >= 2);
        assert!(!s.ok);
        assert!(
            s.verdict
                .starts_with("1 damaged file: 1 shortened usable copy"),
            "{}",
            s.verdict
        );
        assert_eq!(s.rows.len(), 1);
        let r = &s.rows[0];
        // Plain ISO 9660 names (no Joliet on this test disc).
        assert!(r.path.eq_ignore_ascii_case("/DCIM/photo.jpg"), "{}", r.path);
        assert!(r.damaged);
        let pct = r.percent.unwrap();
        assert!(pct > 50.0 && pct < 100.0, "{pct}");
        assert!(r.partial.as_ref().unwrap().is_file());
        assert!(r.preview.as_ref().unwrap().is_file());
        assert_eq!(s.photorec, "PhotoRec was not run");
        assert!(o.out.join("salvage-report.json").is_file());
        // The folder is taken now: the next default is numbered.
        assert_eq!(default_out(&image), tmp.join("disc-salvage-2"));
        fs::remove_dir_all(tmp).unwrap();
    }
}
