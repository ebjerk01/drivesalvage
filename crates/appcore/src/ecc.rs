// SPDX-License-Identifier: GPL-3.0-or-later
//! Error-correction data for images (`drivesalvage ecc`), as jobs of the app:
//! create a sidecar `.ecc` file, augment an image for burning, verify,
//! repair to a new file, and repair a recovery project's unreadable sectors.
//! Every command works on files only and opens no device.
//!
//! Provenance: original code over `drivesalvage::api::ecc`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};

use crate::jobs::{self, Ctx};
use crate::{Result, Update};

/// Redundancy choices: (argument, title, explanation).
pub const REDUNDANCY: [(&str, &str, &str); 3] = [
    (
        "low",
        "Low (6.7 % extra)",
        "Repairs damage covering up to 6.3 % of the image",
    ),
    (
        "normal",
        "Normal (14.3 % extra)",
        "Repairs damage covering up to 12.5 % of the image (recommended)",
    ),
    (
        "high",
        "High (33.5 % extra)",
        "Repairs damage covering up to 25 % of the image",
    ),
];

/// Media an image can be augmented for: (argument, title).
pub fn media() -> Vec<(&'static str, &'static str)> {
    drivesalvage_ecc::MEDIA
        .iter()
        .map(|(name, _, title)| (*name, *title))
        .collect()
}

/// `IMAGE.ecc`, the default sidecar name.
pub fn default_ecc_path(image: &Path) -> PathBuf {
    let mut s = image.as_os_str().to_os_string();
    s.push(".ecc");
    PathBuf::from(s)
}

/// The sidecar next to an image, when there is one.
pub fn find_ecc(image: &Path) -> Option<PathBuf> {
    let p = default_ecc_path(image);
    p.is_file().then_some(p)
}

/// What an ECC job reports.
#[derive(Debug, Clone)]
pub struct Report {
    /// Good, repaired, created or nothing to do.
    pub ok: bool,
    /// One line for the user.
    pub verdict: String,
    /// A few lines more.
    pub details: String,
    /// The written file (create, augment, repair).
    pub output: Option<PathBuf>,
    /// The command's JSON result.
    pub result: Value,
}

fn phase_title(p: &str) -> &'static str {
    match p {
        "digest" => "Checksumming",
        "encode" => "Computing error-correction data",
        "scan" => "Checking blocks",
        "scan-ecc" => "Checking the error-correction data",
        "repair" => "Repairing",
        "copy" => "Copying",
        "write" => "Writing",
        "view" => "Reading the data track",
        _ => "Working",
    }
}

/// Run `ecc ARGV --json` as a step, with live progress and cancel. Returns
/// the exit code and the result object.
pub fn run_step(ctx: &mut Ctx<'_>, name: &str, argv: &[String]) -> Result<(u8, Value)> {
    let mut a = vec!["ecc".to_owned()];
    a.extend_from_slice(argv);
    a.push("--json".into());
    let t = ctx.step(name, &a)?;
    let latest: Mutex<Option<(&'static str, u64, u64)>> = Mutex::new(None);
    let progress = |p: &drivesalvage_ecc::Progress| {
        if let Ok(mut l) = latest.lock() {
            *l = Some((p.phase, p.done, p.total));
        }
    };
    let finished = AtomicBool::new(false);
    let stop = ctx.stop;
    let d = std::thread::scope(|s| {
        let h = s.spawn(|| {
            let d = drivesalvage::api::ecc(&a[1..], stop, &progress);
            finished.store(true, Ordering::Relaxed);
            d
        });
        while !finished.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(150));
            let now = latest.lock().ok().and_then(|l| *l);
            if let Some((phase, done, total)) = now {
                let f = if total == 0 {
                    1.0
                } else {
                    done as f64 / total as f64
                };
                (ctx.update)(Update::Fraction(Some(f), phase_title(phase).into()));
            }
        }
        h.join()
            .unwrap_or_else(|_| drivesalvage::Done::fail("internal error"))
    });
    if d.out.trim().is_empty() {
        let msg = if d.err.is_empty() {
            "no output".to_owned()
        } else {
            d.err.trim().to_owned()
        };
        ctx.log("error", json!({"step": name, "error": msg, "code": d.code}))?;
        return Err(if ctx.cancelled() {
            "Cancelled".into()
        } else {
            msg
        });
    }
    let v: Value = serde_json::from_str(&d.out).map_err(|e| format!("{e}: {}", d.err))?;
    let r = v["result"].clone();
    ctx.end(name, t, &json!({"code": d.code, "result": r}))?;
    Ok((d.code, r))
}

fn mb(b: u64) -> String {
    crate::human::bytes(b)
}

/// Human summary of `ecc create` / `ecc augment`.
pub fn describe_create(r: &Value) -> (String, String) {
    let p = &r["params"];
    let roots = p["parity_layers"].as_u64().unwrap_or(0);
    let layer = p["layer_blocks"].as_u64().unwrap_or(0);
    let bs = p["block_size"].as_u64().unwrap_or(2048);
    let pct = r["redundancy_percent"].as_f64().unwrap_or(0.0);
    let verdict = format!(
        "Error-correction data saved ({pct:.1} % extra; repairs a scratch of up to {})",
        mb(roots * layer * bs)
    );
    let details = format!(
        "File: {}\nProtects: {}\nRedundancy: {roots} roots, {pct:.1} %\nSize: {}",
        r["output"].as_str().unwrap_or("?"),
        mb(p["data_bytes"].as_u64().unwrap_or(0)),
        mb(r["ecc_bytes"].as_u64().unwrap_or(0)),
    );
    (verdict, details)
}

/// Human summary of an `ecc verify` result (also the `before` of a repair).
pub fn describe_verify(r: &Value) -> (String, String) {
    let d = &r["data"];
    let n = |k: &str| d[k].as_u64().unwrap_or(0);
    let bad = n("damaged") + n("missing") + n("unread");
    let blocks = n("blocks");
    let status = r["status"].as_str().unwrap_or("unknown");
    let verdict = match status {
        "good" => format!("Every block checks out ({blocks} blocks)"),
        "repairable" => format!("{bad} of {blocks} blocks damaged; all can be repaired"),
        "partly-repairable" => format!(
            "{bad} of {blocks} blocks damaged; {} can be repaired",
            r["repairable_blocks"].as_u64().unwrap_or(0)
        ),
        "unrepairable" => format!("{bad} of {blocks} blocks damaged; too many to repair"),
        "unverified" => "Some blocks cannot be checked (their checksums are lost)".into(),
        "digest-mismatch" => {
            "Every block checks out, but the image differs from the one protected".into()
        }
        s => format!("Result: {}", s.replace('-', " ")),
    };
    let mut details = format!(
        "Image: {}\nECC data: {}\nBlocks: {} good of {blocks}",
        r["image"].as_str().unwrap_or("?"),
        r["ecc"].as_str().unwrap_or("?"),
        n("good"),
    );
    if bad > 0 {
        details.push_str(&format!(
            "\nDamaged: {} checksum errors, {} missing (image too short), {} unread (map)",
            n("damaged"),
            n("missing"),
            n("unread")
        ));
    }
    (verdict, details)
}

/// Human summary of an `ecc repair` result.
pub fn describe_repair(r: &Value) -> (String, String) {
    // drivesalvage ECC reports count blocks; dvdisaster ones sectors.
    let fixed = r["repaired_blocks"]
        .as_u64()
        .or(r["repaired"].as_u64())
        .unwrap_or(0);
    let left = r["unrepaired_blocks"]
        .as_u64()
        .or(r["unrepaired"].as_u64())
        .unwrap_or(0);
    let verdict = match r["status"].as_str().unwrap_or("") {
        "nothing-to-do" => "Nothing to repair: every block checks out".to_owned(),
        "repaired" => format!("Repaired {fixed} blocks; the image checks out"),
        "partly-repaired" => format!("Repaired {fixed} blocks; {left} could not be repaired"),
        "failed" => format!("Could not repair the {left} damaged blocks"),
        s => format!("Result: {}", s.replace('-', " ")),
    };
    let (_, before) = describe_verify(&r["before"]);
    let mut details = format!("{before}\nOutput: {}", r["output"].as_str().unwrap_or("?"));
    if let Some(ok) = r["digest_ok"].as_bool() {
        details.push_str(if ok {
            "\nImage digest: matches the protected image"
        } else {
            "\nImage digest: DOES NOT match"
        });
    }
    (verdict, details)
}

fn report(
    code: u8,
    r: Value,
    (verdict, details): (String, String),
    output: Option<PathBuf>,
) -> Report {
    Report {
        ok: code == 0,
        verdict,
        details,
        output,
        result: r,
    }
}

fn s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// The job folder for an ECC job (in the state directory: ECC jobs write
/// next to the image, not into a folder of their own).
fn folder(kind: &str) -> Result<PathBuf> {
    jobs::state_job_folder(kind)
}

fn job<T>(
    kind: &str,
    label: &str,
    start: Value,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
    body: impl FnOnce(&mut Ctx<'_>) -> Result<T>,
    verdict: impl Fn(&T) -> String,
) -> Result<T> {
    let f = folder(kind)?;
    jobs::run(kind, label, &f, start, stop, update, body, verdict)
}

fn label(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `ecc create IMAGE -o OUT --redundancy R`.
pub fn create(
    image: &Path,
    out: &Path,
    redundancy: &str,
    force: bool,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<Report> {
    let mut a = vec![
        "create".into(),
        s(image),
        "-o".into(),
        s(out),
        "--redundancy".into(),
        redundancy.into(),
    ];
    if force {
        a.push("--force".into());
    }
    job(
        "ecc-create",
        &label(image),
        json!({"image": image, "output": out, "redundancy": redundancy}),
        stop,
        update,
        |c| {
            let (code, r) = run_step(c, "Create error-correction data", &a)?;
            Ok(report(
                code,
                r.clone(),
                describe_create(&r),
                Some(out.to_owned()),
            ))
        },
        |r| r.verdict.clone(),
    )
}

/// `ecc augment IMAGE -o OUT --medium M`.
pub fn augment(
    image: &Path,
    out: &Path,
    medium: &str,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<Report> {
    let a = vec![
        "augment".into(),
        s(image),
        "-o".into(),
        s(out),
        "--medium".into(),
        medium.into(),
    ];
    job(
        "ecc-augment",
        &label(image),
        json!({"image": image, "output": out, "medium": medium}),
        stop,
        update,
        |c| {
            let (code, r) = run_step(c, "Augment image", &a)?;
            let (_, details) = describe_create(&r);
            let roots = r["params"]["parity_layers"].as_u64().unwrap_or(0);
            let verdict = format!(
                "Image with built-in error correction saved ({roots} roots, {:.1} % extra); burn it as is",
                r["redundancy_percent"].as_f64().unwrap_or(0.0)
            );
            Ok(report(
                code,
                r.clone(),
                (verdict, details),
                Some(out.to_owned()),
            ))
        },
        |r| r.verdict.clone(),
    )
}

/// `ecc verify IMAGE [--ecc E] [--map M]`.
pub fn verify(
    image: &Path,
    ecc: Option<&Path>,
    map: Option<&Path>,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<Report> {
    let mut a = vec!["verify".into(), s(image)];
    if let Some(e) = ecc {
        a.extend(["--ecc".into(), s(e)]);
    }
    if let Some(m) = map {
        a.extend(["--map".into(), s(m)]);
    }
    job(
        "ecc-verify",
        &label(image),
        json!({"image": image, "ecc": ecc, "map": map}),
        stop,
        update,
        |c| {
            let (code, r) = run_step(c, "Verify with error-correction data", &a)?;
            Ok(report(code, r.clone(), describe_verify(&r), None))
        },
        |r| r.verdict.clone(),
    )
}

/// `ecc repair IMAGE [--ecc E] [--map M] -o OUT`: the image is not changed.
pub fn repair(
    image: &Path,
    ecc: Option<&Path>,
    map: Option<&Path>,
    out: &Path,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<Report> {
    let mut a = vec!["repair".into(), s(image), "-o".into(), s(out)];
    if let Some(e) = ecc {
        a.extend(["--ecc".into(), s(e)]);
    }
    if let Some(m) = map {
        a.extend(["--map".into(), s(m)]);
    }
    job(
        "ecc-repair",
        &label(image),
        json!({"image": image, "ecc": ecc, "map": map, "output": out}),
        stop,
        update,
        |c| {
            let (code, r) = run_step(c, "Repair with error-correction data", &a)?;
            Ok(report(
                code,
                r.clone(),
                describe_repair(&r),
                Some(out.to_owned()),
            ))
        },
        |r| r.verdict.clone(),
    )
}

/// `ecc repair --project DIR.dsr [--ecc E]`: fills the project's unreadable
/// sectors from the ECC data as a new pass (re-export the project after).
/// Logged in the project's job folder.
pub fn repair_project_in(ctx: &mut Ctx<'_>, project: &Path, ecc: Option<&Path>) -> Result<Report> {
    let mut a = vec!["repair".into(), "--project".into(), s(project)];
    if let Some(e) = ecc {
        a.extend(["--ecc".into(), s(e)]);
    }
    let (code, r) = run_step(ctx, "Repair project with error-correction data", &a)?;
    let (mut verdict, details) = describe_repair(&r["repair"]);
    if let Some(n) = r["project"]["derived"]["recovered"].as_u64() {
        verdict = format!("{n} unreadable sectors rebuilt from the error-correction data");
    }
    // Raw CD projects: the data track that holds the error-correction data.
    if let Some(t) = r["project"]["track"]["track"].as_u64() {
        verdict.push_str(&format!(" (data track {t})"));
    }
    if let Some(n) = r["project"]["note"].as_str() {
        verdict.push_str(&format!(" ({n})"));
    }
    Ok(report(code, r, (verdict, details), None))
}

/// [`repair_project_in`] as a job of its own, logged in the project's job
/// folder.
pub fn repair_project(
    project: &Path,
    ecc: Option<&Path>,
    stop: &AtomicBool,
    update: &mut dyn FnMut(Update),
) -> Result<Report> {
    let folder = project.parent().unwrap_or(project).to_owned();
    jobs::run(
        "ecc-repair-project",
        &label(&folder),
        &folder,
        json!({"project": project, "ecc": ecc}),
        stop,
        update,
        |c| repair_project_in(c, project, ecc),
        |r| r.verdict.clone(),
    )
}

/// The file name of a sibling of `image`: `STEM-SUFFIX.EXT` (`.iso` when
/// the image has no extension).
pub fn sibling(image: &Path, suffix: &str) -> String {
    let stem = image
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "image".into());
    let ext = image
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_else(|| "iso".into());
    format!("{stem}-{suffix}.{ext}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ds-ui-ecc-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        // ECC jobs log into the state directory: keep it inside the test.
        d
    }

    #[test]
    fn create_verify_damage_and_repair_to_a_new_file() {
        let d = tmp("img");
        let image = d.join("disc.iso");
        let data: Vec<u8> = (0..2048u32 * 300)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        fs::write(&image, &data).unwrap();
        let stop = AtomicBool::new(false);
        let mut fractions = 0;
        let mut up = |u: Update| {
            if matches!(u, Update::Fraction(..)) {
                fractions += 1;
            }
        };
        let ecc = default_ecc_path(&image);
        let c = create(&image, &ecc, "normal", false, &stop, &mut up).unwrap();
        assert!(c.ok, "{}", c.verdict);
        assert!(
            c.verdict.starts_with("Error-correction data saved"),
            "{}",
            c.verdict
        );
        assert_eq!(find_ecc(&image), Some(ecc.clone()));
        // Never replaced without asking.
        assert!(create(&image, &ecc, "normal", false, &stop, &mut |_| {}).is_err());
        let v = verify(&image, Some(&ecc), None, &stop, &mut |_| {}).unwrap();
        assert!(
            v.ok && v.verdict.starts_with("Every block checks out"),
            "{}",
            v.verdict
        );
        // A scratch: 10 blocks of garbage, and 3 more the map says are unread.
        let bad = d.join("bad.iso");
        let mut b = data.clone();
        for x in &mut b[2048 * 50..2048 * 60] {
            *x ^= 0x5a;
        }
        fs::write(&bad, &b).unwrap();
        let map = d.join("bad.map");
        fs::write(
            &map,
            format!(
                "0x0 +\n0x0 {:#x} +\n{:#x} {:#x} -\n{:#x} {:#x} +\n",
                2048 * 100,
                2048 * 100,
                2048 * 3,
                2048 * 103,
                2048 * 197
            ),
        )
        .unwrap();
        let v = verify(&bad, Some(&ecc), Some(&map), &stop, &mut |_| {}).unwrap();
        assert!(!v.ok);
        assert!(
            v.verdict
                .contains("13 of 300 blocks damaged; all can be repaired"),
            "{}",
            v.verdict
        );
        let fixed = d.join("fixed.iso");
        let r = repair(&bad, Some(&ecc), Some(&map), &fixed, &stop, &mut |_| {}).unwrap();
        assert!(r.ok, "{} {}", r.verdict, r.details);
        assert!(r.verdict.starts_with("Repaired 13 blocks"), "{}", r.verdict);
        assert_eq!(fs::read(&fixed).unwrap(), data);
        assert_eq!(fs::read(&bad).unwrap(), b, "the input stays as it was");
        // Cancel: no output left behind.
        let r = create(
            &image,
            &d.join("x.ecc"),
            "low",
            false,
            &AtomicBool::new(true),
            &mut |_| {},
        );
        assert!(r.is_err());
        assert!(!d.join("x.ecc").exists());
        // Augment for a CD.
        let aug = d.join("aug.iso");
        let a = augment(&image, &aug, "cd", &stop, &mut |_| {}).unwrap();
        assert!(a.ok && a.verdict.contains("burn it as is"), "{}", a.verdict);
        let v = verify(&aug, None, None, &stop, &mut |_| {}).unwrap();
        assert!(v.ok, "{}", v.verdict);
        assert!(fractions > 0 || c.ok);
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn hostile_reports_are_described_without_panic() {
        for v in [
            json!(null),
            json!({"status": 5}),
            json!({"params": "x", "data": []}),
        ] {
            let _ = describe_create(&v);
            let _ = describe_verify(&v);
            let _ = describe_repair(&v);
        }
        assert_eq!(REDUNDANCY.len(), 3);
        assert!(media().iter().any(|m| m.0 == "dvd"));
    }

    #[test]
    fn sibling_names() {
        assert_eq!(
            sibling(Path::new("/x/disc.iso"), "repaired"),
            "disc-repaired.iso"
        );
        assert_eq!(
            sibling(Path::new("/x/disc.bin"), "augmented"),
            "disc-augmented.bin"
        );
        assert_eq!(
            sibling(Path::new("/x/disc"), "repaired"),
            "disc-repaired.iso"
        );
    }
}
