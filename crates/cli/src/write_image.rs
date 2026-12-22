// SPDX-License-Identifier: GPL-3.0-or-later
//! `write-image`: write a hybrid ISO or a raw image to a USB stick or another
//! removable disk (a bootable USB stick), then read it back and compare.
//!
//! Without `--write` it is a dry run: every gate is checked and reported,
//! nothing is opened for writing. With `--write` the gates must all pass, the
//! operator must confirm the disk's identity (`--confirm` with its serial
//! number, or typing it at a prompt), and the write goes through
//! [`drivesalvage_transport::blockdev::BlockWriter`] under
//! [`Policy::WriteDevice`], the only policy that permits block-device writes.
//! See docs/WRITE-IMAGE.md and docs/SAFETY.md.
//!
//! Library use (the desktop app): [`check::check`] for the plan and gates,
//! [`confirm`] for the identity check, [`write_checked`] to write with a stop
//! flag and a progress callback.
//!
//! Provenance: original code.

pub mod check;
pub mod exec;
pub mod system;

use std::fmt::Write as _;
use std::io::{BufRead, IsTerminal, Write as _};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde::Serialize;

use drivesalvage_core::Policy;

use crate::{to_json, Done, TOOL, VERSION};
use check::{CheckOptions, Plan, Status};
use exec::{Outcome, Phase, ProgressEvent};
use system::{LinuxSystem, SystemProbe};

/// How progress is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProgressOut {
    /// Status lines on standard error (default).
    #[default]
    Text,
    /// JSON Lines on standard output: progress events, then the result.
    Jsonl,
    None,
}

/// Parsed `write-image` arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteImageArgs {
    pub image: PathBuf,
    pub target: PathBuf,
    /// Write (else a dry run).
    pub write: bool,
    /// The identity token the operator confirms.
    pub confirm: Option<String>,
    /// Never prompt (then `--confirm` is required).
    pub yes: bool,
    pub allow_fixed_disk: bool,
    pub unmount: bool,
    pub verify: bool,
    pub progress: ProgressOut,
    pub json: bool,
}

fn usage(msg: impl Into<String>) -> Done {
    Done {
        out: String::new(),
        err: format!("{}\n\n{}", msg.into(), crate::args::HELP),
        code: 2,
    }
}

/// Parses the words after `write-image`. `Ok(None)` means help.
pub fn parse(args: &[String]) -> Result<Option<WriteImageArgs>, String> {
    let mut a = WriteImageArgs {
        image: PathBuf::new(),
        target: PathBuf::new(),
        write: false,
        confirm: None,
        yes: false,
        allow_fixed_disk: false,
        unmount: false,
        verify: true,
        progress: ProgressOut::Text,
        json: false,
    };
    let mut target = None;
    let pos = crate::convert::scan("write-image", args, |f, value| {
        match f {
            "--to" => target = Some(PathBuf::from(value()?)),
            "--write" => a.write = true,
            "--confirm" => a.confirm = Some(value()?),
            "--yes" | "-y" => a.yes = true,
            "--allow-fixed-disk" => a.allow_fixed_disk = true,
            "--unmount" => a.unmount = true,
            "--no-verify" => a.verify = false,
            "--json" => a.json = true,
            "--progress" => {
                let v = value()?;
                a.progress = match v.as_str() {
                    "text" => ProgressOut::Text,
                    "jsonl" => ProgressOut::Jsonl,
                    "none" => ProgressOut::None,
                    _ => {
                        return Err(format!(
                            "unknown --progress '{v}' (expected text, jsonl or none)"
                        ))
                    }
                };
            }
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    let Some(pos) = pos else { return Ok(None) };
    a.image = match pos.as_slice() {
        [i] => i.into(),
        [] => return Err("write-image: missing <IMAGE>".into()),
        _ => return Err("write-image: only one <IMAGE> may be given".into()),
    };
    a.target = target.ok_or("write-image: missing --to <DEVICE>")?;
    if a.confirm.as_deref().is_some_and(|c| c.trim().is_empty()) {
        return Err("write-image: --confirm needs the disk's identity".into());
    }
    if a.json && a.progress == ProgressOut::Jsonl {
        return Err("write-image: --json and --progress jsonl exclude each other (jsonl ends with the result)".into());
    }
    Ok(Some(a))
}

/// Checks the operator's confirmation against the identity token. Exact match
/// (surrounding whitespace ignored).
pub fn confirm(plan: &Plan, given: &str) -> Result<(), String> {
    let Some(id) = &plan.identity else {
        return Err("the target could not be identified".into());
    };
    if given.trim() == id.token {
        Ok(())
    } else {
        Err(format!(
            "confirmation '{}' does not match the disk's identity '{}' ({}): nothing written",
            given.trim(),
            id.token,
            describe(id)
        ))
    }
}

fn describe(id: &check::Identity) -> String {
    let mut s = format!("{} {}", id.vendor, id.model).trim().to_string();
    if s.is_empty() {
        s = id.name.clone();
    }
    let _ = write!(
        s,
        ", serial {}, {} ({} bytes)",
        id.serial.as_deref().unwrap_or("none"),
        human(id.size_bytes),
        id.size_bytes
    );
    s
}

fn human(n: u64) -> String {
    drivesalvage_image::stats::human_bytes(n)
}

/// The text report of a plan.
pub fn render_plan(plan: &Plan) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "Image:    {} ({} bytes)",
        plan.image.display(),
        plan.image_bytes
    );
    match &plan.identity {
        Some(id) => {
            let _ = writeln!(s, "Target:   {}  {}", id.device.display(), describe(id));
            let _ = writeln!(
                s,
                "          {}-byte logical blocks{}{}",
                id.logical_block_size,
                if id.removable { ", removable" } else { "" },
                if id.usb { ", USB" } else { "" }
            );
            if plan.write_bytes > 0 {
                let _ = writeln!(
                    s,
                    "Write:    bytes 0..{} ({}{}); {} after it left as they are",
                    plan.write_bytes,
                    human(plan.write_bytes),
                    if plan.padding_bytes > 0 {
                        format!(
                            ", the image plus {} zero bytes to fill the last block",
                            plan.padding_bytes
                        )
                    } else {
                        String::new()
                    },
                    human(plan.leftover_bytes)
                );
            }
        }
        None => {
            let _ = writeln!(s, "Target:   {}", plan.target.display());
        }
    }
    let _ = writeln!(s, "Checks:");
    for c in &plan.checks {
        let tag = match c.status {
            Status::Pass => "ok  ",
            Status::Warn => "WARN",
            Status::Fail => "FAIL",
        };
        let _ = writeln!(s, "  {tag}  {:<26}{}", c.name, c.detail);
    }
    if let Some(id) = &plan.identity {
        let _ = writeln!(s, "Identity to confirm: {}", id.token);
    }
    s
}

/// JSON report.
#[derive(Serialize)]
struct Report<'a> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    dry_run: bool,
    plan: &'a Plan,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unmounted: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    outcome: Option<Outcome>,
    /// What the disk holds now, in words.
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    signal: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// What the target holds after an outcome, honestly.
pub fn state_of(o: &Outcome, verify_wanted: bool) -> String {
    if o.complete(verify_wanted) {
        if verify_wanted {
            "complete: the image was written, flushed and read back identical".into()
        } else {
            "written and flushed; not verified (--no-verify)".into()
        }
    } else if o.written_bytes == 0 {
        "unchanged: nothing was written".into()
    } else if o.written_bytes < o.total_bytes {
        format!(
            "PARTIAL: stopped after {} of {} bytes{}; the disk now holds a partial image \
             and is not bootable; write it again",
            o.written_bytes,
            o.total_bytes,
            if o.flushed {
                " (flushed)"
            } else {
                " (flush failed)"
            }
        )
    } else if o
        .verify
        .as_ref()
        .is_some_and(|v| !v.ok && v.compared_bytes == o.total_bytes)
    {
        let v = o.verify.as_ref().expect("checked");
        format!(
            "BAD: written, but {} logical block(s) read back different (first at byte {}): \
             the stick may be failing or counterfeit",
            v.mismatched_blocks,
            v.first_mismatch.unwrap_or(0)
        )
    } else {
        "written and flushed, but the read-back verify did not finish".into()
    }
}

/// Writes the image as planned. `plan` must have passed every gate and been
/// confirmed ([`confirm`]); this opens the target exclusively under
/// [`Policy::WriteDevice`], checks its device number and size again, writes,
/// flushes and (when `verify`) reads back. `stop` is polled between chunks.
#[cfg(target_os = "linux")]
pub fn write_checked(
    plan: &Plan,
    verify: bool,
    stop: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(ProgressEvent),
) -> Result<Outcome, String> {
    use drivesalvage_transport::blockdev::{BlockWriter, Expected};
    if !plan.ok() {
        return Err("the plan has failed checks; nothing written".into());
    }
    let id = plan.identity.as_ref().expect("ok() checked");
    let image = std::fs::File::open(&plan.image)
        .map_err(|e| format!("cannot open {}: {e}", plan.image.display()))?;
    let len = image
        .metadata()
        .map_err(|e| format!("{}: {e}", plan.image.display()))?
        .len();
    if len != plan.image_bytes {
        return Err(format!(
            "{} changed size since the checks ({} -> {len} bytes); nothing written",
            plan.image.display(),
            plan.image_bytes
        ));
    }
    let mut w = BlockWriter::open(
        &id.device,
        Policy::WriteDevice,
        Expected {
            rdev: id.rdev,
            size_bytes: id.size_bytes,
            logical_block_size: id.logical_block_size,
        },
    )
    .map_err(|e| format!("{e}; nothing written"))?;
    Ok(exec::execute(&image, len, &mut w, verify, stop, progress))
}

fn unmount(parts: &[PathBuf]) -> Result<Vec<String>, String> {
    let mut done = Vec::new();
    for p in parts {
        let o = Command::new("udisksctl")
            .args(["unmount", "--no-user-interaction", "-b"])
            .arg(p)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("cannot run udisksctl to unmount {}: {e}", p.display()))?;
        if !o.status.success() {
            return Err(format!(
                "udisksctl could not unmount {}: {}; nothing written",
                p.display(),
                String::from_utf8_lossy(&o.stderr).trim()
            ));
        }
        done.push(p.display().to_string());
    }
    Ok(done)
}

fn ask(plan: &Plan) -> Result<(), String> {
    let id = plan.identity.as_ref().ok_or("no identity")?;
    eprint!(
        "ALL DATA on {} ({}) will be overwritten.\nType the identity '{}' to confirm: ",
        id.device.display(),
        describe(id),
        id.token
    );
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|e| format!("cannot read the confirmation: {e}"))?;
    confirm(plan, &line)
}

fn progress_line(e: &ProgressEvent) -> String {
    match e.phase {
        Phase::Flush => format!("flushing {} written...", human(e.done_bytes)),
        p => format!(
            "{}: {} of {} ({:.1}%), {}/s",
            if p == Phase::Write {
                "writing"
            } else {
                "verifying"
            },
            human(e.done_bytes),
            human(e.total_bytes),
            if e.total_bytes > 0 {
                e.done_bytes as f64 * 100.0 / e.total_bytes as f64
            } else {
                100.0
            },
            human(e.rate_bps)
        ),
    }
}

/// `write-image ...`.
pub fn run(args: &[String]) -> Done {
    let a = match parse(args) {
        Ok(Some(a)) => a,
        Ok(None) => return Done::ok(crate::args::HELP.to_string()),
        Err(e) => return usage(e),
    };
    run_with(&a, &LinuxSystem::default())
}

fn report(a: &WriteImageArgs, r: &Report, text: String, code: u8) -> Done {
    if a.json {
        Done {
            out: to_json(r),
            err: String::new(),
            code,
        }
    } else if a.progress == ProgressOut::Jsonl {
        let mut v = serde_json::to_value(r).unwrap_or_default();
        v["type"] = "result".into();
        Done {
            out: v.to_string(),
            err: if code != 0 { text } else { String::new() },
            code,
        }
    } else if code == 0 {
        Done::ok(text)
    } else {
        Done {
            out: String::new(),
            err: text,
            code,
        }
    }
}

/// `write-image` against a given system (tests use fakes for the dry run and
/// the refusals; the write itself needs the real device).
pub fn run_with(a: &WriteImageArgs, sys: &dyn SystemProbe) -> Done {
    let opts = CheckOptions {
        allow_fixed_disk: a.allow_fixed_disk,
        unmount: a.unmount,
    };
    let plan = check::check(&a.image, &a.target, opts, sys);
    let mut r = Report {
        tool: TOOL,
        version: VERSION,
        command: "write-image",
        dry_run: !a.write,
        plan: &plan,
        unmounted: Vec::new(),
        outcome: None,
        state: None,
        signal: None,
        error: None,
    };
    let mut text = render_plan(&plan);
    if !a.write {
        let code = u8::from(!plan.ok());
        if plan.ok() {
            let id = plan.identity.as_ref().expect("ok");
            let _ = write!(
                text,
                "Dry run: nothing written. To write: drivesalvage write-image {} --to {} \
                 --write --confirm '{}'{}",
                a.image.display(),
                a.target.display(),
                id.token,
                if a.unmount { " --unmount" } else { "" }
            );
        } else {
            text.push_str("Refused: fix the failed checks above. Nothing was written.");
        }
        return report(a, &r, text, code);
    }
    let fail = |r: &mut Report, mut text: String, e: String| {
        let _ = write!(text, "Refused: {e}");
        r.error = Some(e);
        report(a, r, text, 1)
    };
    if !plan.ok() {
        let list = plan
            .failures()
            .iter()
            .map(|c| c.name)
            .collect::<Vec<_>>()
            .join(", ");
        return fail(
            &mut r,
            text,
            format!("failed checks ({list}); nothing written"),
        );
    }
    // The confirmation.
    let confirmed = match &a.confirm {
        Some(c) => confirm(&plan, c),
        None if a.yes => Err("--yes needs --confirm IDENTITY (the identity shown above)".into()),
        None if !a.json
            && a.progress != ProgressOut::Jsonl
            && std::io::stdin().is_terminal()
            && std::io::stderr().is_terminal() =>
        {
            eprint!("{text}");
            text.clear();
            ask(&plan)
        }
        None => Err(format!(
            "not confirmed: pass --confirm '{}' (the disk's identity) to write without a \
             prompt",
            plan.identity.as_ref().map_or("?", |i| i.token.as_str())
        )),
    };
    if let Err(e) = confirmed {
        return fail(&mut r, text, e);
    }
    write_confirmed(a, sys, &plan, r, text)
}

#[cfg(not(target_os = "linux"))]
fn write_confirmed(
    a: &WriteImageArgs,
    _sys: &dyn SystemProbe,
    _plan: &Plan,
    mut r: Report,
    text: String,
) -> Done {
    r.error = Some("device writing is only implemented on Linux".into());
    report(a, &r, text, 1)
}

#[cfg(target_os = "linux")]
fn write_confirmed(
    a: &WriteImageArgs,
    sys: &dyn SystemProbe,
    plan: &Plan,
    mut r: Report,
    mut text: String,
) -> Done {
    // Unmount after the confirmation, then check everything again.
    let mut owned_plan;
    let mut plan = plan;
    if !plan.to_unmount.is_empty() {
        if !a.unmount {
            r.error = Some("mounted; nothing written".into());
            return report(a, &r, text, 1);
        }
        match unmount(&plan.to_unmount) {
            Ok(done) => {
                let _ = writeln!(text, "Unmounted: {}", done.join(", "));
                r.unmounted = done;
            }
            Err(e) => {
                r.error = Some(e.clone());
                let _ = write!(text, "Refused: {e}");
                return report(a, &r, text, 1);
            }
        }
        owned_plan = check::check(
            &a.image,
            &a.target,
            CheckOptions {
                allow_fixed_disk: a.allow_fixed_disk,
                unmount: false,
            },
            sys,
        );
        let same = owned_plan
            .identity
            .as_ref()
            .map(|i| (&i.token, i.rdev, i.size_bytes))
            == plan
                .identity
                .as_ref()
                .map(|i| (&i.token, i.rdev, i.size_bytes));
        if !owned_plan.ok() || !same {
            let e = "after unmounting, the checks no longer pass or the disk changed; nothing \
                     written"
                .to_string();
            text.push_str(&render_plan(&owned_plan));
            let _ = write!(text, "Refused: {e}");
            r.error = Some(e);
            return report(a, &r, text, 1);
        }
        owned_plan.to_unmount.clear();
        plan = &owned_plan;
    }
    let stop = match drivesalvage_image::signal::install() {
        Ok(s) => s,
        Err(e) => {
            r.error = Some(format!("cannot install the signal handlers: {e}"));
            return report(a, &r, text, 1);
        }
    };
    let mut last: Option<Instant> = None;
    let mode = a.progress;
    let mut progress = |e: ProgressEvent| {
        let due = last.is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
            || e.done_bytes == e.total_bytes
            || e.phase == Phase::Flush;
        if !due {
            return;
        }
        last = Some(Instant::now());
        match mode {
            ProgressOut::Text => eprintln!("{}", progress_line(&e)),
            ProgressOut::Jsonl => {
                println!("{}", serde_json::json!({"type": "progress", "progress": e}));
                let _ = std::io::stdout().flush();
            }
            ProgressOut::None => {}
        }
    };
    let stop_fn = || stop.load(Ordering::SeqCst);
    let outcome = match write_checked(plan, a.verify, &stop_fn, &mut progress) {
        Ok(o) => o,
        Err(e) => {
            let _ = write!(text, "Refused: {e}");
            r.error = Some(e);
            return report(a, &r, text, 1);
        }
    };
    let state = state_of(&outcome, a.verify);
    let _ = writeln!(
        text,
        "Written:  {} of {} bytes in {:.1} s{}",
        outcome.written_bytes,
        outcome.total_bytes,
        outcome.seconds,
        if outcome.flushed {
            ", flushed"
        } else {
            ", NOT flushed"
        }
    );
    if let Some(v) = &outcome.verify {
        let _ = writeln!(
            text,
            "Verify:   {} bytes read back, {} block(s) differ{}",
            v.compared_bytes,
            v.mismatched_blocks,
            v.first_mismatch
                .map(|o| format!(" (first at byte {o})"))
                .unwrap_or_default()
        );
    }
    if let Some(e) = &outcome.error {
        let _ = writeln!(text, "Error:    {e}");
    }
    let _ = write!(text, "Result:   {state}");
    let signal = drivesalvage_image::signal::received().filter(|_| outcome.stopped);
    let code = match signal {
        Some(s) => 128u8.saturating_add(u8::try_from(s).unwrap_or(0)),
        None => u8::from(!outcome.complete(a.verify)),
    };
    r.state = Some(state);
    r.signal = signal;
    r.outcome = Some(outcome);
    report(a, &r, text, code)
}

#[cfg(test)]
mod tests {
    use super::check::{check, token, Status};
    use super::system::{DiskFacts, Partition};
    use super::*;
    use drivesalvage_image::safety::{MountEntry, NodeInfo, NodeKind};
    use drivesalvage_image::zfs::ZfsMembership;
    use std::collections::{BTreeMap, BTreeSet};
    use std::io;
    use std::path::Path;

    const SDB: u64 = (8 << 8) | 16;
    const SDB1: u64 = (8 << 8) | 17;
    const ROOT_DISK: u64 = 259 << 8;
    const ROOT_FS: u64 = (259 << 8) | 2;
    const HOME_FS: u64 = 0x2d;

    /// A system with a 64 MiB USB stick (sdb, partition sdb1), the root on an
    /// NVMe disk and the image on the root filesystem.
    struct Fake {
        nodes: BTreeMap<PathBuf, NodeInfo>,
        disks: BTreeMap<u64, DiskFacts>,
        mounts: Vec<MountEntry>,
        swaps: Vec<u64>,
        sigs: Vec<(String, String)>,
        zfs: ZfsMembership,
        backing: BTreeMap<u64, BTreeSet<u64>>,
    }

    fn node(kind: NodeKind, dev: u64, rdev: u64, len: u64) -> NodeInfo {
        NodeInfo {
            kind,
            dev,
            ino: 1,
            rdev,
            len,
            allocated: len,
        }
    }

    impl Fake {
        fn new() -> Fake {
            let mut nodes = BTreeMap::new();
            nodes.insert(
                PathBuf::from("/data/stick.iso"),
                node(NodeKind::Regular, ROOT_FS, 0, 1_000_000),
            );
            nodes.insert(
                PathBuf::from("/dev/sdb"),
                node(NodeKind::BlockDevice, 5, SDB, 0),
            );
            nodes.insert(
                PathBuf::from("/dev/sdb1"),
                node(NodeKind::BlockDevice, 5, SDB1, 0),
            );
            nodes.insert(PathBuf::from("/"), node(NodeKind::Directory, ROOT_FS, 0, 0));
            nodes.insert(
                PathBuf::from("/home"),
                node(NodeKind::Directory, HOME_FS, 0, 0),
            );
            let stick = DiskFacts {
                name: "sdb".into(),
                rdev: SDB,
                partition_of: None,
                has_device: true,
                removable: true,
                usb: true,
                read_only: false,
                vendor: "Generic".into(),
                model: "Flash Disk".into(),
                serial: Some("0123ABCD".into()),
                size_bytes: 64 << 20,
                logical_block_size: 512,
                partitions: vec![Partition {
                    name: "sdb1".into(),
                    rdev: SDB1,
                }],
                holders: vec![],
            };
            let part = DiskFacts {
                name: "sdb1".into(),
                rdev: SDB1,
                partition_of: Some("sdb".into()),
                ..stick.clone()
            };
            let mut backing = BTreeMap::new();
            backing.insert(ROOT_FS, BTreeSet::from([ROOT_DISK]));
            Fake {
                nodes,
                disks: BTreeMap::from([(SDB, stick), (SDB1, part)]),
                mounts: vec![MountEntry {
                    dev: ROOT_FS,
                    mount_point: "/".into(),
                    read_only: false,
                }],
                swaps: vec![],
                sigs: vec![("sdb".into(), "".into()), ("sdb1".into(), "vfat".into())],
                zfs: ZfsMembership::none(),
                backing,
            }
        }

        fn stick(&mut self) -> &mut DiskFacts {
            self.disks.get_mut(&SDB).unwrap()
        }
    }

    impl SystemProbe for Fake {
        fn stat(&self, p: &Path) -> io::Result<NodeInfo> {
            self.nodes
                .get(p)
                .cloned()
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        }
        fn disk(&self, rdev: u64) -> io::Result<DiskFacts> {
            self.disks
                .get(&rdev)
                .cloned()
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        }
        fn mounts(&self) -> io::Result<Vec<MountEntry>> {
            Ok(self.mounts.clone())
        }
        fn swaps(&self) -> io::Result<Vec<u64>> {
            Ok(self.swaps.clone())
        }
        fn signatures(&self, _: &Path) -> io::Result<Vec<(String, String)>> {
            Ok(self.sigs.clone())
        }
        fn zfs(&self, _: &Path, _: u64) -> ZfsMembership {
            self.zfs.clone()
        }
        fn backing_disks(&self, dev: u64) -> io::Result<BTreeSet<u64>> {
            self.backing
                .get(&dev)
                .cloned()
                .ok_or_else(|| io::Error::other("unknown"))
        }
    }

    fn plan_for(f: &Fake, target: &str, opts: CheckOptions) -> Plan {
        check(Path::new("/data/stick.iso"), Path::new(target), opts, f)
    }

    fn status(p: &Plan, name: &str) -> Status {
        p.checks
            .iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("no check {name}: {:#?}", p.checks))
            .status
    }

    #[test]
    fn a_usb_stick_passes_every_gate() {
        let f = Fake::new();
        let p = plan_for(&f, "/dev/sdb", CheckOptions::default());
        assert!(p.ok(), "{}", render_plan(&p));
        assert!(p.checks.iter().all(|c| c.status == Status::Pass), "{p:#?}");
        assert_eq!(p.write_bytes, 1_000_448);
        assert_eq!(p.padding_bytes, 448);
        assert_eq!(p.leftover_bytes, (64 << 20) - 1_000_448);
        let id = p.identity.as_ref().unwrap();
        assert_eq!(id.token, "0123ABCD");
        assert!(confirm(&p, " 0123ABCD\n").is_ok());
        assert!(confirm(&p, "0123ABC").is_err());
        assert!(confirm(&p, "").is_err());
    }

    #[test]
    fn token_without_a_serial_is_model_and_size() {
        let mut d = Fake::new().stick().clone();
        d.serial = None;
        assert_eq!(token(&d), "Flash_Disk-67108864");
        d.serial = Some("   ".into());
        d.model = String::new();
        assert_eq!(token(&d), "sdb-67108864");
    }

    #[test]
    fn partitions_optical_and_virtual_devices_are_refused() {
        let mut f = Fake::new();
        let p = plan_for(&f, "/dev/sdb1", CheckOptions::default());
        assert_eq!(status(&p, "whole disk"), Status::Fail);
        assert!(p.checks[1].detail.contains("/dev/sdb"));
        assert!(!p.ok());
        f.stick().name = "sr0".into();
        assert_eq!(
            status(
                &plan_for(&f, "/dev/sdb", CheckOptions::default()),
                "whole disk"
            ),
            Status::Fail
        );
        f.stick().name = "loop0".into();
        f.stick().has_device = false;
        let p = plan_for(&f, "/dev/sdb", CheckOptions::default());
        assert_eq!(status(&p, "whole disk"), Status::Fail);
        assert!(p.identity.is_none());
        // Not a block device at all.
        let p = plan_for(&f, "/data/stick.iso", CheckOptions::default());
        assert_eq!(status(&p, "target"), Status::Fail);
        let p = plan_for(&f, "/dev/nonexistent", CheckOptions::default());
        assert_eq!(status(&p, "target"), Status::Fail);
    }

    #[test]
    fn fixed_disks_need_the_override() {
        let mut f = Fake::new();
        f.stick().removable = false;
        f.stick().usb = false;
        let p = plan_for(&f, "/dev/sdb", CheckOptions::default());
        assert_eq!(status(&p, "removable or USB"), Status::Fail);
        assert!(!p.ok());
        let p = plan_for(
            &f,
            "/dev/sdb",
            CheckOptions {
                allow_fixed_disk: true,
                ..Default::default()
            },
        );
        assert_eq!(status(&p, "removable or USB"), Status::Warn);
        assert!(p.ok());
        // USB alone (a USB hard disk reports removable=0) is enough.
        f.stick().usb = true;
        assert!(plan_for(&f, "/dev/sdb", CheckOptions::default()).ok());
    }

    #[test]
    fn read_only_disks_are_refused() {
        let mut f = Fake::new();
        f.stick().read_only = true;
        let p = plan_for(&f, "/dev/sdb", CheckOptions::default());
        assert_eq!(status(&p, "writable"), Status::Fail);
    }

    #[test]
    fn mounted_partitions_refuse_or_are_queued_for_unmount() {
        let mut f = Fake::new();
        f.mounts.push(MountEntry {
            dev: SDB1,
            mount_point: "/media/u/STICK".into(),
            read_only: false,
        });
        let p = plan_for(&f, "/dev/sdb", CheckOptions::default());
        assert_eq!(status(&p, "not mounted"), Status::Fail);
        assert!(p
            .checks
            .iter()
            .any(|c| c.detail.contains("sdb1 on /media/u/STICK")));
        assert_eq!(p.to_unmount, [PathBuf::from("/dev/sdb1")]);
        let p = plan_for(
            &f,
            "/dev/sdb",
            CheckOptions {
                unmount: true,
                ..Default::default()
            },
        );
        assert_eq!(status(&p, "not mounted"), Status::Warn);
        assert!(p.ok());
    }

    #[test]
    fn swap_holders_zfs_and_signatures() {
        let mut f = Fake::new();
        f.swaps = vec![SDB1];
        assert_eq!(
            status(
                &plan_for(&f, "/dev/sdb", CheckOptions::default()),
                "not swap"
            ),
            Status::Fail
        );
        let mut f = Fake::new();
        f.stick().holders = vec!["sdb1 is used by dm-3".into()];
        assert_eq!(
            status(
                &plan_for(&f, "/dev/sdb", CheckOptions::default()),
                "not held"
            ),
            Status::Fail
        );
        let mut f = Fake::new();
        f.zfs.imported = Some(vec![("tank".into(), "/dev/sdb1".into())]);
        let p = plan_for(&f, "/dev/sdb", CheckOptions::default());
        assert_eq!(status(&p, "not in ZFS"), Status::Fail);
        assert!(!p.ok());
        let mut f = Fake::new();
        f.zfs.imported = None;
        f.zfs.notes = vec!["cannot run zpool".into()];
        assert_eq!(
            status(
                &plan_for(&f, "/dev/sdb", CheckOptions::default()),
                "not in ZFS"
            ),
            Status::Warn
        );
        // A signature alone (an old LVM stick) is a warning, not a refusal.
        let mut f = Fake::new();
        f.sigs = vec![("sdb1".into(), "LVM2_member".into())];
        let p = plan_for(&f, "/dev/sdb", CheckOptions::default());
        assert_eq!(status(&p, "storage signatures"), Status::Warn);
        assert!(p.ok());
    }

    #[test]
    fn system_disks_and_the_source_disk_are_refused() {
        let mut f = Fake::new();
        // /home lives on the stick.
        f.backing.insert(HOME_FS, BTreeSet::from([SDB]));
        let p = plan_for(&f, "/dev/sdb", CheckOptions::default());
        assert_eq!(status(&p, "not a system disk"), Status::Fail);
        assert!(p.checks.iter().any(|c| c.detail.contains("/home")));
        // The image lives on the stick.
        let mut f = Fake::new();
        f.nodes.insert(
            PathBuf::from("/data/stick.iso"),
            node(NodeKind::Regular, SDB1, 0, 1000),
        );
        f.backing.insert(SDB1, BTreeSet::from([SDB]));
        let p = plan_for(&f, "/dev/sdb", CheckOptions::default());
        assert_eq!(status(&p, "source is not the target"), Status::Fail);
        // The root's disk cannot be found (ZFS root): a warning.
        let mut f = Fake::new();
        f.backing.remove(&ROOT_FS);
        assert_eq!(
            status(
                &plan_for(&f, "/dev/sdb", CheckOptions::default()),
                "not a system disk"
            ),
            Status::Warn
        );
    }

    #[test]
    fn images_that_do_not_fit_empty_or_devices_are_refused() {
        let mut f = Fake::new();
        f.stick().size_bytes = 999_936;
        let p = plan_for(&f, "/dev/sdb", CheckOptions::default());
        assert_eq!(status(&p, "size"), Status::Fail);
        let mut f = Fake::new();
        f.nodes.insert(
            PathBuf::from("/data/stick.iso"),
            node(NodeKind::Regular, ROOT_FS, 0, 0),
        );
        assert_eq!(
            status(&plan_for(&f, "/dev/sdb", CheckOptions::default()), "image"),
            Status::Fail
        );
        let f = Fake::new();
        let p = check(
            Path::new("/dev/sdb1"),
            Path::new("/dev/sdb"),
            CheckOptions::default(),
            &f,
        );
        assert_eq!(status(&p, "image"), Status::Fail);
    }

    fn args(w: &[&str]) -> Vec<String> {
        w.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parsing() {
        let a = parse(&args(&["x.iso", "--to", "/dev/sdb"]))
            .unwrap()
            .unwrap();
        assert!(!a.write && a.verify && a.confirm.is_none());
        let a = parse(&args(&[
            "x.iso",
            "--to=/dev/sdb",
            "--write",
            "--confirm",
            "ABC",
            "--no-verify",
            "--unmount",
            "--allow-fixed-disk",
            "--progress",
            "jsonl",
        ]))
        .unwrap()
        .unwrap();
        assert!(a.write && !a.verify && a.unmount && a.allow_fixed_disk);
        assert_eq!(a.confirm.as_deref(), Some("ABC"));
        assert_eq!(a.progress, ProgressOut::Jsonl);
        assert!(parse(&args(&["x.iso"])).is_err());
        assert!(parse(&args(&["--to", "/dev/sdb"])).is_err());
        assert!(parse(&args(&["a", "b", "--to", "/dev/sdb"])).is_err());
        assert!(parse(&args(&["a", "--to", "/dev/sdb", "--bogus"])).is_err());
        assert!(parse(&args(&["a", "--to", "/dev/sdb", "--confirm", " "])).is_err());
        assert!(parse(&args(&["a", "--to", "d", "--json", "--progress", "jsonl"])).is_err());
        assert_eq!(parse(&args(&["--help"])).unwrap(), None);
    }

    fn wargs(extra: &[&str]) -> WriteImageArgs {
        let mut w = vec!["/data/stick.iso", "--to", "/dev/sdb"];
        w.extend_from_slice(extra);
        parse(&args(&w)).unwrap().unwrap()
    }

    #[test]
    fn dry_run_prints_the_plan_and_the_command() {
        let f = Fake::new();
        let d = run_with(&wargs(&[]), &f);
        assert_eq!(d.code, 0, "{}", d.err);
        assert!(d.out.contains("Identity to confirm: 0123ABCD"));
        assert!(d.out.contains("--write --confirm '0123ABCD'"));
        assert!(d.out.contains("Generic Flash Disk, serial 0123ABCD"));
        let d = run_with(&wargs(&["--json"]), &f);
        let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(v["command"], "write-image");
        assert_eq!(v["dry_run"], true);
        assert_eq!(v["plan"]["identity"]["token"], "0123ABCD");
        assert!(v["plan"]["checks"].as_array().unwrap().len() >= 10);
        // A failing gate: exit 1, nothing written.
        let mut f = Fake::new();
        f.stick().read_only = true;
        let d = run_with(&wargs(&[]), &f);
        assert_eq!(d.code, 1);
        assert!(d.err.contains("FAIL") && d.err.contains("Nothing was written"));
    }

    #[test]
    fn write_needs_a_matching_confirmation() {
        let f = Fake::new();
        // Tests run without a terminal: no prompt, so --confirm is required.
        let d = run_with(&wargs(&["--write"]), &f);
        assert_eq!(d.code, 1);
        assert!(d.err.contains("--confirm '0123ABCD'"), "{}", d.err);
        let d = run_with(&wargs(&["--write", "--yes"]), &f);
        assert_eq!(d.code, 1);
        assert!(d.err.contains("--yes needs --confirm"));
        let d = run_with(&wargs(&["--write", "--confirm", "WRONG"]), &f);
        assert_eq!(d.code, 1);
        assert!(d.err.contains("does not match"));
        let d = run_with(&wargs(&["--write", "--confirm", "WRONG", "--json"]), &f);
        let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert!(v["error"].as_str().unwrap().contains("does not match"));
        // Failed gates refuse before the confirmation is even looked at.
        let mut f = Fake::new();
        f.stick().removable = false;
        f.stick().usb = false;
        let d = run_with(&wargs(&["--write", "--confirm", "0123ABCD"]), &f);
        assert_eq!(d.code, 1);
        assert!(
            d.err.contains("failed checks (removable or USB)"),
            "{}",
            d.err
        );
    }

    #[test]
    fn honest_states() {
        let base = Outcome {
            written_bytes: 4096,
            total_bytes: 8192,
            flushed: true,
            stopped: true,
            verify: None,
            error: None,
            seconds: 1.0,
        };
        assert!(state_of(&base, true).contains("partial image and is not bootable"));
        let none = Outcome {
            written_bytes: 0,
            ..base.clone()
        };
        assert!(state_of(&none, true).starts_with("unchanged"));
        let done = Outcome {
            written_bytes: 8192,
            stopped: false,
            verify: Some(exec::Verify {
                compared_bytes: 8192,
                mismatched_blocks: 0,
                first_mismatch: None,
                ok: true,
            }),
            ..base.clone()
        };
        assert!(state_of(&done, true).starts_with("complete"));
        let bad = Outcome {
            verify: Some(exec::Verify {
                compared_bytes: 8192,
                mismatched_blocks: 2,
                first_mismatch: Some(4100),
                ok: false,
            }),
            ..done.clone()
        };
        assert!(state_of(&bad, true).starts_with("BAD"));
        let unverified = Outcome {
            verify: None,
            ..done
        };
        assert!(state_of(&unverified, false).contains("not verified"));
    }
}
