// SPDX-License-Identifier: GPL-3.0-or-later
//! In-process entry points for the desktop app: every command as a function that
//! returns its output instead of printing it.
//!
//! Provenance: original code; it only dispatches to the command modules.
//! [`run`] takes the same arguments as the `drivesalvage` binary (without the
//! program name) and runs any command except a real `image` run, which needs a
//! caller-owned stop flag and a progress sink: use [`image`] for that. The
//! same allow-list, policy and safety gates apply as on the command line.

use std::io::Write;
use std::sync::atomic::AtomicBool;

use crate::args::{self, Command};
use crate::Done;

/// Run one command (`identify`, `logs`, `map`, `disc`, `inspect`, `convert`,
/// `master`, `optical`, `dsr`, `vdrive`, `cd`, `nand`, `image --dry-run`).
pub fn run(argv: &[String]) -> Done {
    match args::parse(argv) {
        Ok(Command::Help) => Done::ok(args::HELP.to_owned()),
        Ok(Command::Version) => Done::ok(format!("drivesalvage {}", crate::version_line())),
        Ok(Command::Run(t)) => target(&t),
        Ok(Command::MapStats(a)) => crate::map::stats(&a),
        Ok(Command::MapCheck(p)) => crate::map::check(&p),
        Ok(Command::Image(a)) if a.run.dry_run => {
            crate::imaging::dry_run(&a, &drivesalvage_image::LinuxProbe::default())
        }
        Ok(Command::Image(_)) => Done::fail("image: use api::image for a real run"),
        Ok(Command::NandReconstruct(a)) => crate::nand::reconstruct(&a),
        Ok(Command::NandSynth(a)) => crate::nand::synth(&a),
        Ok(Command::CdCheck(a)) => crate::cd::check(&a),
        Ok(Command::Disc(a)) => crate::disc::run(&a),
        // No signal handlers in the caller's process: no cancel, no progress.
        Ok(Command::Disk(a)) => crate::disk::run_with(&a, &|| false, &mut std::io::sink()),
        Ok(Command::Android(a)) => crate::android::run_with(&a, &|| false, &mut std::io::sink()),
        Ok(Command::Raid(a)) => crate::raid::run_with(&a, &|| false, &mut std::io::sink()),
        Ok(Command::Unlock(a)) => crate::unlock::run_with(&a, &|| false, &mut std::io::sink()),
        Ok(Command::Inspect(a)) => crate::convert::inspect_cmd(&a),
        Ok(Command::Convert(a)) => crate::convert::convert_cmd(&a),
        Ok(Command::Master(a)) => crate::master::master_cmd(&a),
        Ok(Command::Optical(a)) => crate::optical::run(&a),
        Ok(Command::Dsr(a)) => crate::dsr::run(&a),
        // A daemon or a foreground drive would serve until a signal: not here.
        Ok(Command::Vdrive(a))
            if a.iter().any(|w| w == "--foreground")
                || (a.first().map(String::as_str) == Some("daemon")
                    && !a.iter().any(|w| w == "--stop")) =>
        {
            Done::fail("vdrive: the daemon and --foreground do not run in-process")
        }
        Ok(Command::Vdrive(a)) => crate::vdrive::run(&a),
        // No signal handlers in the caller's process: no cancel, no progress.
        Ok(Command::Ecc(a)) => ecc(&a, &AtomicBool::new(false), &|_| {}),
        Ok(Command::Diagnose(a)) => crate::diagnose::run_diagnose(&a),
        Ok(Command::Firmware(a)) => crate::diagnose::run_firmware(&a),
        Ok(Command::Db(a)) => crate::diagnose::run_db(&a),
        Ok(Command::ImageTool(c, a)) => crate::imagetools::run(&c, &a),
        Ok(Command::Audio(a)) if a.first().map(String::as_str) == Some("rip") => {
            Done::fail("audio rip: use api::audio for a rip")
        }
        Ok(Command::Audio(a)) => crate::audio::run_with(&a, &|| false, &mut std::io::sink()),
        Ok(Command::Dv(a))
            if matches!(
                a.first().map(String::as_str),
                Some("capture" | "recover" | "convert")
            ) =>
        {
            Done::fail("dv capture/recover/convert: use api::dv")
        }
        Ok(Command::Dv(a)) => crate::dv::run_with(&a, &|| false, &mut std::io::sink()),
        // No signal handlers in the caller's process: no cancel, no progress.
        Ok(Command::SalvageFile(a)) => match crate::salvage_file::parse(&a) {
            Ok(Some((o, json, _))) => crate::salvage_file::run_with(
                &o,
                json,
                crate::salvage_file::ProgressMode::None,
                &AtomicBool::new(false),
            ),
            Ok(None) => Done::ok(crate::salvage_file::HELP.to_owned()),
            Err(e) => Done {
                out: String::new(),
                err: e,
                code: 2,
            },
        },
        Ok(Command::Tape(a)) if a.first().map(String::as_str) == Some("read") => {
            Done::fail("tape read: run it from the command line")
        }
        Ok(Command::Tape(a)) => crate::scsitape::run_with(&a, &|| false, &mut std::io::sink()),
        Ok(Command::Archive(a)) => match crate::archive::parse(&a) {
            Ok(Some(crate::archive::ArchiveCmd::Run(..))) => {
                Done::fail("archive run/retry: use api::archive_batch")
            }
            Ok(Some(c)) => crate::archive::execute(&c),
            Ok(None) => Done::ok(crate::archive::HELP.to_owned()),
            Err(e) => Done {
                out: String::new(),
                err: e,
                code: 2,
            },
        },
        // No signal handlers in the caller's process: no cancel, no progress.
        Ok(Command::ArchiveCheck(a)) => {
            crate::archive_check::run_with(&a, &|| false, &mut std::io::sink())
        }
        // No standard input in process: secrets go through
        // drivesalvage_notify::Secrets directly.
        Ok(Command::Alert(a)) => crate::alert::run_with(&a, &mut std::io::empty()),
        Ok(Command::Loader(a)) => crate::loader::run(&a),
        // `service run` serves until a signal; the app uses
        // `crate::service::{enable, disable, client}` instead.
        #[cfg(unix)]
        Ok(Command::Service(a)) if a.first().map(String::as_str) == Some("run") => {
            Done::fail("service run: start it with `service enable` (systemd) instead")
        }
        #[cfg(unix)]
        Ok(Command::Service(a)) => crate::service::run(&a),
        #[cfg(not(unix))]
        Ok(Command::Service(_)) => Done::fail("the background service needs Linux"),
        Ok(Command::Burn(a)) => crate::burn::run(&a),
        Ok(Command::Quality(a)) => crate::quality::run(&a),
        Ok(Command::WriteImage(a)) => crate::write_image::run(&a),
        // No signal handlers in the caller's process: no cancel, no progress.
        Ok(Command::Zfs(a)) => crate::zfs::run_with(&a, &|| false, &mut std::io::sink()),
        // No signal handlers in the caller's process: no cancel, no
        // progress; `backup cat` writes nowhere (use fbackup::browse::cat).
        Ok(Command::Backup(a)) => crate::fbackup::run_with(&a, &|| false, &mut std::io::sink()),
        Ok(Command::Unpack(a)) => crate::unpack::run_with(&a, &|| false, &mut std::io::sink()),
        Ok(Command::Floppy(a)) => crate::floppy::run_with(&a, &|| false, &mut std::io::sink()),
        Ok(Command::Acronis(a)) => crate::acronis::run_with(&a, &|| false, &mut std::io::sink()),
        Err(msg) => Done {
            out: String::new(),
            err: msg,
            code: 2,
        },
    }
}

/// `audio info|rip|verify ...` (arguments after `audio`). `stop` ends a rip
/// cleanly (nothing is kept), like Ctrl-C on the command line. With
/// `--progress jsonl`, `live` receives JSON Lines (`progress`, `event`); the
/// final result is in the returned [`Done`].
pub fn audio(argv: &[String], stop: &AtomicBool, live: &mut dyn Write) -> Done {
    use std::sync::atomic::Ordering;
    crate::audio::run_with(argv, &|| stop.load(Ordering::Relaxed), live)
}

/// `dv list|status|control|capture|recover|convert|info|avi ...` (arguments
/// after `dv`). `stop` ends a capture, recovery or conversion cleanly (the
/// project is saved), like Ctrl-C on the command line. With `--progress
/// jsonl`, `live` receives JSON Lines (`progress`, `event`); the final
/// result is in the returned [`Done`]. For the Tape capture page.
pub fn dv(argv: &[String], stop: &AtomicBool, live: &mut dyn Write) -> Done {
    use std::sync::atomic::Ordering;
    crate::dv::run_with(argv, &|| stop.load(Ordering::Relaxed), live)
}

/// `disk parts|files|extract|info ...` (arguments after `disk`). `stop`
/// ends a search or an extraction after the current file. With `--progress
/// jsonl`, `live` receives JSON Lines (`progress`); the final result is in
/// the returned [`Done`]. For typed results use [`crate::disk`] directly.
pub fn disk(argv: &[String], stop: &AtomicBool, live: &mut dyn Write) -> Done {
    use std::sync::atomic::Ordering;
    crate::disk::run_with(argv, &|| stop.load(Ordering::Relaxed), live)
}

/// `zfs info|labels|uberblocks|datasets|ls|extract|scan ...` (arguments
/// after `zfs`). `stop` ends a verification, extraction or scan after the
/// current file or chunk. With `--progress jsonl`, `live` receives JSON
/// Lines (`progress`). For typed results use [`crate::zfs`] directly.
pub fn zfs(argv: &[String], stop: &AtomicBool, live: &mut dyn Write) -> Done {
    use std::sync::atomic::Ordering;
    crate::zfs::run_with(argv, &|| stop.load(Ordering::Relaxed), live)
}

/// `unpack info|list|extract ...` (arguments after `unpack`). `stop` ends a
/// listing or extraction after the current block (files written so far are
/// kept). With `--progress jsonl`, `live` receives JSON Lines (`progress`).
/// For typed results use [`crate::unpack::unpack`] directly.
pub fn unpack(argv: &[String], stop: &AtomicBool, live: &mut dyn Write) -> Done {
    use std::sync::atomic::Ordering;
    crate::unpack::run_with(argv, &|| stop.load(Ordering::Relaxed), live)
}

/// `archive run|retry` on a real drive in process, for the Disc library page:
/// `stop` ends the batch between steps (a disc stopped mid-read keeps its
/// project), `events` receives its progress, `log` writes each disc's work
/// log (see [`crate::archive::engine::folder_log`]).
#[cfg(target_os = "linux")]
pub fn archive_batch(
    a: &crate::archive::RunArgs,
    stop: &AtomicBool,
    events: &mut dyn FnMut(Option<usize>, crate::archive::BatchEvent),
    log: &mut dyn FnMut(&std::path::Path, &str, serde_json::Value),
) -> Result<crate::archive::Summary, String> {
    use std::sync::atomic::Ordering;
    let stop = || stop.load(Ordering::Relaxed);
    let mut hooks = crate::archive::BatchHooks::new(&stop, events, log);
    crate::archive::runner::run_linux(a, &mut hooks)
}

/// `archive check LIB ...` (the words after `check`): `stop` ends the
/// check after the current file (the next run goes on from there); with
/// `--progress jsonl`, `live` receives JSON Lines. For typed results use
/// [`drivesalvage_archive::check::run`] directly.
pub fn archive_check(argv: &[String], stop: &AtomicBool, live: &mut dyn Write) -> Done {
    use std::sync::atomic::Ordering;
    crate::archive_check::run_with(argv, &|| stop.load(Ordering::Relaxed), live)
}

/// `image SOURCE DEST MAPFILE ...` (a real run, or a dry run). `stop` ends the
/// run cleanly (the mapfile is saved), like the first Ctrl-C on the command
/// line. With `--progress jsonl`, `live` receives JSON Lines (`progress`,
/// `event`); the final result is in the returned [`Done`].
pub fn image(argv: &[String], stop: &AtomicBool, live: &mut dyn Write) -> Done {
    let mut full = vec!["image".to_owned()];
    full.extend_from_slice(argv);
    match args::parse(&full) {
        Ok(Command::Image(a)) if a.run.dry_run => {
            crate::imaging::dry_run(&a, &drivesalvage_image::LinuxProbe::default())
        }
        Ok(Command::Image(a)) => {
            crate::image_run::run(&a, &drivesalvage_image::LinuxProbe::default(), stop, live)
        }
        Ok(_) => Done::fail("not an image command"),
        Err(msg) => Done {
            out: String::new(),
            err: msg,
            code: 2,
        },
    }
}

/// `ecc create|augment|verify|repair|info ...` (the words after `ecc`) with a
/// caller-owned stop flag (partial outputs are removed) and a progress
/// callback (called from worker threads).
pub fn ecc(
    argv: &[String],
    stop: &AtomicBool,
    progress: &(dyn Fn(&drivesalvage_ecc::Progress) + Sync),
) -> Done {
    match crate::ecc::parse(argv) {
        Ok(None) => Done::ok(args::HELP.to_owned()),
        Ok(Some((c, common))) => {
            let ctl = drivesalvage_ecc::Control {
                cancel: Some(stop),
                progress: Some(progress),
                threads: common.threads,
            };
            match crate::ecc::execute(&c, &common, &ctl) {
                Ok(d) => d,
                Err(_) if stop.load(std::sync::atomic::Ordering::Relaxed) => {
                    Done::fail("Cancelled; partial outputs were removed")
                }
                Err(e) => Done::fail(e),
            }
        }
        Err(msg) => Done {
            out: String::new(),
            err: msg,
            code: 2,
        },
    }
}

/// `identify` / `logs` on an ATA or NVMe device, returned instead of printed.
#[cfg(target_os = "linux")]
fn target(t: &args::Target) -> Done {
    match crate::open_and_execute(t) {
        Ok((iface, outcome)) => {
            let (text, code) = crate::finish(t, iface, &outcome);
            Done {
                out: text,
                err: String::new(),
                code,
            }
        }
        Err((msg, code)) => Done {
            out: String::new(),
            err: msg,
            code,
        },
    }
}

#[cfg(not(target_os = "linux"))]
fn target(t: &args::Target) -> Done {
    Done::fail(format!(
        "{}: device access is only implemented on Linux",
        t.device.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    fn s(a: &[&str]) -> Vec<String> {
        a.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn usage_errors_are_code_2() {
        assert_eq!(run(&s(&["nope"])).code, 2);
        assert_eq!(run(&s(&["audio", "rip", "/dev/x", "-o", "d"])).code, 1);
        assert_eq!(
            audio(&s(&["rip"]), &AtomicBool::new(false), &mut Vec::new()).code,
            2
        );
        assert_eq!(
            image(&s(&["a"]), &AtomicBool::new(false), &mut Vec::new()).code,
            2
        );
    }

    #[test]
    fn image_runs_in_process_with_jsonl_progress() {
        let tmp = TempDir::new("api-image");
        let data: Vec<u8> = (0..(1u32 << 18)).map(|i| (i * 7) as u8).collect();
        std::fs::write(tmp.join("src.img"), &data).unwrap();
        let argv = s(&[
            tmp.join("src.img").to_str().unwrap(),
            tmp.join("out.img").to_str().unwrap(),
            tmp.join("out.map").to_str().unwrap(),
            "--progress",
            "jsonl",
            "--allow-unverified-placement",
        ]);
        let mut live = Vec::new();
        let d = image(&argv, &AtomicBool::new(false), &mut live);
        assert_eq!(d.code, 0, "{} {}", d.out, d.err);
        assert_eq!(std::fs::read(tmp.join("out.img")).unwrap(), data);
        let text = String::from_utf8(live).unwrap();
        assert!(text.lines().any(|l| l.contains("\"type\":\"progress\"")));
        let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
        assert_eq!(v["type"], "result");
    }

    #[test]
    fn ecc_runs_in_process_and_long_runners_are_refused() {
        let tmp = TempDir::new("api-ecc");
        let data: Vec<u8> = (0..(2048u32 * 64)).map(|i| (i * 13) as u8).collect();
        let img = tmp.join("a.iso");
        std::fs::write(&img, &data).unwrap();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let progress = |_: &drivesalvage_ecc::Progress| {
            calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        };
        let i = img.to_str().unwrap();
        let d = ecc(
            &s(&["create", i, "--redundancy", "low"]),
            &AtomicBool::new(false),
            &progress,
        );
        assert_eq!(d.code, 0, "{}", d.err);
        assert!(tmp.join("a.iso.ecc").exists());
        assert!(calls.load(std::sync::atomic::Ordering::Relaxed) > 0);
        let v = run(&s(&[
            "ecc",
            "verify",
            i,
            "--ecc",
            tmp.join("a.iso.ecc").to_str().unwrap(),
        ]));
        assert_eq!(v.code, 0, "{} {}", v.out, v.err);
        // A stop that is already set cancels and leaves no output.
        let d = ecc(
            &s(&["create", i, "-o", tmp.join("b.ecc").to_str().unwrap()]),
            &AtomicBool::new(true),
            &|_| {},
        );
        assert_ne!(d.code, 0);
        assert!(!tmp.join("b.ecc").exists());
        assert_ne!(run(&s(&["vdrive", "daemon"])).code, 0);
        assert_ne!(run(&s(&["vdrive", "mount", i, "--foreground"])).code, 0);
    }
}
