// SPDX-License-Identifier: GPL-3.0-or-later
//! Desktop services that hold an optical drive: a file system on the disc
//! mounted by udisks (the desktop's automount), and processes with the
//! device open (GNOME's `gvfsd-cdda` keeps `/dev/srN` open for an audio CD).
//! Burners and raw reads then fail with "device busy", or get interrupted.
//!
//! [`scan`] finds them without touching the drive: the mount table
//! (`/proc/self/mountinfo`, by device number) and every process's open
//! files (`/proc/PID/fd`, like fuser). [`release`] asks the services to let
//! go the polite way, only when the user passes `--release-desktop`: the
//! udisks2 D-Bus `Filesystem.Unmount` method (through `gdbus`, or
//! `udisksctl` when that is missing) and gvfs's `gio mount -u cdda://srN/`.
//! Nothing is ever killed.
//!
//! The system's own probe of a new disc is waited for, not released: udev
//! runs blkid (the file system probe) and cdrom_id on every inserted disc,
//! and on a damaged disc their reads can take minutes. [`system_probe`]
//! finds a udev worker (`(udev-worker)`, or a child `systemd-udevd` on older
//! systems), `blkid`, `cdrom_id`, `ata_id` or `scsi_id` that has the drive
//! open (when its files can be read, that is, as root); a helper naming the
//! drive on its command line; or a udev worker while udev has events queued
//! (`/run/udev/queue`) and the drive has requests in flight
//! (`/sys/class/block/NAME/inflight`). [`claim`] then says "the system is
//! still reading the disc (udev probe), waiting" and waits up to
//! `DRIVESALVAGE_PROBE_WAIT` seconds (default 300). docs/SAFETY.md shows an
//! optional udev rule that keeps blkid off recovery drives.
//!
//! Provenance: original code. Linux proc(5) (`mountinfo` fields, `fd`
//! links); the udisks2 D-Bus API reference
//! (org.freedesktop.UDisks2.Filesystem.Unmount, object paths
//! /org/freedesktop/UDisks2/block_devices/NAME); the gio(1) manual (`gio
//! mount -u`); the gvfs cdda backend's `cdda://` URI as the desktop shows it.
//! The udev probe: udev(7) and systemd-udevd.service(8) (workers, the
//! builtin blkid, the /run/udev/queue flag that `udevadm settle` waits on);
//! the kernel's block sysfs `inflight` file (Documentation/ABI/stable/
//! sysfs-block); proc(5) `stat` (the parent pid) and `cmdline`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde::Serialize;

/// A process that has the device open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Holder {
    pub pid: u32,
    /// Its command name (`/proc/PID/comm`).
    pub command: String,
}

impl Holder {
    /// GNOME's audio CD backend.
    pub fn is_gvfs_cdda(&self) -> bool {
        self.command.starts_with("gvfsd-cdda")
    }

    /// The system's disc probe: a udev worker or a helper it runs.
    pub fn is_system_probe(&self) -> bool {
        PROBE_HELPERS.contains(&self.command.as_str()) || is_udev_worker_name(&self.command)
    }
}

/// Programs udev runs on a new disc.
const PROBE_HELPERS: [&str; 4] = ["blkid", "cdrom_id", "ata_id", "scsi_id"];

fn is_udev_worker_name(comm: &str) -> bool {
    comm == "(udev-worker)" || comm == "systemd-udevd"
}

/// What [`claim`] says while it waits for the system's probe.
pub const PROBE_MESSAGE: &str = "the system is still reading the disc (udev probe), waiting";

/// Default longest wait for the probe, in seconds
/// (`DRIVESALVAGE_PROBE_WAIT` changes it; 0 does not wait).
pub const DEFAULT_PROBE_WAIT: u64 = 300;

/// A file system from the disc, mounted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Mount {
    pub mount_point: String,
    pub fs_type: String,
}

/// What holds the drive.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DesktopUse {
    pub mounts: Vec<Mount>,
    pub holders: Vec<Holder>,
}

impl DesktopUse {
    pub fn is_empty(&self) -> bool {
        self.mounts.is_empty() && self.holders.is_empty()
    }

    /// What to tell the user, naming the drive.
    pub fn message(&self, device: &Path) -> String {
        let mut m = format!("the desktop is using {}:", device.display());
        for x in &self.mounts {
            let _ = write!(
                m,
                " a {} file system is mounted at {};",
                x.fs_type, x.mount_point
            );
        }
        for h in &self.holders {
            let _ = write!(m, " {} (pid {}) has it open;", h.command, h.pid);
        }
        m.pop();
        let _ = write!(
            m,
            ". Reads and burns can fail with 'busy' or be interrupted. Unmount the disc in the \
             file manager (and close audio CD views), or add --release-desktop to ask udisks \
             and gvfs to let go of it (docs/SAFETY.md)"
        );
        m
    }
}

/// Major and minor of a Linux `dev_t` (glibc's encoding).
pub fn major_minor(rdev: u64) -> (u64, u64) {
    let major = ((rdev >> 8) & 0xfff) | ((rdev >> 32) & !0xfff);
    let minor = (rdev & 0xff) | ((rdev >> 12) & !0xff);
    (major, minor)
}

/// Mounts of device `maj:min` in a `mountinfo` text (proc(5): field 3 is
/// MAJ:MIN, field 5 the mount point; after the ` - ` separator come the
/// file-system type and the source). Mount points have `\040`-style escapes.
pub fn mounts_of(mountinfo: &str, major: u64, minor: u64) -> Vec<Mount> {
    let want = format!("{major}:{minor}");
    let mut out = Vec::new();
    for line in mountinfo.lines() {
        let Some((head, tail)) = line.split_once(" - ") else {
            continue;
        };
        let f: Vec<&str> = head.split(' ').collect();
        if f.len() < 5 || f[2] != want {
            continue;
        }
        out.push(Mount {
            mount_point: unescape(f[4]),
            fs_type: tail.split(' ').next().unwrap_or("?").to_string(),
        });
    }
    out
}

fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            let v = (b[i + 1] - b'0') * 64 + (b[i + 2] - b'0') * 8 + (b[i + 3] - b'0');
            out.push(v);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Processes under `proc` (normally `/proc`) with `device` open, except
/// `own_pid`. Processes whose files cannot be read (other users) are
/// skipped.
pub fn holders_of(proc: &Path, device: &Path, own_pid: u32) -> Vec<Holder> {
    let target = std::fs::canonicalize(device).unwrap_or_else(|_| device.to_path_buf());
    let mut out = Vec::new();
    let Ok(dir) = std::fs::read_dir(proc) else {
        return out;
    };
    for e in dir.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if pid == own_pid {
            continue;
        }
        let Ok(fds) = std::fs::read_dir(e.path().join("fd")) else {
            continue;
        };
        let open = fds
            .flatten()
            .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|l| l == target || l == device));
        if open {
            let command = std::fs::read_to_string(e.path().join("comm"))
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| "?".into());
            out.push(Holder { pid, command });
        }
    }
    out.sort_by_key(|h| h.pid);
    out
}

/// The parent pid in a `/proc/PID/stat` line.
fn parent_pid(stat: &str) -> Option<u32> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// Whether a sysfs `inflight` file shows requests in flight.
fn busy(inflight: &str) -> bool {
    inflight
        .split_whitespace()
        .any(|n| n.parse::<u64>().is_ok_and(|n| n > 0))
}

/// The system's probe holding `device`, under `proc` (normally `/proc`),
/// `sys_block` (`/sys/class/block`) and with `udev_queue` (`/run/udev/queue`)
/// as udev's flag for queued events. See the module docs for the rules.
pub fn probes_of(
    proc: &Path,
    sys_block: &Path,
    udev_queue: &Path,
    device: &Path,
    own_pid: u32,
) -> Vec<Holder> {
    let target = std::fs::canonicalize(device).unwrap_or_else(|_| device.to_path_buf());
    let name = kernel_name(device);
    let in_flight =
        std::fs::read_to_string(sys_block.join(&name).join("inflight")).is_ok_and(|s| busy(&s));
    let queued = udev_queue.exists();
    let mut out = Vec::new();
    let Ok(dir) = std::fs::read_dir(proc) else {
        return out;
    };
    for e in dir.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if pid == own_pid {
            continue;
        }
        let Ok(comm) = std::fs::read_to_string(e.path().join("comm")) else {
            continue;
        };
        let command = comm.trim().to_string();
        let helper = PROBE_HELPERS.contains(&command.as_str());
        let worker = command == "(udev-worker)"
            || (command == "systemd-udevd"
                && std::fs::read_to_string(e.path().join("stat"))
                    .ok()
                    .and_then(|s| parent_pid(&s))
                    .is_some_and(|pp| pp > 1));
        if !helper && !worker {
            continue;
        }
        // By its open files, when they can be read (as root).
        if let Ok(fds) = std::fs::read_dir(e.path().join("fd")) {
            if fds
                .flatten()
                .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|l| l == target || l == device))
            {
                out.push(Holder { pid, command });
            }
            continue;
        }
        // A helper naming the drive on its command line.
        let names_it = std::fs::read(e.path().join("cmdline")).is_ok_and(|c| {
            c.split(|&b| b == 0).any(|a| {
                let a = Path::new(std::str::from_utf8(a).unwrap_or(""));
                a == device || a == target || (!name.is_empty() && a.ends_with(&name))
            })
        });
        if (helper && names_it) || (worker && queued && in_flight) {
            out.push(Holder { pid, command });
        }
    }
    out.sort_by_key(|h| h.pid);
    out
}

/// The system's probe holding `device` on this system.
pub fn system_probe(device: &Path) -> Vec<Holder> {
    probes_of(
        Path::new("/proc"),
        Path::new("/sys/class/block"),
        Path::new("/run/udev/queue"),
        device,
        std::process::id(),
    )
}

/// How the wait for the system's probe ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeWaited {
    /// No probe was running.
    Nothing,
    /// It finished after about this many seconds.
    Finished(u64),
    /// Still running at the time limit.
    TimedOut(Vec<Holder>),
    /// The caller stopped the wait.
    Stopped,
}

/// The longest wait for the probe: `DRIVESALVAGE_PROBE_WAIT` seconds, or
/// [`DEFAULT_PROBE_WAIT`].
pub fn probe_wait_limit() -> std::time::Duration {
    let s = std::env::var("DRIVESALVAGE_PROBE_WAIT")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_PROBE_WAIT);
    std::time::Duration::from_secs(s)
}

/// Waits while `probe` finds the system's probe on `device`, up to `limit`,
/// looking every `poll`; says [`PROBE_MESSAGE`] through `note` once when it
/// starts waiting. Never stops or kills the probe.
pub fn wait_for_probe_with(
    device: &Path,
    limit: std::time::Duration,
    poll: std::time::Duration,
    probe: &mut dyn FnMut(&Path) -> Vec<Holder>,
    sleep: &mut dyn FnMut(std::time::Duration),
    note: &mut dyn FnMut(&str),
    stop: &dyn Fn() -> bool,
) -> ProbeWaited {
    let mut found = probe(device);
    if found.is_empty() {
        return ProbeWaited::Nothing;
    }
    let who: Vec<String> = found
        .iter()
        .map(|h| format!("{} pid {}", h.command, h.pid))
        .collect();
    note(&format!(
        "{}: {PROBE_MESSAGE} for up to {} s ({}; drivesalvage never stops it)",
        device.display(),
        limit.as_secs(),
        who.join(", ")
    ));
    let mut waited = std::time::Duration::ZERO;
    while !found.is_empty() {
        if stop() {
            return ProbeWaited::Stopped;
        }
        if waited >= limit {
            return ProbeWaited::TimedOut(found);
        }
        let step = poll
            .min(limit - waited)
            .max(std::time::Duration::from_millis(1));
        sleep(step);
        waited += step;
        found = probe(device);
    }
    note(&format!(
        "{}: the system's probe finished after {} s",
        device.display(),
        waited.as_secs()
    ));
    ProbeWaited::Finished(waited.as_secs())
}

/// [`wait_for_probe_with`] on this system: polls twice a second, up to
/// [`probe_wait_limit`].
pub fn wait_for_probe(
    device: &Path,
    note: &mut dyn FnMut(&str),
    stop: &dyn Fn() -> bool,
) -> ProbeWaited {
    wait_for_probe_with(
        device,
        probe_wait_limit(),
        std::time::Duration::from_millis(500),
        &mut system_probe,
        &mut std::thread::sleep,
        note,
        stop,
    )
}

/// The message for a probe still running at the time limit.
pub fn probe_timeout_message(device: &Path, h: &[Holder]) -> String {
    let who: Vec<String> = h
        .iter()
        .map(|h| format!("{} pid {}", h.command, h.pid))
        .collect();
    format!(
        "the system is still reading the disc in {} (udev probe: {}); reads now compete with \
         it and can fail or stall. Wait for it to finish (a damaged disc can keep it busy for \
         minutes), set DRIVESALVAGE_PROBE_WAIT=SECONDS for a longer wait, or see docs/SAFETY.md \
         for a udev rule that keeps blkid off recovery drives",
        device.display(),
        who.join(", ")
    )
}

/// What holds `device` on this system.
pub fn scan(device: &Path) -> DesktopUse {
    let mut u = DesktopUse::default();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(md) = std::fs::metadata(device) {
            let (ma, mi) = major_minor(md.rdev());
            if let Ok(t) = std::fs::read_to_string("/proc/self/mountinfo") {
                u.mounts = mounts_of(&t, ma, mi);
            }
        }
        // The system's probe is waited for (wait_for_probe), not released.
        u.holders = holders_of(Path::new("/proc"), device, std::process::id())
            .into_iter()
            .filter(|h| !h.is_system_probe())
            .collect();
    }
    u
}

/// Runs a helper program (a trait so tests can record the calls).
pub trait Runner {
    /// Runs `program` with `args`; `Err` with its message when it is
    /// missing or fails.
    fn run(&mut self, program: &str, args: &[String]) -> Result<(), String>;
}

/// Runs programs for real, with no input and their errors captured.
#[derive(Debug, Default)]
pub struct SystemRunner;

impl Runner for SystemRunner {
    fn run(&mut self, program: &str, args: &[String]) -> Result<(), String> {
        let out = std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .output()
            .map_err(|e| format!("{program}: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!(
                "{program}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }
}

/// The kernel name of a device node (`/dev/sr0` -> `sr0`), following links.
pub fn kernel_name(device: &Path) -> String {
    let p: PathBuf = std::fs::canonicalize(device).unwrap_or_else(|_| device.to_path_buf());
    p.file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
}

/// Asks udisks and gvfs to release `device`: one unmount request per
/// mounted file system (udisks2 over D-Bus), and `gio mount -u cdda://NAME/`
/// when gvfsd-cdda holds it. Returns what was done, one line each.
pub fn release(device: &Path, u: &DesktopUse, run: &mut dyn Runner) -> Vec<String> {
    let name = kernel_name(device);
    let mut done = Vec::new();
    if !u.mounts.is_empty() {
        let object = format!("/org/freedesktop/UDisks2/block_devices/{name}");
        let gdbus: Vec<String> = [
            "call",
            "--system",
            "--dest",
            "org.freedesktop.UDisks2",
            "--object-path",
            &object,
            "--method",
            "org.freedesktop.UDisks2.Filesystem.Unmount",
            "{}",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let r = run.run("gdbus", &gdbus).or_else(|e| {
            let alt = vec![
                "unmount".to_string(),
                "-b".to_string(),
                device.display().to_string(),
            ];
            run.run("udisksctl", &alt)
                .map_err(|e2| format!("{e}; {e2}"))
        });
        done.push(match r {
            Ok(()) => format!("asked udisks to unmount {}", device.display()),
            Err(e) => format!("udisks did not unmount {}: {e}", device.display()),
        });
    }
    if u.holders.iter().any(Holder::is_gvfs_cdda) {
        let uri = format!("cdda://{name}/");
        let r = run.run("gio", &["mount".into(), "-u".into(), uri.clone()]);
        done.push(match r {
            Ok(()) => format!("asked gvfs to unmount {uri}"),
            Err(e) => format!("gvfs did not unmount {uri}: {e}"),
        });
    }
    for h in u.holders.iter().filter(|h| !h.is_gvfs_cdda()) {
        done.push(format!(
            "{} (pid {}) still has the drive open; close it yourself (drivesalvage never \
             kills programs)",
            h.command, h.pid
        ));
    }
    done
}

/// Removes `--release-desktop` from `args`; true when it was there.
pub fn take_flag(args: &[String]) -> (Vec<String>, bool) {
    let mut found = false;
    let rest = args
        .iter()
        .filter(|a| {
            let hit = a.as_str() == "--release-desktop";
            found |= hit;
            !hit
        })
        .cloned()
        .collect();
    (rest, found)
}

/// The outcome of [`claim`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Claim {
    /// What was asked of udisks and gvfs, one line each.
    pub released: Vec<String>,
    /// What still holds the drive, as a message naming it; `None` when the
    /// drive is free.
    pub still_used: Option<String>,
    /// The wait for the system's probe, one line each.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub probe: Vec<String>,
}

impl Claim {
    pub fn is_free(&self) -> bool {
        self.still_used.is_none()
    }
}

/// Before a caller takes `device` (a command, or the background service
/// before it starts a job on a drive): waits for the system's probe of the
/// disc, then: is the desktop using it? With `release_it`, asks udisks and
/// gvfs to let go first and looks again. Never kills anything and never
/// opens the drive.
pub fn claim(device: &Path, release_it: bool) -> Claim {
    claim_noting(device, release_it, &mut |_| {})
}

/// [`claim`], saying what it waits for through `note` as it happens.
pub fn claim_noting(device: &Path, release_it: bool, note: &mut dyn FnMut(&str)) -> Claim {
    let mut lines = Vec::new();
    let waited = wait_for_probe(
        device,
        &mut |m| {
            note(m);
            lines.push(m.to_string());
        },
        &|| false,
    );
    let mut c = claim_with(
        device,
        release_it,
        &mut scan,
        &mut SystemRunner,
        // udisks and gvfs answer at once; the kernel may need a moment to
        // close the device.
        std::time::Duration::from_millis(500),
    );
    c.probe = lines;
    if let ProbeWaited::TimedOut(h) = waited {
        let m = probe_timeout_message(device, &h);
        c.still_used = Some(match c.still_used.take() {
            Some(other) => format!("{m}; {other}"),
            None => m,
        });
    }
    c
}

/// [`claim`] with its scan, its helper programs and its settle time given.
pub fn claim_with(
    device: &Path,
    release_it: bool,
    scan: &mut dyn FnMut(&Path) -> DesktopUse,
    run: &mut dyn Runner,
    settle: std::time::Duration,
) -> Claim {
    let u = scan(device);
    if u.is_empty() {
        return Claim::default();
    }
    if !release_it {
        return Claim {
            released: Vec::new(),
            still_used: Some(u.message(device)),
            probe: Vec::new(),
        };
    }
    let released = release(device, &u, run);
    std::thread::sleep(settle);
    let after = scan(device);
    Claim {
        released,
        still_used: (!after.is_empty()).then(|| format!("still in use: {}", after.message(device))),
        probe: Vec::new(),
    }
}

/// Before a command opens `devices`: warns on stderr about desktop use, or
/// with `release` asks the desktop to let go and reports what remains.
pub fn check_devices(devices: &[PathBuf], release_it: bool) {
    for d in devices {
        let c = claim_noting(d, release_it, &mut |m| eprintln!("{m}"));
        for line in &c.released {
            eprintln!("release-desktop: {line}");
        }
        if let Some(m) = c.still_used {
            eprintln!("warning: {m}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOUNTINFO: &str = "\
22 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw
512 30 11:0 / /media/user/My\\040Disc ro,nosuid,nodev,relatime shared:300 - iso9660 /dev/sr0 ro,uid=1000
513 30 11:1 / /media/user/OTHER ro shared:301 - udf /dev/sr1 ro
";

    #[test]
    fn mounts_are_found_by_device_number() {
        let m = mounts_of(MOUNTINFO, 11, 0);
        assert_eq!(
            m,
            vec![Mount {
                mount_point: "/media/user/My Disc".into(),
                fs_type: "iso9660".into()
            }]
        );
        assert!(mounts_of(MOUNTINFO, 11, 2).is_empty());
        assert!(mounts_of("garbage\n - \n\\0", 11, 0).is_empty());
        assert_eq!(major_minor((11 << 8) | 1), (11, 1));
    }

    #[test]
    fn holders_are_found_in_a_proc_tree() {
        let dir = crate::testutil::TempDir::new("desktop");
        let dev = dir.path().join("sr0");
        std::fs::write(&dev, b"").unwrap();
        for (pid, comm, target) in [
            ("100", "gvfsd-cdda", dev.clone()),
            ("200", "bash", dir.path().join("tty")),
            ("300", "vlc", dev.clone()),
        ] {
            let fd = dir.path().join("proc").join(pid).join("fd");
            std::fs::create_dir_all(&fd).unwrap();
            std::os::unix::fs::symlink(&target, fd.join("3")).unwrap();
            std::fs::write(
                dir.path().join("proc").join(pid).join("comm"),
                format!("{comm}\n"),
            )
            .unwrap();
        }
        std::fs::create_dir_all(dir.path().join("proc/self")).unwrap();
        let h = holders_of(&dir.path().join("proc"), &dev, 300);
        assert_eq!(
            h,
            vec![Holder {
                pid: 100,
                command: "gvfsd-cdda".into()
            }]
        );
    }

    #[test]
    fn the_system_probe_is_found_and_waited_for() {
        let dir = crate::testutil::TempDir::new("desktop-probe");
        let dev = dir.path().join("sr0");
        std::fs::write(&dev, b"").unwrap();
        let proc = dir.path().join("proc");
        let p = |pid: &str, comm: &str, ppid: u32, cmdline: &[&str], fd: Option<&Path>| {
            let d = proc.join(pid);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("comm"), format!("{comm}\n")).unwrap();
            std::fs::write(d.join("stat"), format!("{pid} ({comm}) S {ppid} 1 1 0 -1")).unwrap();
            std::fs::write(d.join("cmdline"), cmdline.join("\0")).unwrap();
            if let Some(t) = fd {
                std::fs::create_dir_all(d.join("fd")).unwrap();
                std::os::unix::fs::symlink(t, d.join("fd/4")).unwrap();
            }
        };
        let other = dir.path().join("sr1");
        // blkid naming the drive; cdrom_id naming another; the udev daemon
        // itself; a worker whose files cannot be read; a worker (readable,
        // as root) holding the drive; a player holding it (not a probe).
        p(
            "10",
            "blkid",
            50,
            &["/sbin/blkid", "-p", dev.to_str().unwrap()],
            None,
        );
        p(
            "11",
            "cdrom_id",
            50,
            &["cdrom_id", other.to_str().unwrap()],
            None,
        );
        p(
            "50",
            "systemd-udevd",
            1,
            &["/lib/systemd/systemd-udevd"],
            None,
        );
        p("51", "(udev-worker)", 50, &["(udev-worker)"], None);
        p(
            "52",
            "systemd-udevd",
            50,
            &["/lib/systemd/systemd-udevd"],
            Some(&dev),
        );
        p("60", "vlc", 1, &["vlc"], Some(&dev));
        let sys = dir.path().join("sys");
        std::fs::create_dir_all(sys.join("sr0")).unwrap();
        std::fs::write(sys.join("sr0/inflight"), "       0        0\n").unwrap();
        let queue = dir.path().join("queue");
        let pids = |v: Vec<Holder>| v.iter().map(|h| h.pid).collect::<Vec<_>>();
        // No events queued, nothing in flight: the worker 51 is not counted.
        assert_eq!(pids(probes_of(&proc, &sys, &queue, &dev, 1)), vec![10, 52]);
        // Events queued and a read in flight: it is.
        std::fs::write(&queue, b"").unwrap();
        std::fs::write(sys.join("sr0/inflight"), "       1        0\n").unwrap();
        assert_eq!(
            pids(probes_of(&proc, &sys, &queue, &dev, 1)),
            vec![10, 51, 52]
        );
        assert!(Holder {
            pid: 1,
            command: "(udev-worker)".into()
        }
        .is_system_probe());
        assert!(!Holder {
            pid: 1,
            command: "vlc".into()
        }
        .is_system_probe());
        assert_eq!(parent_pid("7 (a (b) c) S 42 7 7"), Some(42));

        // Waiting: a probe that ends after three looks.
        let probe = vec![Holder {
            pid: 51,
            command: "(udev-worker)".into(),
        }];
        let sec = std::time::Duration::from_secs(1);
        let mut looks = 0;
        let mut notes = Vec::new();
        let mut slept = std::time::Duration::ZERO;
        let w = wait_for_probe_with(
            &dev,
            10 * sec,
            sec,
            &mut |_| {
                looks += 1;
                if looks < 3 {
                    probe.clone()
                } else {
                    Vec::new()
                }
            },
            &mut |d| slept += d,
            &mut |m| notes.push(m.to_string()),
            &|| false,
        );
        assert_eq!(w, ProbeWaited::Finished(2));
        assert_eq!(slept, 2 * sec);
        assert!(notes[0].contains(PROBE_MESSAGE), "{notes:?}");
        assert!(notes[0].contains("never stops it"), "{notes:?}");
        // One that does not end: the time limit.
        let w = wait_for_probe_with(
            &dev,
            3 * sec,
            sec,
            &mut |_| probe.clone(),
            &mut |_| {},
            &mut |_| {},
            &|| false,
        );
        assert_eq!(w, ProbeWaited::TimedOut(probe.clone()));
        let m = probe_timeout_message(&dev, &probe);
        assert!(
            m.contains("udev probe") && m.contains("DRIVESALVAGE_PROBE_WAIT"),
            "{m}"
        );
        // Nothing running: no wait, no note.
        let mut notes = 0;
        let w = wait_for_probe_with(
            &dev,
            3 * sec,
            sec,
            &mut |_| Vec::new(),
            &mut |_| panic!("no sleep"),
            &mut |_| notes += 1,
            &|| false,
        );
        assert_eq!((w, notes), (ProbeWaited::Nothing, 0));
        // Stopped.
        let w = wait_for_probe_with(
            &dev,
            3 * sec,
            sec,
            &mut |_| probe.clone(),
            &mut |_| {},
            &mut |_| {},
            &|| true,
        );
        assert_eq!(w, ProbeWaited::Stopped);
    }

    #[derive(Default)]
    struct Rec {
        calls: Vec<String>,
        fail: Vec<&'static str>,
    }
    impl Runner for Rec {
        fn run(&mut self, program: &str, args: &[String]) -> Result<(), String> {
            self.calls.push(format!("{program} {}", args.join(" ")));
            if self.fail.contains(&program) {
                Err(format!("{program}: not found"))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn release_asks_politely_and_never_kills() {
        let u = DesktopUse {
            mounts: vec![Mount {
                mount_point: "/media/user/D".into(),
                fs_type: "iso9660".into(),
            }],
            holders: vec![
                Holder {
                    pid: 7,
                    command: "gvfsd-cdda".into(),
                },
                Holder {
                    pid: 8,
                    command: "vlc".into(),
                },
            ],
        };
        let dev = Path::new("/nonexistent/sr0");
        let mut r = Rec::default();
        let lines = release(dev, &u, &mut r);
        assert_eq!(r.calls.len(), 2, "{:?}", r.calls);
        assert!(r.calls[0].starts_with("gdbus call --system --dest org.freedesktop.UDisks2"));
        assert!(r.calls[0].contains("/org/freedesktop/UDisks2/block_devices/sr0"));
        assert!(r.calls[0].contains("Filesystem.Unmount"));
        assert_eq!(r.calls[1], "gio mount -u cdda://sr0/");
        assert!(lines[2].contains("never kills"), "{lines:?}");
        // Without gdbus, udisksctl.
        let mut r = Rec {
            fail: vec!["gdbus"],
            ..Rec::default()
        };
        let lines = release(dev, &u, &mut r);
        assert_eq!(r.calls[1], "udisksctl unmount -b /nonexistent/sr0");
        assert!(lines[0].starts_with("asked udisks"));
        let msg = u.message(Path::new("/dev/sr0"));
        assert!(msg.contains("gvfsd-cdda (pid 7)") && msg.contains("--release-desktop"));
        assert_eq!(
            take_flag(&["read".into(), "--release-desktop".into(), "x".into()]),
            (vec!["read".to_string(), "x".to_string()], true)
        );
    }

    #[test]
    fn claim_releases_then_looks_again() {
        let dev = Path::new("/dev/sr7");
        let busy = DesktopUse {
            mounts: vec![Mount {
                mount_point: "/media/user/DISC".into(),
                fs_type: "iso9660".into(),
            }],
            holders: Vec::new(),
        };
        let zero = std::time::Duration::ZERO;
        // Free: nothing asked.
        let mut rec = Rec::default();
        let c = claim_with(dev, true, &mut |_| DesktopUse::default(), &mut rec, zero);
        assert!(c.is_free() && c.released.is_empty() && rec.calls.is_empty());
        // Held, no release: the message, nothing asked.
        let c = claim_with(dev, false, &mut |_| busy.clone(), &mut rec, zero);
        assert!(c.still_used.unwrap().contains("/media/user/DISC"));
        assert!(rec.calls.is_empty());
        // Held, released: unmount asked, then free.
        let mut n = 0;
        let mut seq = |_: &Path| {
            n += 1;
            if n == 1 {
                busy.clone()
            } else {
                DesktopUse::default()
            }
        };
        let c = claim_with(dev, true, &mut seq, &mut rec, zero);
        assert!(c.is_free(), "{c:?}");
        assert_eq!(c.released.len(), 1);
        assert_eq!(rec.calls.len(), 1);
        // Held after the release: reported.
        let c = claim_with(dev, true, &mut |_| busy.clone(), &mut rec, zero);
        assert!(c.still_used.unwrap().starts_with("still in use: "));
    }
}
