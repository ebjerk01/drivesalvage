// SPDX-License-Identifier: GPL-3.0-or-later
//! drivesalvage command-line interface.
//!
//! Provenance: original code. Device access goes through `drivesalvage-transport`,
//! whose allow-list and read-only policy apply to every command. `map` and `image`
//! use `drivesalvage-image` (written from the public GNU ddrescue manual); `nand`
//! uses `drivesalvage-nand` (written from public textbooks and papers). `image`
//! reads its source only, and refuses a block-device source unless the operator
//! passes `--allow-device-source` (see [`image_run`]); `image --dry-run` opens
//! nothing.

/// In-process entry points for the desktop app (feat/ui2).
pub mod acronis;
pub mod alert;
pub mod android;
pub mod api;
pub mod archive;
pub mod archive_check;
mod args;
pub mod audio;
pub mod audio_compare;
pub mod audio_names;
pub mod burn;
mod cd;
mod collect;
mod convert;
pub mod desktop;
pub mod diagnose;
pub mod disc;
pub mod discsessions;
pub mod discsrc;
pub mod disk;
pub mod dsr;
pub mod dv;
pub mod ecc;
pub mod ecc_track;
pub mod fbackup;
mod files;
pub mod floppy;
mod image_run;
pub mod imagetools;
mod imaging;
pub mod loader;
mod map;
pub mod mapfeed;
mod master;
mod nand;
pub mod optical;
pub mod quality;
pub mod raid;
mod render;
pub mod salvage;
pub mod salvage_file;
pub mod scsidisk;
pub mod scsitape;
#[cfg(unix)]
pub mod service;
pub mod sg_source;
pub mod stall;
pub mod unlock;
pub mod unpack;
mod vdrive;
#[cfg(target_os = "linux")]
pub mod vdrive_os;
pub mod write_image;
pub mod zfs;

use std::process::ExitCode;

use serde::Serialize;

use args::{Command, Interface, Target};
use collect::{Report, StepError};

/// What a command prints and how it exits.
#[derive(Debug, Default)]
pub struct Done {
    /// Printed on standard output.
    pub out: String,
    /// Printed on standard error.
    pub err: String,
    /// Exit code: 0 success, 1 failure or refusal, 2 usage error, 3 stopped
    /// while the drive was not answering ([`stall::EXIT_STALLED`]); 74 when
    /// the report itself could not be written ([`Done::write_to`]).
    pub code: u8,
}

impl Done {
    pub fn ok(out: String) -> Done {
        Done {
            out,
            err: String::new(),
            code: 0,
        }
    }

    pub fn fail(err: impl Into<String>) -> Done {
        Done {
            out: String::new(),
            err: err.into(),
            code: 1,
        }
    }

    fn emit(self) -> ExitCode {
        ExitCode::from(self.write_to(&mut std::io::stdout(), &mut std::io::stderr()))
    }

    /// Writes the output and the error text and returns the exit code. A
    /// failed write (a full disk under a redirected stdout, a closed pipe) is
    /// not a panic: the work is done and its files are kept, only the report
    /// is lost, so the code becomes 74 (EX_IOERR) unless it already says
    /// failure.
    fn write_to(&self, out: &mut dyn std::io::Write, err: &mut dyn std::io::Write) -> u8 {
        let mut ok = true;
        for (text, to_stderr) in [(&self.out, false), (&self.err, true)] {
            if text.is_empty() {
                continue;
            }
            let nl = if text.ends_with('\n') { "" } else { "\n" };
            let r = if to_stderr {
                write!(err, "drivesalvage: {text}{nl}").and_then(|()| err.flush())
            } else {
                write!(out, "{text}{nl}").and_then(|()| out.flush())
            };
            ok &= r.is_ok();
        }
        match (ok, self.code) {
            (true, c) => c,
            (false, 0) => 74,
            (false, c) => c,
        }
    }
}

/// The JSON envelope fields shared by every command.
pub(crate) const TOOL: &str = "drivesalvage";
pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The git commit this binary was built from: the build environment's
/// `DRIVESALVAGE_GIT_COMMIT` (set by `scripts/release.sh`), if any.
pub const GIT_COMMIT: Option<&str> = option_env!("DRIVESALVAGE_GIT_COMMIT");

/// The version for people: `1.0.0-rc3 (commit 0123456789ab)`, or the bare
/// version when the build did not record a commit. Shown by `--version` and
/// the desktop app's About dialog.
pub fn version_line() -> String {
    match GIT_COMMIT.map(str::trim).filter(|c| !c.is_empty()) {
        Some(c) => format!("{VERSION} (commit {})", c.get(..12).unwrap_or(c)),
        None => VERSION.to_owned(),
    }
}

/// Serialise pretty JSON; serialising our own types cannot fail in practice.
pub(crate) fn to_json<T: Serialize>(v: &T) -> String {
    serde_json::to_string_pretty(v)
        .unwrap_or_else(|e| format!("{{\"serialization_error\": \"{e}\"}}"))
}

/// JSON envelope.
#[derive(Serialize)]
struct Output<'a> {
    tool: &'static str,
    version: &'static str,
    command: &'static str,
    device: String,
    interface: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<&'a Report>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fatal_error: Option<&'a StepError>,
}

pub fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    match args::parse(&argv) {
        Ok(Command::Help) => {
            println!("{}", args::HELP);
            println!("\nPolicy: {:?}", drivesalvage_core::Policy::default());
            ExitCode::SUCCESS
        }
        Ok(Command::Version) => {
            println!("drivesalvage {}", version_line());
            ExitCode::SUCCESS
        }
        Ok(Command::Run(t)) => run(&t),
        Ok(Command::MapStats(a)) => map::stats(&a).emit(),
        Ok(Command::MapCheck(p)) => map::check(&p).emit(),
        Ok(Command::Image(a)) if a.run.dry_run => {
            imaging::dry_run(&a, &drivesalvage_image::LinuxProbe::default()).emit()
        }
        Ok(Command::Image(a)) => {
            let stop = match drivesalvage_image::signal::install() {
                Ok(s) => s,
                Err(e) => {
                    return Done::fail(format!("cannot install the signal handlers: {e}")).emit()
                }
            };
            let probe = drivesalvage_image::LinuxProbe::default();
            let done = if a.run.progress == args::ProgressMode::Jsonl {
                image_run::run(&a, &probe, stop, &mut std::io::stdout())
            } else {
                image_run::run(&a, &probe, stop, &mut std::io::stderr())
            };
            done.emit()
        }
        Ok(Command::NandReconstruct(a)) => nand::reconstruct(&a).emit(),
        Ok(Command::NandSynth(a)) => nand::synth(&a).emit(),
        Ok(Command::CdCheck(a)) => cd::check(&a).emit(),
        Ok(Command::Disc(a)) => disc::run(&a).emit(),
        Ok(Command::Disk(a)) => disk::run(&a).emit(),
        Ok(Command::Android(a)) => android::run(&a).emit(),
        Ok(Command::Raid(a)) => raid::run(&a).emit(),
        Ok(Command::Unlock(a)) => unlock::run(&a).emit(),
        Ok(Command::Inspect(a)) => convert::inspect_cmd(&a).emit(),
        Ok(Command::Convert(a)) => convert::convert_cmd(&a).emit(),
        Ok(Command::Master(a)) => master::master_cmd(&a).emit(),
        Ok(Command::Optical(a)) => optical::run(&a).emit(),
        Ok(Command::Dsr(a)) => dsr::run(&a).emit(),
        Ok(Command::Vdrive(a)) => vdrive::run(&a).emit(),
        Ok(Command::Audio(a)) => audio::run(&a).emit(),
        Ok(Command::Dv(a)) => dv::run(&a).emit(),
        Ok(Command::SalvageFile(a)) => salvage_file::run(&a).emit(),
        Ok(Command::Tape(a)) => scsitape::run(&a).emit(),
        Ok(Command::Archive(a)) => archive::run(&a).emit(),
        Ok(Command::ArchiveCheck(a)) => archive_check::run(&a).emit(),
        Ok(Command::Alert(a)) => alert::run(&a).emit(),
        Ok(Command::Loader(a)) => loader::run(&a).emit(),
        #[cfg(unix)]
        Ok(Command::Service(a)) => service::run(&a).emit(),
        #[cfg(not(unix))]
        Ok(Command::Service(_)) => Done::fail("the background service needs Linux").emit(),
        Ok(Command::Ecc(a)) => ecc::run(&a).emit(),
        Ok(Command::Diagnose(a)) => diagnose::run_diagnose(&a).emit(),
        Ok(Command::Firmware(a)) => diagnose::run_firmware(&a).emit(),
        Ok(Command::Db(a)) => diagnose::run_db(&a).emit(),
        Ok(Command::ImageTool(c, a)) => imagetools::run(&c, &a).emit(),
        Ok(Command::Burn(a)) => burn::run(&a).emit(),
        Ok(Command::Quality(a)) => quality::run(&a).emit(),
        Ok(Command::WriteImage(a)) => write_image::run(&a).emit(),
        Ok(Command::Zfs(a)) => zfs::run(&a).emit(),
        Ok(Command::Backup(a)) => fbackup::run(&a).emit(),
        Ok(Command::Unpack(a)) => unpack::run(&a).emit(),
        Ok(Command::Floppy(a)) => floppy::run(&a).emit(),
        Ok(Command::Acronis(a)) => acronis::run(&a).emit(),
        Err(msg) => {
            eprintln!("drivesalvage: {msg}\n\n{}", args::HELP);
            ExitCode::from(2)
        }
    }
}

/// Format the outcome and choose the exit code: 0 if every step succeeded, 1 if
/// any step failed (partial results are still printed).
fn finish(t: &Target, iface: Interface, outcome: &Result<Report, StepError>) -> (String, u8) {
    let code = match outcome {
        Ok(r) if r.errors().is_empty() => 0,
        _ => 1,
    };
    let text = if t.json {
        let out = Output {
            tool: TOOL,
            version: VERSION,
            command: t.op.name(),
            device: t.device.display().to_string(),
            interface: iface.name(),
            result: outcome.as_ref().ok(),
            fatal_error: outcome.as_ref().err(),
        };
        to_json(&out)
    } else {
        let head = format!(
            "{:<22}{} ({})\n",
            "Device:",
            t.device.display(),
            match iface {
                Interface::Ata => "ATA via SAT",
                Interface::Nvme => "NVMe",
                Interface::Scsi => "SCSI",
            }
        );
        match outcome {
            Ok(r) => head + &render::render(r),
            Err(e) => format!("{head}{} failed: {}", e.step, e.error),
        }
    };
    (text, code)
}

/// Opens the device of `identify`/`logs` read-only, works out the interface
/// (an sd/sg node without `--type` is classified by
/// [`scsidisk::detect`]) and runs the queries. `Err` is a message and an
/// exit code for a failure before any query.
#[cfg(target_os = "linux")]
pub(crate) fn open_and_execute(
    t: &Target,
) -> Result<(Interface, Result<Report, StepError>), (String, u8)> {
    use drivesalvage_transport::linux::{DeviceKind, LinuxDevice};

    let kind = match t.interface {
        Some(Interface::Ata | Interface::Scsi) => DeviceKind::AtaSat,
        Some(Interface::Nvme) => DeviceKind::Nvme,
        None => match DeviceKind::from_path(&t.device) {
            Some(k) => k,
            None => {
                return Err((
                    format!(
                        "cannot tell whether {} is ATA, NVMe or SCSI; use --type ata|nvme|scsi",
                        t.device.display()
                    ),
                    2,
                ))
            }
        },
    };
    match kind {
        DeviceKind::Mmc => {
            return Err((
                format!(
                    "{} is an optical drive; use drivesalvage optical identify",
                    t.device.display()
                ),
                2,
            ))
        }
        DeviceKind::Tape => {
            return Err((
                format!(
                    "{} is a tape drive; use drivesalvage tape identify",
                    t.device.display()
                ),
                2,
            ))
        }
        _ => {}
    }
    let mut dev = LinuxDevice::open(&t.device, kind).map_err(|e| {
        let hint = if e.kind() == std::io::ErrorKind::PermissionDenied {
            " (run it as root: the device node and the passthrough commands need it)"
        } else {
            ""
        };
        (
            format!("cannot open {} read-only: {e}{hint}", t.device.display()),
            1,
        )
    })?;
    let iface = match (t.interface, kind) {
        (Some(i), _) => i,
        (None, DeviceKind::Nvme) => Interface::Nvme,
        (None, _) => scsidisk::detect(&mut dev).interface,
    };
    let nsid = dev.nvme_namespace_id();
    let mut outcome = collect::execute(&mut dev, t.op, iface, nsid);
    if let Ok(Report::ScsiIdentify(r)) = &mut outcome {
        r.transport = scsidisk::node_name(&t.device)
            .and_then(|n| scsidisk::transport_path(std::path::Path::new("/sys"), &n));
    }
    if let Ok(Report::AtaIdentify(r)) = &mut outcome {
        r.connection = usb_connection(&t.device, r.identify.trim_supported);
    }
    Ok((iface, outcome))
}

/// The USB bridge in front of a disk, named from `db/bridges.yaml` by its USB
/// ID, and whether this system sends TRIM through it (sysfs
/// `queue/discard_max_bytes`, 0 when the kernel will not). `None` when the
/// disk is not on USB.
#[cfg(target_os = "linux")]
fn usb_connection(dev: &std::path::Path, trim_supported: bool) -> Option<String> {
    let id = optical::usb_id_of(dev)?;
    let bridge = match drivesalvage_diag::db::Db::builtin().usb_bridge(&id) {
        Some(b) => format!("USB, through the {} (USB {id})", b.name),
        None => format!("USB, through a bridge (USB {id}, not in the database)"),
    };
    let no_discard = scsidisk::node_name(dev)
        .and_then(|n| {
            std::fs::read_to_string(format!("/sys/class/block/{n}/queue/discard_max_bytes")).ok()
        })
        .is_some_and(|s| s.trim() == "0");
    Some(if trim_supported && no_discard {
        format!(
            "{bridge}; the kernel sends no TRIM to the disk this way (discard is off for \
             the device), so deleted data is not trimmed while it is attached here"
        )
    } else {
        bridge
    })
}

#[cfg(target_os = "linux")]
fn run(t: &Target) -> ExitCode {
    let (iface, outcome) = match open_and_execute(t) {
        Ok(x) => x,
        Err((msg, code)) => {
            eprintln!("drivesalvage: {msg}");
            return ExitCode::from(code);
        }
    };
    let (text, code) = finish(t, iface, &outcome);
    if outcome.is_err() && !t.json {
        eprintln!("{text}");
        if let Err(e) = &outcome {
            if e.error.contains("Operation not permitted") {
                eprintln!("hint: passthrough commands need root (CAP_SYS_RAWIO / CAP_SYS_ADMIN)");
            }
        }
    } else {
        println!("{text}");
    }
    ExitCode::from(code)
}

#[cfg(not(target_os = "linux"))]
fn run(t: &Target) -> ExitCode {
    let _ = finish;
    eprintln!(
        "drivesalvage: {}: device access is only implemented on Linux",
        t.device.display()
    );
    ExitCode::FAILURE
}

/// Helpers for tests: temporary directories only, never devices.
#[cfg(test)]
pub(crate) mod testutil {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A fresh directory under the system temp dir, removed on drop.
    pub struct TempDir(PathBuf);

    impl TempDir {
        pub fn new(tag: &str) -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let p = std::env::temp_dir().join(format!(
                "drivesalvage-cli-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).expect("create temp dir");
            TempDir(p)
        }

        pub fn path(&self) -> &Path {
            &self.0
        }

        pub fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    /// A writer on a full disk.
    struct Full;
    impl std::io::Write for Full {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from_raw_os_error(28)) // ENOSPC
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_report_that_cannot_be_written_is_an_exit_code_not_a_panic() {
        let ok = super::Done::ok("{}".to_owned());
        assert_eq!(ok.write_to(&mut Full, &mut Vec::new()), 74);
        let failed = super::Done::fail("no space left");
        assert_eq!(failed.write_to(&mut Vec::new(), &mut Full), 1);
        let mut out = Vec::new();
        assert_eq!(ok.write_to(&mut out, &mut Vec::new()), 0);
        assert_eq!(out, b"{}\n");
    }

    use super::*;
    use crate::args::Op;
    use crate::collect::tests::ata_identify_data;
    use drivesalvage_transport::mock::{MockReply, MockTransport};
    use drivesalvage_transport::AtaCommand;

    fn target(json: bool) -> Target {
        Target {
            op: Op::Identify,
            device: "/dev/mock".into(),
            json,
            interface: Some(Interface::Ata),
        }
    }

    #[test]
    fn json_output_labels_guess() {
        let mut m = MockTransport::new().on_ata(
            AtaCommand::identify_device(),
            MockReply::Data(ata_identify_data(true)),
        );
        let outcome = collect::execute(&mut m, Op::Identify, Interface::Ata, None);
        let (text, code) = finish(&target(true), Interface::Ata, &outcome);
        assert_eq!(code, 0);
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["command"], "identify");
        assert_eq!(v["interface"], "ata");
        let id = &v["result"]["identify"];
        assert_eq!(id["model"], "Samsung SSD 870 EVO 1TB");
        assert_eq!(id["rotation"]["kind"], "non_rotating");
        let g = &v["result"]["controller_guess"];
        assert_eq!(g["is_guess"], true);
        assert_eq!(g["confidence"], "medium");
        assert!(v.get("fatal_error").is_none());
    }

    #[test]
    fn json_fatal_error() {
        let mut m = MockTransport::new();
        let outcome = collect::execute(&mut m, Op::Identify, Interface::Ata, None);
        let (text, code) = finish(&target(true), Interface::Ata, &outcome);
        assert_eq!(code, 1);
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["fatal_error"]["step"], "IDENTIFY DEVICE");
        assert!(v.get("result").is_none());
    }

    #[test]
    fn text_output_has_device_header() {
        let mut m = MockTransport::new().on_ata(
            AtaCommand::identify_device(),
            MockReply::Data(ata_identify_data(true)),
        );
        let outcome = collect::execute(&mut m, Op::Identify, Interface::Ata, None);
        let (text, _) = finish(&target(false), Interface::Ata, &outcome);
        assert!(text.starts_with("Device:"));
        assert!(text.contains("ATA via SAT"));
    }
}
