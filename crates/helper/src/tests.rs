// SPDX-License-Identifier: GPL-3.0-or-later
//! The helper against the in-process virtual drive: refusals (a command
//! outside the list, a policy that is off, a drive swapped since binding, an
//! unknown device, a malformed or early request), and whole sessions where
//! the client sets the speed and the retry count and then goes away without
//! restoring them. Generated data only; no real drive.

use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender, SyncSender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use drivesalvage_core::Policy;
use drivesalvage_transport::drivestate::{self, SpeedMethod};
use drivesalvage_transport::helper::proto::{
    Request, Response, WireError, PROTOCOL_VERSION, WIRE_DRIVE_STATE, WIRE_READ_ONLY,
};
use drivesalvage_transport::helper::{HelperClient, HelperTransport};
use drivesalvage_transport::mmc::StreamingRequest;
use drivesalvage_transport::mock::{MmcDevice, MmcReply, MockTransport};
use drivesalvage_transport::{MmcCommand, Transport};
use drivesalvage_vdrive::{DriveConfig, MediaKind, Medium, VirtualDrive};

use crate::args::{self, Parsed};
use crate::identity::{check_type, inquire, same_drive, Identity};
use crate::ledger::Ledger;
use crate::log::{journal_datagram, syslog_line, Limited, MemoryLog, Priority, BURST};
use crate::output::TimedWriter;
use crate::server::{Bound, Flow, Server};
use crate::session::{self, End, Event, Outcome};

// ------------------------------------------------------------ the drive

/// Aborts the test binary when a test is still running after `secs`
/// seconds: a hang (a blocked pipe, a lost wake-up) becomes a failure with
/// the test's name instead of a stuck run. Dropping the guard disarms it.
pub(crate) struct Watchdog(#[allow(dead_code)] std::sync::mpsc::Sender<()>);

pub(crate) fn watchdog(name: &'static str, secs: u64) -> Watchdog {
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
            rx.recv_timeout(std::time::Duration::from_secs(secs))
        {
            eprintln!("watchdog: test {name} still running after {secs} s; aborting");
            std::process::abort();
        }
    });
    Watchdog(tx)
}

enum Op {
    In(Vec<u8>, usize, Sender<(MmcReply, Vec<u8>)>),
    Out(Vec<u8>, Vec<u8>, Sender<MmcReply>),
    State(Sender<(Option<u32>, u8)>),
}

/// A virtual drive on its own thread (it is not `Send`), reached through any
/// number of [`Port`]s: two descriptors to one drive, as the client and the
/// helper have.
struct DriveThread {
    tx: Sender<Op>,
}

impl DriveThread {
    fn start(name: &str) -> DriveThread {
        let dir =
            std::env::temp_dir().join(format!("ds-helper-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let iso = dir.join("disc.iso");
        let data: Vec<u8> = (0..64 * 2048u32).map(|i| (i * 7 % 251) as u8).collect();
        std::fs::write(&iso, data).unwrap();
        let (tx, rx) = mpsc::channel::<Op>();
        let (ready_tx, ready_rx) = mpsc::channel();
        thread::spawn(move || {
            let m = Medium::open(&iso, Some(MediaKind::CdRom)).unwrap();
            let mut d = VirtualDrive::with_medium(DriveConfig::default(), m);
            let _ = std::fs::remove_dir_all(&dir);
            ready_tx.send(()).unwrap();
            while let Ok(op) = rx.recv() {
                match op {
                    Op::In(cdb, len, r) => {
                        let mut buf = vec![0u8; len];
                        let rep = MmcDevice::execute(&mut d, &cdb, &mut buf);
                        let _ = r.send((rep, buf));
                    }
                    Op::Out(cdb, data, r) => {
                        let _ = r.send(MmcDevice::execute_out(&mut d, &cdb, &data));
                    }
                    Op::State(r) => {
                        let _ = r.send((d.selected_read_speed(), d.read_retry_count()));
                    }
                }
            }
        });
        ready_rx.recv().unwrap();
        DriveThread { tx }
    }

    fn port(&self) -> Port {
        Port(self.tx.clone())
    }

    /// (selected read speed, Read Retry Count).
    fn state(&self) -> (Option<u32>, u8) {
        let (tx, rx) = mpsc::channel();
        self.tx.send(Op::State(tx)).unwrap();
        rx.recv().unwrap()
    }
}

struct Port(Sender<Op>);

impl MmcDevice for Port {
    fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
        let (tx, rx) = mpsc::channel();
        self.0.send(Op::In(cdb.to_vec(), buf.len(), tx)).unwrap();
        let (rep, data) = rx.recv().unwrap();
        buf.copy_from_slice(&data);
        rep
    }
    fn execute_out(&mut self, cdb: &[u8], data: &[u8]) -> MmcReply {
        let (tx, rx) = mpsc::channel();
        self.0
            .send(Op::Out(cdb.to_vec(), data.to_vec(), tx))
            .unwrap();
        rx.recv().unwrap()
    }
}

fn transport(p: Port) -> MockTransport {
    MockTransport::new().with_mmc(p)
}

// ------------------------------------------------------------ the server

/// Identity from INQUIRY plus a fake sysfs path; `swapped` makes the next
/// observation report another serial.
fn bound(dev: MockTransport, swapped: Arc<AtomicBool>) -> Bound<MockTransport> {
    let mut dev = dev;
    let observe = move |d: &mut MockTransport, swapped: bool| -> Result<Identity, String> {
        let inq = inquire(d)?;
        Ok(Identity {
            node: "/dev/sg99".into(),
            sysfs: "/sys/devices/test/99:0:0:0".into(),
            scsi_type: inq.device_type,
            vendor: inq.vendor,
            product: inq.product,
            serial: if swapped { "OTHER".into() } else { inq.serial },
        })
    };
    let id = observe(&mut dev, false).unwrap();
    check_type(id.scsi_type).unwrap();
    let probe = Box::new(move |d: &mut MockTransport| observe(d, swapped.load(Ordering::SeqCst)));
    Bound::new(dev, id, probe)
}

fn server(
    drive: &DriveThread,
    policy: Policy,
) -> (Server<MockTransport>, MemoryLog, Arc<AtomicBool>) {
    let swapped = Arc::new(AtomicBool::new(false));
    let log = MemoryLog::default();
    let s = Server::new(
        vec![bound(transport(drive.port()), swapped.clone())],
        policy,
        Box::new(log.clone()),
        "uid 1000".into(),
    );
    (s, log, swapped)
}

fn hello(s: &mut Server<MockTransport>) {
    let (r, f) = s.handle(Request::Hello {
        version: PROTOCOL_VERSION,
    });
    assert_eq!(f, Flow::Continue);
    match r {
        Response::Hello { devices, .. } => {
            assert_eq!(devices.len(), 1);
            assert_eq!(devices[0].node, "/dev/sg99");
            assert!(!devices[0].vendor.is_empty());
        }
        r => panic!("{r:?}"),
    }
}

fn speed(kbps: u16) -> Request {
    Request::DriveState {
        device: 0,
        policy: WIRE_DRIVE_STATE,
        cdb: MmcCommand::set_cd_speed(kbps).cdb().to_vec(),
        data: vec![],
    }
}

fn refused(r: &Response) -> bool {
    matches!(r, Response::Error(WireError::Refused(_)))
}

fn data_out(s: &Server<MockTransport>) -> usize {
    s.devices()[0].dev.data_out().len()
}

#[test]
fn hello_comes_first_and_once() {
    let _wd = watchdog("hello_comes_first_and_once", 60);
    let d = DriveThread::start("hello");
    let (mut s, ..) = server(&d, Policy::ReadOnlyWithDriveState);
    let (r, f) = s.handle(speed(706));
    assert!(refused(&r) && f == Flow::Close, "{r:?}");
    let (mut s, ..) = server(&d, Policy::ReadOnlyWithDriveState);
    let (r, f) = s.handle(Request::Hello { version: 7 });
    assert!(matches!(r, Response::Hello { version: 1, ref devices } if devices.is_empty()));
    assert_eq!(f, Flow::Close);
    let (mut s, ..) = server(&d, Policy::ReadOnlyWithDriveState);
    hello(&mut s);
    let (r, f) = s.handle(Request::Hello { version: 1 });
    assert!(refused(&r) && f == Flow::Close);
    // A malformed frame closes the session.
    let (r, f) = s.handle_frame(&[0x02, 0, 1, 5]);
    assert!(matches!(r, Response::Error(WireError::BadRequest(_))) && f == Flow::Close);
    assert_eq!(data_out(&s), 0);
}

#[test]
fn commands_outside_the_list_are_refused() {
    let _wd = watchdog("commands_outside_the_list_are_refused", 60);
    let d = DriveThread::start("list");
    let (mut s, log, _) = server(&d, Policy::ReadOnlyWithDriveState);
    hello(&mut s);
    let mut ms = vec![0x55, 0x10, 0, 0, 0, 0, 0, 0, 20, 0];
    ms.truncate(10);
    let bad = [
        // READ (10), WRITE (10), MODE SELECT (10) as raw bytes, FORMAT UNIT,
        // a vendor opcode.
        (vec![0x28, 0, 0, 0, 0, 0, 0, 0, 1, 0], vec![]),
        (vec![0x2a, 0, 0, 0, 0, 0, 0, 0, 1, 0], vec![0u8; 8]),
        (ms, vec![0u8; 20]),
        (vec![0x04, 0, 0, 0, 0, 0], vec![]),
        (vec![0xff, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], vec![]),
        // SET CD SPEED with a write speed, with data, with a reserved bit.
        (
            vec![0xbb, 0, 0x02, 0xc4, 0x00, 0x10, 0, 0, 0, 0, 0, 0],
            vec![],
        ),
        (MmcCommand::set_cd_speed(706).cdb().to_vec(), vec![1]),
        (
            vec![0xbb, 0x04, 0x02, 0xc4, 0xff, 0xff, 0, 0, 0, 0, 0, 0],
            vec![],
        ),
        // SET STREAMING with the write fields different, with Exact set.
        (MmcCommand::set_streaming_performance().cdb().to_vec(), {
            let mut p = StreamingRequest::Read {
                start_lba: 0,
                end_lba: 63,
                kbps: 1385,
            }
            .to_bytes()
            .to_vec();
            p[23] ^= 1;
            p
        }),
        (MmcCommand::set_streaming_performance().cdb().to_vec(), {
            let mut p = StreamingRequest::RestoreDefaults.to_bytes().to_vec();
            p[0] |= 0x02;
            p
        }),
    ];
    for (cdb, data) in bad {
        let (r, f) = s.handle(Request::DriveState {
            device: 0,
            policy: WIRE_DRIVE_STATE,
            cdb: cdb.clone(),
            data,
        });
        assert!(refused(&r), "{cdb:02x?}: {r:?}");
        assert_eq!(f, Flow::Continue);
    }
    // A device the helper was not started for.
    let (r, _) = s.handle(Request::SetRetryCount {
        device: 1,
        policy: WIRE_DRIVE_STATE,
        count: 3,
    });
    assert!(refused(&r), "{r:?}");
    // Nothing reached the drive, and every refusal is in the log.
    assert_eq!(data_out(&s), 0);
    assert_eq!(d.state(), (None, 0));
    let entries = log.0.lock().unwrap();
    assert!(
        entries
            .iter()
            .filter(|(p, l)| *p == Priority::Warning && l.starts_with("refused"))
            .count()
            >= 10
    );
}

#[test]
fn the_policy_must_be_on() {
    let _wd = watchdog("the_policy_must_be_on", 60);
    let d = DriveThread::start("policy");
    // The session's policy is read-only (the user did not turn drive state on).
    let (mut s, ..) = server(&d, Policy::ReadOnly);
    hello(&mut s);
    let (r, _) = s.handle(speed(706));
    assert!(refused(&r), "{r:?}");
    let (r, _) = s.handle(Request::SetRetryCount {
        device: 0,
        policy: WIRE_DRIVE_STATE,
        count: 3,
    });
    assert!(refused(&r), "{r:?}");
    // The session allows it but the request says read-only, or an unknown
    // policy byte.
    let (mut s, ..) = server(&d, Policy::ReadOnlyWithDriveState);
    hello(&mut s);
    for p in [WIRE_READ_ONLY, 2, 9] {
        let (r, _) = s.handle(Request::DriveState {
            device: 0,
            policy: p,
            cdb: MmcCommand::set_cd_speed(706).cdb().to_vec(),
            data: vec![],
        });
        assert!(refused(&r), "{p}: {r:?}");
        let (r, _) = s.handle(Request::SetRetryCount {
            device: 0,
            policy: p,
            count: 3,
        });
        assert!(refused(&r), "{p}: {r:?}");
    }
    assert_eq!(data_out(&s), 0);
    assert_eq!(d.state(), (None, 0));
}

#[test]
fn a_swapped_drive_is_refused_and_not_restored() {
    let _wd = watchdog("a_swapped_drive_is_refused_and_not_restored", 60);
    let d = DriveThread::start("swap");
    let (mut s, log, swapped) = server(&d, Policy::ReadOnlyWithDriveState);
    hello(&mut s);
    let (r, _) = s.handle(speed(706));
    assert!(matches!(r, Response::Done { .. }), "{r:?}");
    assert_eq!(data_out(&s), 1);
    assert!(s.dirty());
    swapped.store(true, Ordering::SeqCst);
    let (r, _) = s.handle(speed(353));
    assert!(
        matches!(r, Response::Error(WireError::DeviceChanged(ref w)) if w.contains("serial")),
        "{r:?}"
    );
    // Disabled from now on, even if it looks right again.
    swapped.store(false, Ordering::SeqCst);
    let (r, _) = s.handle(speed(353));
    assert!(
        matches!(r, Response::Error(WireError::DeviceChanged(_))),
        "{r:?}"
    );
    assert!(s.devices()[0].disabled().is_some());
    // The end-of-session restore sends nothing to it.
    assert!(!s.restore_all("test"));
    assert_eq!(data_out(&s), 1);
    assert!(log
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|(p, l)| *p == Priority::Err && l.contains("not restored")));
}

#[test]
fn set_and_restore_through_the_server() {
    let _wd = watchdog("set_and_restore_through_the_server", 60);
    let d = DriveThread::start("server");
    let (mut s, log, _) = server(&d, Policy::ReadOnlyWithDriveState);
    hello(&mut s);
    let (r, _) = s.handle(speed(706));
    assert!(matches!(r, Response::Done { .. }), "{r:?}");
    let (r, _) = s.handle(Request::SetRetryCount {
        device: 0,
        policy: WIRE_DRIVE_STATE,
        count: 5,
    });
    match r {
        Response::RetryCount {
            previous,
            sent,
            before,
        } => {
            assert_eq!((previous, sent), (0, true));
            assert_eq!(before[0] & 0x3f, 0x01);
        }
        r => panic!("{r:?}"),
    }
    let (speed_now, retries) = d.state();
    assert!(speed_now.is_some());
    assert_eq!(retries, 5);
    let (r, _) = s.handle(Request::Restore { device: 0 });
    match r {
        Response::Restored { ok, report } => {
            assert!(ok, "{report}");
            assert!(
                report.contains("read speed") && report.contains("verified"),
                "{report}"
            );
        }
        r => panic!("{r:?}"),
    }
    assert_eq!(d.state(), (None, 0));
    assert!(!s.dirty());
    // Every command is in the log with its name and bytes.
    let entries = log.0.lock().unwrap();
    assert!(entries
        .iter()
        .any(|(_, l)| l.contains("SET CD SPEED") && l.contains("DS_CDB_BYTES=bb 00 02 c2")));
    assert!(entries.iter().any(|(_, l)| l.contains("MODE SELECT (10)")));
}

#[test]
fn the_client_setting_defaults_itself_is_clean() {
    let _wd = watchdog("the_client_setting_defaults_itself_is_clean", 60);
    let d = DriveThread::start("clean");
    let (mut s, ..) = server(&d, Policy::ReadOnlyWithDriveState);
    hello(&mut s);
    s.handle(speed(706));
    s.handle(Request::SetRetryCount {
        device: 0,
        policy: WIRE_DRIVE_STATE,
        count: 2,
    });
    assert!(s.dirty());
    s.handle(speed(0xffff));
    s.handle(Request::SetRetryCount {
        device: 0,
        policy: WIRE_DRIVE_STATE,
        count: 0,
    });
    assert!(!s.dirty());
    assert_eq!(d.state(), (None, 0));
}

#[test]
fn ledger_rules() {
    let mut l = Ledger::default();
    l.speed_request(SpeedMethod::SetCdSpeed, true, true);
    assert!(!l.is_dirty());
    // A refused non-default speed still counts: the drive may have taken it.
    l.speed_request(SpeedMethod::SetCdSpeed, false, false);
    assert_eq!(l.speed_changed(), Some(SpeedMethod::SetCdSpeed));
    // The default by another command does not clear it.
    l.speed_request(SpeedMethod::SetStreaming, true, true);
    assert!(l.is_dirty());
    l.speed_request(SpeedMethod::SetCdSpeed, true, false);
    assert!(l.is_dirty());
    l.speed_request(SpeedMethod::SetCdSpeed, true, true);
    assert!(!l.is_dirty());
    // No retry change is recorded without the original page.
    l.retry_request(4, true);
    assert!(!l.retry_changed());
    l.keep_original_page(vec![1, 10, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0]);
    l.keep_original_page(vec![1, 10, 0, 9, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(l.original_page().unwrap()[3], 3);
    l.retry_request(4, true);
    assert!(l.retry_changed());
    l.retry_request(3, false);
    assert!(l.retry_changed());
    l.retry_request(3, true);
    assert!(!l.retry_changed());
}

// ------------------------------------------------------------ sessions

/// The signal thread's side of a test session.
struct Signals {
    tx: SyncSender<Event>,
    stop: Arc<AtomicBool>,
}

impl Signals {
    fn send(&self, sig: i32) {
        session::deliver_signal(&self.tx, &self.stop, sig);
    }
}

type SessionThread = thread::JoinHandle<(End, bool)>;

/// Runs a whole helper session on a thread over a socket pair, as `main`
/// does (bounded queue, timed replies, [`session::serve`]); returns the
/// client end, the thread, which yields how the session ended and whether
/// the restore succeeded, and the signal side.
fn session_thread(drive: &DriveThread, idle: Duration) -> (UnixStream, SessionThread, Signals) {
    let port = drive.port();
    session_full(
        move || bound(transport(port), Arc::new(AtomicBool::new(false))),
        idle,
        Duration::from_secs(60),
        MemoryLog::default(),
    )
}

fn session_full(
    make: impl FnOnce() -> Bound<MockTransport> + Send + 'static,
    idle: Duration,
    write_budget: Duration,
    log: MemoryLog,
) -> (UnixStream, SessionThread, Signals) {
    let (client, helper) = UnixStream::pair().unwrap();
    let (tx, inbox) = session::inbox();
    session::spawn_reader(helper.try_clone().unwrap(), tx.clone());
    let signals = Signals {
        tx,
        stop: inbox.stop.clone(),
    };
    let t = thread::spawn(move || {
        let mut s = Server::new(
            vec![make()],
            Policy::ReadOnlyWithDriveState,
            Box::new(log),
            "uid 1000".into(),
        );
        let mut out = TimedWriter::new(helper, write_budget, inbox.stop.clone());
        let o = session::serve(&mut s, &inbox, &mut out, idle);
        (o.end, o.restored)
    });
    (client, t, signals)
}

fn helper_transport(drive: &DriveThread, sock: UnixStream) -> HelperTransport<MockTransport> {
    let c = HelperClient::over(Box::new(sock.try_clone().unwrap()), Box::new(sock)).unwrap();
    assert_eq!(c.devices().len(), 1);
    HelperTransport::with_helper(transport(drive.port()), c, 0)
}

/// The client sets both, then goes away without restoring (a crash): the
/// helper restores the drive.
#[test]
fn a_vanished_client_leaves_the_drive_restored() {
    let _wd = watchdog("a_vanished_client_leaves_the_drive_restored", 60);
    let d = DriveThread::start("crash");
    let (sock, t, _) = session_thread(&d, Duration::from_secs(60));
    let mut h = helper_transport(&d, sock);
    drivestate::send_speed(&mut h, SpeedMethod::SetCdSpeed, 706, 63).unwrap();
    let c = h
        .mmc_set_read_retry_count(Policy::ReadOnlyWithDriveState, 7)
        .unwrap();
    assert!(c.sent && c.previous == 0);
    let (sp, rc) = d.state();
    assert!(sp.is_some() && rc == 7, "{sp:?} {rc}");
    // The reads stayed local: the helper's drive saw them only for its own
    // checks. Now the client disappears.
    drop(h);
    let (end, ok) = t.join().unwrap();
    assert!(matches!(end, End::Closed(_)), "{end:?}");
    assert!(ok);
    assert_eq!(d.state(), (None, 0));
}

/// The CLI's own session, restored by the CLI: the helper then has nothing
/// left to do. SET STREAMING this time.
#[test]
fn the_client_restores_and_the_helper_agrees() {
    let _wd = watchdog("the_client_restores_and_the_helper_agrees", 60);
    let d = DriveThread::start("cli");
    let (sock, t, _) = session_thread(&d, Duration::from_secs(60));
    let mut h = helper_transport(&d, sock);
    drivestate::send_speed(&mut h, SpeedMethod::SetStreaming, 1385, 63).unwrap();
    h.mmc_set_read_retry_count(Policy::ReadOnlyWithDriveState, 1)
        .unwrap();
    assert!(matches!(
        drivestate::restore_speed(&mut h, SpeedMethod::SetStreaming),
        drivestate::SpeedRestore::Done
    ));
    let page = drivestate::read_page_01(&mut h, drivestate::Ua::Fail).unwrap();
    let mut orig = page.clone();
    orig[3] = 0;
    assert!(drivestate::restore_retry_count(&mut h, &orig).verified(&orig));
    assert_eq!(d.state(), (None, 0));
    drop(h);
    let (_, ok) = t.join().unwrap();
    assert!(ok);
}

/// SIGTERM ends a session with changes; the restore follows.
#[test]
fn sigterm_restores() {
    let _wd = watchdog("sigterm_restores", 60);
    let d = DriveThread::start("term");
    let (sock, t, sig) = session_thread(&d, Duration::from_secs(60));
    let mut h = helper_transport(&d, sock);
    drivestate::send_speed(&mut h, SpeedMethod::SetCdSpeed, 353, 63).unwrap();
    // Signals other than SIGTERM are ignored.
    sig.send(2);
    thread::sleep(Duration::from_millis(100));
    assert!(!t.is_finished());
    sig.send(session::SIGTERM);
    let (end, ok) = t.join().unwrap();
    assert_eq!(end, End::Terminated);
    assert!(ok);
    assert_eq!(d.state(), (None, 0));
    // The client sees the helper gone.
    let e = drivestate::send_speed(&mut h, SpeedMethod::SetCdSpeed, 353, 63).unwrap_err();
    assert!(e.to_string().contains("drivesalvage-helper"), "{e}");
}

/// The idle timeout ends a session without changes only.
#[test]
fn idle_timeout_only_when_clean() {
    let _wd = watchdog("idle_timeout_only_when_clean", 60);
    let d = DriveThread::start("idle");
    let (sock, t, _) = session_thread(&d, Duration::from_millis(200));
    let h = helper_transport(&d, sock);
    let (end, ok) = t.join().unwrap();
    assert_eq!(end, End::Idle);
    assert!(ok);
    drop(h);
    // With a change the helper stays while the client lives.
    let (sock, t, _) = session_thread(&d, Duration::from_millis(200));
    let mut h = helper_transport(&d, sock);
    drivestate::send_speed(&mut h, SpeedMethod::SetCdSpeed, 353, 63).unwrap();
    thread::sleep(Duration::from_millis(600));
    assert!(!t.is_finished());
    assert!(d.state().0.is_some());
    drop(h);
    let (end, ok) = t.join().unwrap();
    assert!(matches!(end, End::Closed(_)) && ok);
    assert_eq!(d.state(), (None, 0));
}

/// A client writing garbage ends its session, and changes are restored.
#[test]
fn garbage_ends_the_session() {
    let _wd = watchdog("garbage_ends_the_session", 60);
    use std::io::Write;
    let d = DriveThread::start("garbage");
    let (sock, t, _) = session_thread(&d, Duration::from_secs(60));
    let mut raw = sock.try_clone().unwrap();
    let mut h = helper_transport(&d, sock);
    drivestate::send_speed(&mut h, SpeedMethod::SetCdSpeed, 353, 63).unwrap();
    raw.write_all(&[0xff, 0xff, 1, 2, 3]).unwrap();
    let (end, ok) = t.join().unwrap();
    assert!(
        matches!(end, End::Closed(ref w) if w.contains("bad frame")),
        "{end:?}"
    );
    assert!(ok);
    assert_eq!(d.state(), (None, 0));
}

/// A request the helper refuses (READ (10) as a drive-state command), as a
/// whole frame.
fn refused_frame() -> Vec<u8> {
    let r = Request::DriveState {
        device: 0,
        policy: WIRE_DRIVE_STATE,
        cdb: vec![0x28, 0, 0, 0, 0, 0, 0, 0, 1, 0],
        data: vec![],
    };
    let mut f = Vec::new();
    drivesalvage_transport::helper::proto::write_frame(&mut f, &r.encode()).unwrap();
    f
}

/// Writes `frame` until the helper side goes away; returns how many.
fn flood(mut raw: UnixStream, frame: Vec<u8>) -> thread::JoinHandle<u64> {
    use std::io::Write;
    thread::spawn(move || {
        let mut n = 0;
        while raw.write_all(&frame).is_ok() {
            n += 1;
        }
        n
    })
}

/// A client that floods valid requests and never reads a reply: the queue
/// stays bounded, the reply deadline ends the session, the drive is
/// restored, and the log holds a handful of entries, the restore among them.
#[test]
fn a_flooding_client_that_reads_nothing_is_still_restored() {
    let _wd = watchdog("a_flooding_client_that_reads_nothing_is_still_restored", 60);
    let d = DriveThread::start("flood");
    let log = MemoryLog::default();
    let port = d.port();
    let (sock, t, _) = session_full(
        move || bound(transport(port), Arc::new(AtomicBool::new(false))),
        Duration::from_secs(60),
        Duration::from_millis(300),
        log.clone(),
    );
    let raw = sock.try_clone().unwrap();
    let mut h = helper_transport(&d, sock);
    drivestate::send_speed(&mut h, SpeedMethod::SetCdSpeed, 353, 63).unwrap();
    let start = Instant::now();
    let flooder = flood(raw, refused_frame());
    let (end, ok) = t.join().unwrap();
    assert!(
        matches!(end, End::WriteFailed(ref w) if w.contains("has not read its replies")),
        "{end:?}"
    );
    assert!(
        start.elapsed() < Duration::from_secs(20),
        "{:?}",
        start.elapsed()
    );
    assert!(ok);
    assert_eq!(d.state(), (None, 0));
    let n = flooder.join().unwrap();
    // The socket buffers hold a few hundred small frames each way.
    assert!(n > 100, "{n} frames");
    drop(h);
    let entries = log.0.lock().unwrap();
    let refusals = entries
        .iter()
        .filter(|(_, l)| l.starts_with("refused"))
        .count();
    assert_eq!(refusals, 1, "{entries:#?}");
    assert!(entries.iter().any(|(_, l)| l.contains("repeated")));
    assert!(entries
        .iter()
        .any(|(p, l)| *p == Priority::Notice && l.starts_with("restore of") && l.contains("done")));
    assert!(entries.iter().any(|(_, l)| l.contains("session ended")));
    assert!(entries.len() < 12, "{entries:#?}");
}

/// SIGTERM ends a session whose queue is full and whose client reads
/// nothing, at once (not after the reply deadline).
#[test]
fn sigterm_wins_over_a_flood() {
    let _wd = watchdog("sigterm_wins_over_a_flood", 60);
    let d = DriveThread::start("termflood");
    let port = d.port();
    let (sock, t, sig) = session_full(
        move || bound(transport(port), Arc::new(AtomicBool::new(false))),
        Duration::from_secs(60),
        Duration::from_secs(60),
        MemoryLog::default(),
    );
    let raw = sock.try_clone().unwrap();
    let mut h = helper_transport(&d, sock);
    h.mmc_set_read_retry_count(Policy::ReadOnlyWithDriveState, 6)
        .unwrap();
    let flooder = flood(raw, refused_frame());
    thread::sleep(Duration::from_millis(800));
    assert!(!t.is_finished());
    let start = Instant::now();
    sig.send(session::SIGTERM);
    let (end, ok) = t.join().unwrap();
    assert_eq!(end, End::Terminated);
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
    assert!(ok);
    assert_eq!(d.state(), (None, 0));
    flooder.join().unwrap();
}

/// A drive whose identity check panics on its second use.
fn panicking_bound(mut dev: MockTransport, at: usize) -> Bound<MockTransport> {
    let observe = |d: &mut MockTransport| -> Result<Identity, String> {
        let inq = inquire(d)?;
        Ok(Identity {
            node: "/dev/sg99".into(),
            sysfs: "/sys/devices/test/99:0:0:0".into(),
            scsi_type: inq.device_type,
            vendor: inq.vendor,
            product: inq.product,
            serial: inq.serial,
        })
    };
    let id = observe(&mut dev).unwrap();
    let mut n = 0;
    let probe = Box::new(move |d: &mut MockTransport| {
        n += 1;
        if n == at {
            panic!("probe failure (test)");
        }
        observe(d)
    });
    Bound::new(dev, id, probe)
}

/// A panic while serving still restores the drive, and the exit status says
/// something went wrong.
#[test]
fn a_panic_still_restores() {
    let _wd = watchdog("a_panic_still_restores", 60);
    use std::net::Shutdown;
    let d = DriveThread::start("panic");
    let port = d.port();
    let (sock, t, _) = session_full(
        move || panicking_bound(transport(port), 2),
        Duration::from_secs(60),
        Duration::from_secs(60),
        MemoryLog::default(),
    );
    let raw = sock.try_clone().unwrap();
    let mut h = helper_transport(&d, sock);
    drivestate::send_speed(&mut h, SpeedMethod::SetCdSpeed, 353, 63).unwrap();
    assert!(d.state().0.is_some());
    // The second request panics in the helper (sent as raw bytes: no reply
    // will come).
    let mut f = Vec::new();
    drivesalvage_transport::helper::proto::write_frame(&mut f, &speed(706).encode()).unwrap();
    {
        use std::io::Write;
        (&raw).write_all(&f).unwrap();
    }
    let (end, ok) = t.join().unwrap();
    assert!(
        matches!(end, End::Panicked(ref w) if w.contains("probe failure")),
        "{end:?}"
    );
    assert!(ok);
    assert_eq!(d.state(), (None, 0));
    raw.shutdown(Shutdown::Both).unwrap();
    drop(h);
    let o = Outcome {
        end,
        restored: true,
    };
    assert_eq!(o.exit_code(), 1);
    let fine = |end| Outcome {
        end,
        restored: true,
    };
    assert_eq!(fine(End::Terminated).exit_code(), 0);
    assert_eq!(fine(End::Protocol).exit_code(), 1);
    assert_eq!(
        Outcome {
            end: End::Idle,
            restored: false
        }
        .exit_code(),
        1
    );
}

/// One drive's restore panics: the next drive is still restored.
#[test]
fn restore_all_goes_past_a_panicking_drive() {
    let _wd = watchdog("restore_all_goes_past_a_panicking_drive", 60);
    let (d0, d1) = (DriveThread::start("panic0"), DriveThread::start("panic1"));
    let log = MemoryLog::default();
    let mut s = Server::new(
        vec![
            panicking_bound(transport(d0.port()), 2),
            bound(transport(d1.port()), Arc::new(AtomicBool::new(false))),
        ],
        Policy::ReadOnlyWithDriveState,
        Box::new(log.clone()),
        "uid 1000".into(),
    );
    let (r, _) = s.handle(Request::Hello {
        version: PROTOCOL_VERSION,
    });
    assert!(matches!(r, Response::Hello { .. }));
    for device in [0, 1] {
        let (r, _) = s.handle(Request::DriveState {
            device,
            policy: WIRE_DRIVE_STATE,
            cdb: MmcCommand::set_cd_speed(353).cdb().to_vec(),
            data: vec![],
        });
        assert!(matches!(r, Response::Done { .. }), "{r:?}");
    }
    assert!(d0.state().0.is_some() && d1.state().0.is_some());
    assert!(!s.restore_all("test"));
    assert_eq!(d1.state(), (None, 0));
    assert!(d0.state().0.is_some());
    assert!(log
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|(p, l)| *p == Priority::Err && l.contains("internal error")));
}

#[test]
fn the_log_coalesces_and_limits_but_keeps_restores() {
    let mem = MemoryLog::default();
    let mut l = Limited::new(Box::new(mem.clone()));
    for _ in 0..1000 {
        l.routine(Priority::Warning, "refused x", &[("DS_CDB", "28h".into())]);
    }
    l.routine(Priority::Notice, "other", &[]);
    for i in 0..500 {
        l.routine(Priority::Notice, &format!("SET CD SPEED {i}"), &[]);
    }
    l.essential(Priority::Err, "restore of X: FAILED", &[]);
    let e = mem.0.lock().unwrap();
    assert_eq!(e[0].1, "refused x DS_CDB=28h");
    assert!(e[1].1.contains("repeated 999 more times"), "{}", e[1].1);
    assert_eq!(e[2].1, "other");
    assert_eq!(e.len(), BURST as usize + 2);
    let n = e.len();
    assert!(
        e[n - 2].1.starts_with("443 routine entries not logged"),
        "{}",
        e[n - 2].1
    );
    assert_eq!(e[n - 1], (Priority::Err, "restore of X: FAILED".into()));
}

#[test]
fn one_drive_is_bound_once() {
    let id = Identity {
        node: "/dev/sg3".into(),
        sysfs: "/sys/devices/x/3:0:0:0".into(),
        scsi_type: 5,
        vendor: "DSTEST".into(),
        product: "VIRTUAL".into(),
        serial: "S1".into(),
    };
    let other = Identity {
        node: "/dev/sg4".into(),
        sysfs: "/sys/devices/x/4:0:0:0".into(),
        serial: "S2".into(),
        ..id.clone()
    };
    assert_eq!(same_drive(&id, &other), None);
    assert!(same_drive(&id, &id).is_some());
    // Another node with the same device number resolves to the same sysfs
    // device.
    let second_node = Identity {
        node: "/dev/sg40".into(),
        ..id.clone()
    };
    assert_eq!(same_drive(&id, &second_node), Some("the same SCSI device"));
    let same_serial = Identity {
        serial: "S1".into(),
        ..other.clone()
    };
    assert!(same_drive(&id, &same_serial).unwrap().contains("serial"));
}

// ------------------------------------------------------------ the rest

#[test]
fn device_types() {
    assert!(check_type(5).is_ok() && check_type(4).is_ok());
    assert!(check_type(0).unwrap_err().contains("block disk"));
    assert!(check_type(0x0e).unwrap_err().contains("block disk"));
    assert!(check_type(1).unwrap_err().contains("tape"));
    assert!(check_type(0x08).is_err());
}

fn argv(v: &[&str]) -> Vec<std::ffi::OsString> {
    v.iter().map(|s| s.into()).collect()
}

#[test]
fn command_lines() {
    let ok = args::parse(argv(&[
        "--policy",
        "drive-state",
        "--device",
        "/dev/sr1",
        "--model",
        "DSTEST VIRTUAL BD-RE",
        "--idle-timeout",
        "30",
    ]))
    .unwrap();
    match ok {
        Parsed::Run(a) => {
            assert_eq!(a.policy, Policy::ReadOnlyWithDriveState);
            assert_eq!(a.devices.len(), 1);
            assert_eq!(a.idle_timeout_s, 30);
        }
        p => panic!("{p:?}"),
    }
    let bad: &[&[&str]] = &[
        &[],
        &["--device", "/dev/sr1", "--model", "X"],
        &["--policy", "drive-state"],
        &[
            "--policy",
            "write-medium",
            "--device",
            "/dev/sr1",
            "--model",
            "X",
        ],
        &[
            "--policy",
            "tape-motion",
            "--device",
            "/dev/nst0",
            "--model",
            "X",
        ],
        &["--policy", "drive-state", "--device", "/dev/sr1"],
        &["--policy", "drive-state", "--model", "X"],
        &["--policy", "drive-state", "--device", "sr1", "--model", "X"],
        &[
            "--policy",
            "drive-state",
            "--device",
            "/dev/sr1",
            "--model",
            "",
        ],
        &[
            "--policy",
            "drive-state",
            "--device",
            "/dev/sr1",
            "--model",
            "a\nb",
        ],
        &[
            "--policy",
            "drive-state",
            "--device",
            "/dev/sr1",
            "--model",
            "X",
            "--idle-timeout",
            "0",
        ],
        &[
            "--policy",
            "drive-state",
            "--device",
            "/dev/sr1",
            "--model",
            "X",
            "--exec",
            "/bin/sh",
        ],
        &["--policy", "drive-state", "--policy", "drive-state"],
    ];
    for b in bad {
        assert!(args::parse(argv(b)).is_err(), "{b:?}");
    }
    let mut many = vec!["--policy", "drive-state"];
    for _ in 0..9 {
        many.extend(["--device", "/dev/sr1", "--model", "X"]);
    }
    assert!(args::parse(argv(&many)).is_err());
    assert_eq!(args::parse(argv(&["--version"])).unwrap(), Parsed::Version);
}

#[test]
fn log_lines() {
    let fields = [
        ("DS_DEVICE", "/dev/sg3\n(x)".to_string()),
        ("bad name", "v".into()),
    ];
    let j = String::from_utf8(journal_datagram(
        Priority::Notice,
        "SET CD SPEED\nx",
        &fields,
    ))
    .unwrap();
    assert!(j.contains("SYSLOG_IDENTIFIER=drivesalvage-helper\n"));
    assert!(j.contains("PRIORITY=5\n") && j.contains("MESSAGE=SET CD SPEED x\n"));
    assert!(j.contains("DS_DEVICE=/dev/sg3 (x)\n") && !j.contains("bad name"));
    let s = String::from_utf8(syslog_line(Priority::Err, 42, "m", &fields)).unwrap();
    assert!(s.starts_with("<83>drivesalvage-helper[42]: m"), "{s}");
}
