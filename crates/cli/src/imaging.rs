// SPDX-License-Identifier: GPL-3.0-or-later
//! `image --dry-run`: build the ddrescue plan, run the safety pre-checks, print
//! both, and optionally append them to the case log. The real run is in
//! [`crate::image_run`].
//!
//! Provenance: original code over `drivesalvage-image` (written from the public GNU
//! ddrescue manual and the Linux ABI documentation).
//!
//! # Safety
//!
//! Nothing here runs ddrescue or any other program, and nothing opens the source,
//! the dest or any device. The pre-checks go through the [`Probe`] trait; the real
//! one ([`drivesalvage_image::LinuxProbe`]) only `stat`s paths, resolves them,
//! reads sysfs, `/proc/self/mountinfo` and an existing regular-file mapfile, and
//! calls `statvfs` on a directory. The case log is written only where the
//! pre-checks placed it safely: its own `case-log` check and `distinct-paths` must
//! not have refused.

use std::fmt::Write as _;
use std::path::Path;

use serde::Serialize;

use drivesalvage_image::plan::PlanRecord;
use drivesalvage_image::safety::NodeKind;
use drivesalvage_image::{
    prepare, CaseEvent, CaseLog, Check, ImageOptions, ImagePlan, Outcome, PreflightReport, Probe,
};

use crate::args::ImageArgs;
use crate::{to_json, Done, TOOL, VERSION};

/// The output checks that `allow_unverified_placement` can turn into warnings.
const PLACEMENT_CHECKS: [&str; 4] = ["dest", "mapfile", "event-log", "case-log"];

/// What happened to the case log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CaseLogStatus {
    pub path: String,
    pub written: bool,
    pub detail: String,
}

#[derive(Serialize)]
struct ImageOutput<'a> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    dry_run: bool,
    plan: &'a PlanRecord,
    preflight: &'a PreflightReport,
    refused: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    case_log: Option<&'a CaseLogStatus>,
    /// What `--wait-reconnect` and `--read-timeout` would do.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    run_notes: Vec<String>,
}

/// The note recorded when the operator allowed unverified placement.
#[derive(Serialize)]
struct OverrideNote<'a> {
    note: &'static str,
    option: &'static str,
    unverified_checks: Vec<&'a str>,
}

/// Whether the checks allow writing the case log, or why not.
pub(crate) fn case_log_blocker(r: &PreflightReport) -> Option<String> {
    for name in ["case-log", "distinct-paths"] {
        match r.outcome(name) {
            Some(Outcome::Pass | Outcome::Warn) => {}
            Some(Outcome::Refuse) => return Some(format!("the {name} check refused")),
            None => return Some(format!("the {name} check did not run")),
        }
    }
    None
}

fn write_case_log(
    path: &Path,
    record: &PlanRecord,
    report: &PreflightReport,
    allow_unverified: bool,
) -> CaseLogStatus {
    let status = |written: bool, detail: String| CaseLogStatus {
        path: path.display().to_string(),
        written,
        detail,
    };
    if let Some(why) = case_log_blocker(report) {
        return status(false, format!("not written: {why}"));
    }
    let result = CaseLog::open(path).and_then(|mut log| {
        log.record(CaseEvent::Plan, record)?;
        log.record(CaseEvent::Preflight, report)?;
        if allow_unverified {
            let unverified_checks = report
                .checks
                .iter()
                .filter(|c| {
                    c.outcome == Outcome::Warn && PLACEMENT_CHECKS.contains(&c.name.as_str())
                })
                .map(|c| c.name.as_str())
                .collect();
            log.record(
                CaseEvent::Note,
                &OverrideNote {
                    note: "operator override: outputs whose physical disk could not be \
                           resolved were allowed with a warning instead of refused",
                    option: "--allow-unverified-placement",
                    unverified_checks,
                },
            )?;
        }
        Ok(())
    });
    match result {
        Ok(()) => status(
            true,
            if allow_unverified {
                "appended the plan, the pre-check report and the override note".into()
            } else {
                "appended the plan and the pre-check report".into()
            },
        ),
        Err(e) => status(false, format!("cannot write: {e}")),
    }
}

/// The plan for `a`, before [`prepare`] completes it: the ddrescue passes the
/// dry run shows and `--engine ddrescue` runs, and the paths and overrides the
/// pre-checks look at.
pub(crate) fn plan_for(a: &ImageArgs) -> ImagePlan {
    let defaults = ImageOptions::default();
    let options = ImageOptions {
        allow_unverified_placement: a.allow_unverified_placement,
        allow_zfs_member: a.run.allow_zfs_member,
        sector_size: a.run.sector_size,
        retry_passes: a.run.retry_passes.unwrap_or(defaults.retry_passes),
        domain: (a.run.input_position.is_some() || a.run.size.is_some())
            .then(|| (a.run.input_position.unwrap_or(0), a.run.size)),
        ..defaults
    };
    let mut plan = ImagePlan::new(&a.source, &a.dest, &a.mapfile).with_options(options);
    if let Some(p) = &a.case_log {
        plan = plan.with_case_log(p);
    }
    plan
}

/// `image --dry-run`, with the given probe (the real system in `main`, a fake in
/// tests).
pub fn dry_run(a: &ImageArgs, probe: &dyn Probe) -> Done {
    let (plan, mut report) = prepare(plan_for(a), probe);
    // The real run refuses --wait-reconnect on a partition before reading (a
    // partition cannot be recognised when its disk comes back): say so here.
    if a.run.wait_reconnect.is_some()
        && probe.stat(&a.source).is_ok_and(|n| {
            n.kind == NodeKind::BlockDevice && probe.is_partition(n.rdev) == Some(true)
        })
    {
        report.checks.push(Check {
            name: "wait-reconnect".into(),
            outcome: Outcome::Refuse,
            detail: format!(
                "--wait-reconnect needs a whole-disk source (such as /dev/sdb or /dev/nvme0n1); \
                 {} is a partition. Image the whole disk, with --input-position and --size for \
                 a part of it, or leave out --wait-reconnect",
                a.source.display()
            ),
        });
    }
    let record = plan.record();
    let refused = report.is_refused();
    let case_log = a
        .case_log
        .as_deref()
        .map(|p| write_case_log(p, &record, &report, a.allow_unverified_placement));
    let log_failed = case_log
        .as_ref()
        .is_some_and(|s| !s.written && case_log_blocker(&report).is_none());
    let code = u8::from(refused || log_failed);
    let is_device = probe
        .stat(&a.source)
        .is_ok_and(|n| n.kind == NodeKind::BlockDevice);
    let run_notes = run_notes(a, is_device);

    let out = if a.json {
        to_json(&ImageOutput {
            tool: TOOL,
            version: VERSION,
            command: "image",
            dry_run: true,
            plan: &record,
            preflight: &report,
            refused,
            case_log: case_log.as_ref(),
            run_notes,
        })
    } else {
        let notes = DryRunNotes {
            device_gate: is_device && !a.run.allow_device_source,
            native_only: a.run.native_only(),
            run: run_notes,
        };
        render(&record, &report, case_log.as_ref(), &notes)
    };
    Done {
        out,
        err: String::new(),
        code,
    }
}

/// What the real run would do with `--wait-reconnect` and `--read-timeout`.
fn run_notes(a: &ImageArgs, is_device: bool) -> Vec<String> {
    let r = &a.run;
    let mut v = Vec::new();
    if let Some(secs) = r.wait_reconnect {
        let max = r
            .max_reconnects
            .unwrap_or(drivesalvage_image::reconnect::DEFAULT_MAX_RECONNECTS);
        v.push(format!(
            "Reconnect: if the source goes away, the mapfile is saved and the run waits up to \
             {secs} s for the same drive (same size, and the same ATA model, serial and \
             capacity, or NVMe model, serial and namespace, read at the start with the \
             read-only identify commands{}), re-runs these pre-checks on its new node and goes \
             on; at most {max} reconnect(s).",
            if r.reconnect_by_link {
                "; if that fails, its /dev/disk/by-id link names and size \
                 (--reconnect-by-link)"
            } else {
                ""
            }
        ));
    }
    if let Some(secs) = r.read_timeout {
        v.push(format!(
            "Read timeout: the kernel's SCSI command timeout of the source disk \
             (/sys/block/DISK/device/timeout) is set to {secs} s for the run and restored \
             afterwards (a host setting, needs root; nothing is sent to the drive). A read \
             that times out is skipped past and read again in a later phase."
        ));
    }
    if !is_device && !v.is_empty() {
        v.push(
            "The source is not a block device: the real run refuses --wait-reconnect and \
             --read-timeout."
                .into(),
        );
    }
    v
}

/// What the text dry run adds beyond the plan and the pre-checks.
struct DryRunNotes {
    /// The source is a block device and `--allow-device-source` was not given:
    /// the real run would be refused before reading anything.
    device_gate: bool,
    /// Native-engine-only options given: `--engine ddrescue` would refuse them,
    /// so the ddrescue passes shown do not describe this run.
    native_only: Vec<&'static str>,
    /// What `--wait-reconnect` and `--read-timeout` would do.
    run: Vec<String>,
}

fn render(
    record: &PlanRecord,
    report: &PreflightReport,
    log: Option<&CaseLogStatus>,
    notes: &DryRunNotes,
) -> String {
    let mut o = String::from("DRY RUN: nothing was executed.\n\n");
    if notes.native_only.is_empty() {
        o.push_str(
            "Planned ddrescue passes for --engine ddrescue (run in order; both share the \
             mapfile). The native engine, the default, runs the same phases itself:\n",
        );
    } else {
        let _ = writeln!(
            o,
            "The native engine (the default) runs this, with {}. --engine ddrescue refuses \
             those options; without them it would run these passes:",
            notes.native_only.join(", ")
        );
    }
    for (i, p) in record.passes.iter().enumerate() {
        let _ = writeln!(o, "  {}. {}: {}", i + 1, p.name, p.purpose);
        let _ = writeln!(o, "     {}", p.shell_line());
    }
    o.push_str("\nPre-flight checks:\n");
    let _ = write!(o, "{report}");
    let warnings = report.warnings().count();
    let refusals = report.refusals().count();
    o.push('\n');
    if refusals > 0 {
        let _ = writeln!(
            o,
            "Result: REFUSED ({refusals} check(s) refused, {warnings} warning(s)). Do not run \
             these commands."
        );
    } else if report.resume {
        let _ = writeln!(
            o,
            "Result: OK, resuming from the existing mapfile ({warnings} warning(s))."
        );
    } else {
        let _ = writeln!(o, "Result: OK ({warnings} warning(s)).");
    }
    if notes.device_gate {
        let _ = writeln!(
            o,
            "Note: the source is a block device; the real run also needs \
             --allow-device-source (the owner's approval), or it is refused before reading."
        );
    }
    for n in &notes.run {
        let _ = writeln!(o, "{n}");
    }
    if let Some(l) = log {
        let _ = writeln!(o, "Case log {}: {}", l.path, l.detail);
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeSet, HashMap};
    use std::io;
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;

    use drivesalvage_image::caselog::read_entries;
    use drivesalvage_image::safety::{makedev, MountEntry, NodeInfo, NodeKind};
    use drivesalvage_image::LinuxProbe;

    use crate::testutil::TempDir;

    const GIB: u64 = 1 << 30;

    /// A fake system: `/fake/dev/sdx` (the source, 100 GiB, 4096-byte sectors).
    /// Paths under `/fake/` are fake; other paths are temporary files, stat'ed for
    /// real. The temp dir's filesystem is on `tmp_disk`, or unresolvable (as on
    /// ZFS) when that is `None`.
    struct Fake {
        nodes: HashMap<PathBuf, NodeInfo>,
        disks: HashMap<u64, BTreeSet<u64>>,
        free: u64,
    }

    fn sdx() -> u64 {
        makedev(8, 16)
    }

    impl Fake {
        fn new(tmp: &TempDir, tmp_disk: Option<u64>) -> Fake {
            let node = NodeInfo {
                kind: NodeKind::BlockDevice,
                dev: 5,
                ino: 1,
                rdev: sdx(),
                len: 0,
                allocated: 0,
            };
            let mut disks = HashMap::from([(sdx(), BTreeSet::from([sdx()]))]);
            if let Some(d) = tmp_disk {
                let fs_dev = std::fs::metadata(tmp.path()).unwrap().dev();
                disks.insert(fs_dev, BTreeSet::from([d]));
            }
            Fake {
                nodes: HashMap::from([(PathBuf::from("/fake/dev/sdx"), node)]),
                disks,
                free: 1 << 50,
            }
        }
    }

    fn nf() -> io::Error {
        io::Error::new(io::ErrorKind::NotFound, "fake: unknown")
    }

    impl Probe for Fake {
        fn stat(&self, path: &Path) -> io::Result<NodeInfo> {
            if let Some(n) = self.nodes.get(path) {
                return Ok(*n);
            }
            assert!(!path.starts_with("/dev"), "test touched {}", path.display());
            if path.starts_with("/fake") {
                return Err(nf());
            }
            std::fs::metadata(path).map(|m| NodeInfo::from_metadata(&m))
        }
        fn device_size(&self, dev: u64) -> io::Result<u64> {
            (dev == sdx()).then_some(100 * GIB).ok_or_else(nf)
        }
        fn logical_block_size(&self, dev: u64) -> io::Result<u32> {
            (dev == sdx()).then_some(4096).ok_or_else(nf)
        }
        fn backing_disks(&self, dev: u64) -> io::Result<BTreeSet<u64>> {
            self.disks.get(&dev).cloned().ok_or_else(nf)
        }
        fn free_bytes(&self, _dir: &Path) -> io::Result<u64> {
            Ok(self.free)
        }
        fn mounts(&self) -> io::Result<Vec<MountEntry>> {
            Ok(Vec::new())
        }
        fn is_partition(&self, dev: u64) -> Option<bool> {
            Some(dev == sdx1())
        }
    }

    fn sdx1() -> u64 {
        makedev(8, 17)
    }

    fn args(tmp: &TempDir, source: &str) -> ImageArgs {
        ImageArgs {
            source: source.into(),
            dest: tmp.join("disk.img"),
            mapfile: tmp.join("disk.map"),
            case_log: Some(tmp.join("case.jsonl")),
            allow_unverified_placement: false,
            json: false,
            run: crate::args::ImageRun {
                dry_run: true,
                ..Default::default()
            },
        }
    }

    #[test]
    fn device_source_on_another_disk() {
        let tmp = TempDir::new("img-ok");
        let fake = Fake::new(&tmp, Some(makedev(8, 32)));
        let d = dry_run(&args(&tmp, "/fake/dev/sdx"), &fake);
        assert_eq!(d.code, 0, "{}", d.out);
        let o = &d.out;
        assert!(o.starts_with("DRY RUN"), "{o}");
        // The sector size was filled in from the (fake) sysfs.
        assert!(
            o.contains("ddrescue --no-scrape --sector-size=4096 /fake/dev/sdx "),
            "{o}"
        );
        assert!(
            o.contains("--idirect --retry-passes=3 --sector-size=4096"),
            "{o}"
        );
        assert!(o.contains("[  PASS] sector-size: 4096-byte"), "{o}");
        assert!(o.contains("Result: OK (0 warning(s))"), "{o}");
        assert!(
            o.contains("appended the plan and the pre-check report"),
            "{o}"
        );
        // Nothing but the case log was created.
        assert!(!tmp.join("disk.img").exists() && !tmp.join("disk.map").exists());
        let e = read_entries(&tmp.join("case.jsonl")).unwrap();
        assert_eq!(e.len(), 2);
        assert_eq!(e[0]["event"], "plan");
        assert_eq!(e[0]["data"]["plan"]["options"]["sector_size"], 4096);
        assert_eq!(e[1]["event"], "preflight");
    }

    #[test]
    fn unresolvable_output_disk_is_refused_and_not_logged() {
        let tmp = TempDir::new("img-zfs");
        let fake = Fake::new(&tmp, None);
        let d = dry_run(&args(&tmp, "/fake/dev/sdx"), &fake);
        assert_eq!(d.code, 1, "{}", d.out);
        assert!(d.out.contains("[REFUSE] dest:"), "{}", d.out);
        assert!(d.out.contains("Result: REFUSED"), "{}", d.out);
        // The passes are still shown.
        assert!(d.out.contains("ddrescue --no-scrape"), "{}", d.out);
        assert!(
            d.out.contains("not written: the case-log check refused"),
            "{}",
            d.out
        );
        assert!(!tmp.join("case.jsonl").exists());
    }

    #[test]
    fn override_warns_and_is_recorded_in_the_case_log() {
        let tmp = TempDir::new("img-override");
        let fake = Fake::new(&tmp, None);
        let a = ImageArgs {
            allow_unverified_placement: true,
            json: true,
            ..args(&tmp, "/fake/dev/sdx")
        };
        let d = dry_run(&a, &fake);
        assert_eq!(d.code, 0, "{}", d.out);
        let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(v["command"], "image");
        assert_eq!(v["dry_run"], true);
        assert_eq!(v["refused"], false);
        assert_eq!(
            v["plan"]["plan"]["options"]["allow_unverified_placement"],
            true
        );
        assert_eq!(v["case_log"]["written"], true);
        let checks = v["preflight"]["checks"].as_array().unwrap();
        let dest = checks.iter().find(|c| c["name"] == "dest").unwrap();
        assert_eq!(dest["outcome"], "warn");

        let e = read_entries(&tmp.join("case.jsonl")).unwrap();
        assert_eq!(e.len(), 3);
        assert_eq!(e[1]["event"], "preflight");
        let logged = e[1]["data"]["checks"].as_array().unwrap();
        assert!(logged
            .iter()
            .any(|c| c["name"] == "case-log" && c["outcome"] == "warn"));
        assert_eq!(e[2]["event"], "note");
        assert_eq!(e[2]["data"]["option"], "--allow-unverified-placement");
        let names = e[2]["data"]["unverified_checks"].as_array().unwrap();
        assert_eq!(names, &["dest", "mapfile", "case-log"]);
    }

    #[test]
    fn image_file_source_with_real_probe() {
        // The real probe on temporary files only: stat and statvfs, no device.
        let tmp = TempDir::new("img-file");
        let src = tmp.join("source.img");
        std::fs::write(&src, [7u8; 8192]).unwrap();
        let a = ImageArgs {
            case_log: None,
            ..args(&tmp, src.to_str().unwrap())
        };
        let d = dry_run(&a, &LinuxProbe::default());
        assert_eq!(d.code, 0, "{}", d.out);
        assert!(!d.out.contains("--sector-size"), "{}", d.out);
        assert!(!d.out.contains("Case log"), "{}", d.out);

        // dest == source: refused, and the case log (also the source) untouched.
        let a = ImageArgs {
            dest: src.clone(),
            case_log: Some(src.clone()),
            ..args(&tmp, src.to_str().unwrap())
        };
        let d = dry_run(&a, &LinuxProbe::default());
        assert_eq!(d.code, 1);
        assert!(d.out.contains("[REFUSE] distinct-paths"), "{}", d.out);
        assert!(d.out.contains("not written"), "{}", d.out);
        assert_eq!(std::fs::read(&src).unwrap(), vec![7u8; 8192]);
    }

    #[test]
    fn free_space_counts_only_the_domain_and_notes_are_shown() {
        let tmp = TempDir::new("img-domain");
        let mut fake = Fake::new(&tmp, Some(makedev(8, 32)));
        fake.free = 50 * GIB;
        let whole = ImageArgs {
            case_log: None,
            ..args(&tmp, "/fake/dev/sdx")
        };
        // The whole 100 GiB source does not fit in 50 GiB: a warning, and the
        // device gate is pointed out.
        let d = dry_run(&whole, &fake);
        assert!(d.out.contains("[  WARN] free-space"), "{}", d.out);
        assert!(d.out.contains("--allow-device-source"), "{}", d.out);
        assert!(d.out.contains("Planned ddrescue passes"), "{}", d.out);
        // 4 GiB from 96 GiB fits, and so does an open-ended domain from 90 GiB.
        for (pos, size) in [(96 * GIB, Some(4 * GIB)), (90 * GIB, None)] {
            let mut a = whole.clone();
            a.run.input_position = Some(pos);
            a.run.size = size;
            a.run.allow_device_source = true;
            let d = dry_run(&a, &fake);
            assert!(d.out.contains("[  PASS] free-space"), "{}", d.out);
            assert!(!d.out.contains("Note: the source"), "{}", d.out);
            assert!(d.out.contains("--engine ddrescue refuses"), "{}", d.out);
            assert!(d.out.contains("--input-position"), "{}", d.out);
        }
    }

    #[test]
    fn dry_run_refuses_wait_reconnect_on_a_partition() {
        // Found on a real USB SSD: the dry run said OK, the real run then
        // refused --wait-reconnect for a partition source.
        let tmp = TempDir::new("img-reconnect-part");
        let mut fake = Fake::new(&tmp, Some(makedev(8, 32)));
        let mut node = fake.nodes[&PathBuf::from("/fake/dev/sdx")];
        node.rdev = sdx1();
        fake.nodes.insert(PathBuf::from("/fake/dev/sdx1"), node);
        fake.disks.insert(sdx1(), BTreeSet::from([sdx()]));
        let mut a = ImageArgs {
            case_log: None,
            ..args(&tmp, "/fake/dev/sdx1")
        };
        a.run.allow_device_source = true;
        let d = dry_run(&a, &fake);
        assert_eq!(d.code, 0, "{}", d.out);
        a.run.wait_reconnect = Some(600);
        let d = dry_run(&a, &fake);
        assert_eq!(d.code, 1, "{}", d.out);
        assert!(d.out.contains("[REFUSE] wait-reconnect"), "{}", d.out);
        assert!(d.out.contains("Result: REFUSED"), "{}", d.out);
        // The whole disk is fine.
        a.source = "/fake/dev/sdx".into();
        assert_eq!(dry_run(&a, &fake).code, 0);
    }

    #[test]
    fn dry_run_shows_reconnect_and_read_timeout() {
        let tmp = TempDir::new("img-reconnect");
        let fake = Fake::new(&tmp, Some(makedev(8, 32)));
        let mut a = ImageArgs {
            case_log: None,
            ..args(&tmp, "/fake/dev/sdx")
        };
        a.run.allow_device_source = true;
        a.run.wait_reconnect = Some(600);
        a.run.read_timeout = Some(5);
        let d = dry_run(&a, &fake);
        assert_eq!(d.code, 0, "{}", d.out);
        assert!(
            d.out.contains("Reconnect: if the source goes away"),
            "{}",
            d.out
        );
        assert!(d.out.contains("up to 600 s"), "{}", d.out);
        assert!(d.out.contains("at most 20 reconnect(s)"), "{}", d.out);
        assert!(!d.out.contains("--reconnect-by-link"), "{}", d.out);
        assert!(
            d.out.contains("set to 5 s for the run and restored"),
            "{}",
            d.out
        );
        assert!(
            d.out.contains("--wait-reconnect, --read-timeout"),
            "{}",
            d.out
        );
        a.run.reconnect_by_link = true;
        a.run.max_reconnects = Some(3);
        a.json = true;
        let d = dry_run(&a, &fake);
        let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        let notes = v["run_notes"].as_array().unwrap();
        assert_eq!(notes.len(), 2);
        assert!(notes[0].as_str().unwrap().contains("at most 3"));
        assert!(notes[0].as_str().unwrap().contains("--reconnect-by-link"));
        // An image file: the notes say the real run refuses them.
        let src = tmp.join("source.img");
        std::fs::write(&src, [0u8; 4096]).unwrap();
        let mut a = ImageArgs {
            case_log: None,
            ..args(&tmp, src.to_str().unwrap())
        };
        a.run.read_timeout = Some(5);
        let d = dry_run(&a, &LinuxProbe::default());
        assert!(d.out.contains("not a block device"), "{}", d.out);
        // Without the options, nothing is said.
        a.run.read_timeout = None;
        let d = dry_run(&a, &LinuxProbe::default());
        assert!(!d.out.contains("Read timeout") && !d.out.contains("Reconnect:"));
    }

    #[test]
    fn existing_dest_is_refused_but_logged() {
        let tmp = TempDir::new("img-exists");
        let fake = Fake::new(&tmp, Some(makedev(8, 32)));
        std::fs::write(tmp.join("disk.img"), [1u8; 512]).unwrap();
        let d = dry_run(&args(&tmp, "/fake/dev/sdx"), &fake);
        assert_eq!(d.code, 1);
        assert!(d.out.contains("[REFUSE] overwrite"), "{}", d.out);
        let e = read_entries(&tmp.join("case.jsonl")).unwrap();
        assert_eq!(e.len(), 2, "the refusal itself is recorded");
        assert_eq!(std::fs::read(tmp.join("disk.img")).unwrap(), vec![1u8; 512]);
    }
}
