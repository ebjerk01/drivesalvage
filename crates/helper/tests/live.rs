// SPDX-License-Identifier: GPL-3.0-or-later
//! The real helper binary against a DSTEST vhba drive, through the kernel:
//! started with `sudo -n` in place of pkexec (the test mode), it sets and
//! restores the read speed and the Read Retry Count, refuses a drive whose
//! name does not match, and restores the drive after its client is killed
//! with SIGKILL.
//!
//! Runs only with `DS_VHBA_LIVE=1 DS_HELPER_LIVE=1` (vhba loaded, passwordless
//! sudo), as a normal user; never against a real drive.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use drivesalvage_core::mmc::parse_performance;
use drivesalvage_core::Policy;
use drivesalvage_transport::drivestate::{self, SpeedMethod, Ua};
use drivesalvage_transport::helper::{
    has_raw_io, HelperClient, HelperDevice, HelperTransport, Launcher,
};
use drivesalvage_transport::linux::{DeviceKind, LinuxDevice};
use drivesalvage_transport::mmc::StreamingRequest;
use drivesalvage_transport::{MmcCommand, Transport, TransportError};

const CHILD: &str = "DS_HELPER_CHILD";

fn enabled() -> bool {
    std::env::var("DS_VHBA_LIVE").as_deref() == Ok("1")
        && std::env::var("DS_HELPER_LIVE").as_deref() == Ok("1")
}

fn launcher() -> Launcher {
    Launcher::new(vec![
        "sudo".into(),
        "-n".into(),
        env!("CARGO_BIN_EXE_drivesalvage-helper").into(),
    ])
}

fn open(sg: &Path) -> LinuxDevice {
    LinuxDevice::open(sg, DeviceKind::Mmc).unwrap()
}

/// The nominal read speed (GET PERFORMANCE), read unprivileged.
fn speed_now(dev: &mut LinuxDevice) -> u32 {
    let mut b = vec![0u8; 8 + 16 * 8];
    let o = dev
        .mmc_in(&MmcCommand::get_performance_read(8), &mut b)
        .unwrap();
    let p = parse_performance(&b[..o.transferred]).unwrap();
    p.iter()
        .map(|d| d.start_kbps.max(d.end_kbps))
        .max()
        .unwrap()
}

fn retries_now(dev: &mut LinuxDevice) -> u8 {
    drivestate::read_page_01(dev, Ua::RetryOnce).unwrap()[3]
}

fn streaming(kbps: u32) -> [u8; 28] {
    StreamingRequest::Read {
        start_lba: 0,
        end_lba: 63,
        kbps,
    }
    .to_bytes()
}

fn image(dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let p = dir.join("disc.iso");
    let data: Vec<u8> = (0..64 * 2048u32).map(|i| (i * 7 % 251) as u8).collect();
    std::fs::write(&p, data).unwrap();
    p
}

/// The killed client: starts the helper, changes both settings, says READY
/// on stdout and waits to be killed.
fn child(sg: &Path) -> ! {
    let mut dev = open(sg);
    let d = HelperDevice::identify(&mut dev, sg).unwrap();
    let c = HelperClient::spawn(&launcher(), &[d], None).unwrap();
    let mut h = HelperTransport::with_helper(dev, c, 0);
    h.mmc_drive_state(
        Policy::ReadOnlyWithDriveState,
        &MmcCommand::set_streaming_performance(),
        &streaming(1385),
    )
    .unwrap();
    h.mmc_set_read_retry_count(Policy::ReadOnlyWithDriveState, 9)
        .unwrap();
    // Straight to the pipe: the test harness captures print!.
    {
        use std::io::Write;
        let mut o = std::io::stdout();
        o.write_all(b"READY\n").unwrap();
        o.flush().unwrap();
    }
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

#[test]
fn live_helper() {
    if let Ok(sg) = std::env::var(CHILD) {
        child(Path::new(&sg));
    }
    if !enabled() {
        eprintln!("skipped: set DS_VHBA_LIVE=1 and DS_HELPER_LIVE=1 (docs/HELPER.md)");
        return;
    }
    // A hang (a helper that never answers) aborts the run instead of holding it.
    let (_wd, wd_rx) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
            wd_rx.recv_timeout(Duration::from_secs(300))
        {
            eprintln!("watchdog: live_helper still running after 300 s; aborting");
            std::process::abort();
        }
    });
    assert!(!has_raw_io(), "run the live test as a normal user");
    let dir = std::env::temp_dir().join(format!("ds-helper-live-{}", std::process::id()));
    let img = image(&dir);
    let drive = drivesalvage_vhba::harness::live_drive(&img, None)
        .unwrap()
        .expect("live tests on");
    let sg = drive.nodes.generic.clone().unwrap();
    let sr = drive.nodes.block.clone().unwrap();
    let mut mine = open(&sg);
    let (speed0, retries0) = (speed_now(&mut mine), retries_now(&mut mine));

    // The premise: an unprivileged descriptor cannot send drive-state commands.
    let direct = mine.mmc_drive_state(
        Policy::ReadOnlyWithDriveState,
        &MmcCommand::set_streaming_performance(),
        &streaming(1385),
    );
    match &direct {
        Err(TransportError::Io(e)) => assert_eq!(e.raw_os_error(), Some(1), "{e}"),
        r => panic!("expected EPERM without the helper, got {r:?}"),
    }
    eprintln!(
        "premise: unprivileged SET STREAMING -> {:?}",
        direct.unwrap_err()
    );

    // A drive whose name does not match is not bound.
    let wrong = HelperDevice {
        path: sg.clone(),
        model: "NOT THIS DRIVE".into(),
    };
    let e = HelperClient::spawn(&launcher(), &[wrong], None).unwrap_err();
    eprintln!("wrong model: {e}");
    assert!(
        e.contains("did not start") && e.contains("not \"NOT THIS DRIVE\""),
        "{e}"
    );

    // One drive named twice (its block node and its sg node) is refused.
    let twice = [
        HelperDevice::identify(&mut mine, &sr).unwrap(),
        HelperDevice::identify(&mut mine, &sg).unwrap(),
    ];
    let e = HelperClient::spawn(&launcher(), &twice, None).unwrap_err();
    eprintln!("one drive twice: {e}");
    assert!(e.contains("are one drive"), "{e}");
    // A path outside /dev is refused without saying what is there.
    let outside = HelperDevice {
        path: "/root/.bashrc".into(),
        model: "DSTEST VIRTUAL".into(),
    };
    let e = HelperClient::spawn(&launcher(), &[outside], None).unwrap_err();
    eprintln!("outside /dev: {e}");
    assert!(e.contains("not an optical drive node in /dev"), "{e}");

    // A session over the block node: the helper binds its sg node, sets
    // and restores both.
    let d = HelperDevice::identify(&mut mine, &sr).unwrap();
    let c = HelperClient::spawn(&launcher(), &[d], None).unwrap();
    assert_eq!(
        Path::new(&c.devices()[0].node),
        sg.as_path(),
        "{:?}",
        c.devices()
    );
    let mut h = HelperTransport::with_helper(open(&sr), c, 0);
    drivestate::send_speed(&mut h, SpeedMethod::SetStreaming, 1385, 63).unwrap();
    h.mmc_set_read_retry_count(Policy::ReadOnlyWithDriveState, 4)
        .unwrap();
    let speed1 = speed_now(&mut mine);
    assert!(speed1 < speed0, "{speed1} < {speed0}");
    assert_eq!(retries_now(&mut mine), 4);
    let (ok, report) = h.restore().unwrap();
    eprintln!("restore: {report}");
    assert!(ok, "{report}");
    assert_eq!(
        (speed_now(&mut mine), retries_now(&mut mine)),
        (speed0, retries0)
    );
    drop(h);

    // The client is killed: the helper restores the drive on its own.
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "live_helper", "--nocapture", "--test-threads=1"])
        .env(CHILD, &sg)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        assert!(out.read_line(&mut line).unwrap() > 0, "child ended early");
        // libtest prints "test live_helper ... " before the output.
        if line.trim_end().ends_with("READY") {
            break;
        }
    }
    assert!(speed_now(&mut mine) < speed0);
    assert_eq!(retries_now(&mut mine), 9);
    child.kill().unwrap();
    child.wait().unwrap();
    let start = Instant::now();
    let restored = loop {
        let now = (speed_now(&mut mine), retries_now(&mut mine));
        if now == (speed0, retries0) {
            break true;
        }
        if start.elapsed() > Duration::from_secs(20) {
            eprintln!("still {now:?}");
            break false;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    eprintln!(
        "after SIGKILL of the client: restored={restored} in {:?}",
        start.elapsed()
    );
    assert!(restored);
    drop(drive);
    let _ = std::fs::remove_dir_all(&dir);
}
