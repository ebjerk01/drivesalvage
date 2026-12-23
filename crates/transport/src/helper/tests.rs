// SPDX-License-Identifier: GPL-3.0-or-later
//! The helper channel: framing and message codecs (round trips, refusals,
//! a deterministic fuzz loop), and the client against a scripted helper.

use std::io::Cursor;
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::thread;

use super::proto::*;
use super::*;
use crate::mock::{MmcDevice, MmcReply, MockTransport};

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

/// xorshift64*: deterministic test bytes.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn byte(&mut self) -> u8 {
        (self.next() >> 32) as u8
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn requests() -> Vec<Request> {
    vec![
        Request::Hello { version: 1 },
        Request::DriveState {
            device: 0,
            policy: WIRE_DRIVE_STATE,
            cdb: MmcCommand::set_cd_speed(706).cdb().to_vec(),
            data: vec![],
        },
        Request::DriveState {
            device: 3,
            policy: WIRE_DRIVE_STATE,
            cdb: MmcCommand::set_streaming_performance().cdb().to_vec(),
            data: vec![0x04; 28],
        },
        Request::SetRetryCount {
            device: 1,
            policy: WIRE_READ_ONLY,
            count: 7,
        },
        Request::Restore { device: 0 },
    ]
}

fn responses() -> Vec<Response> {
    vec![
        Response::Hello {
            version: 1,
            devices: vec![DeviceInfo {
                node: "/dev/sg3".into(),
                vendor: "DSTEST".into(),
                product: "VIRTUAL BD-RE".into(),
                serial: "".into(),
                sysfs: "/sys/devices/x/3:0:0:0".into(),
            }],
        },
        Response::Hello {
            version: 9,
            devices: vec![],
        },
        Response::Done {
            transferred: 0,
            recovered: None,
        },
        Response::Done {
            transferred: 28,
            recovered: Some((1, 0x17, 1)),
        },
        Response::RetryCount {
            previous: 0,
            sent: true,
            before: vec![0x01, 0x0a, 0, 5, 0, 0, 0, 0, 0, 0, 0, 0],
        },
        Response::Restored {
            ok: false,
            report: "read speed: ø".into(),
        },
        Response::Error(WireError::Refused("policy".into())),
        Response::Error(WireError::BadRequest("field".into())),
        Response::Error(WireError::DeviceChanged("serial".into())),
        Response::Error(WireError::Sense {
            key: 6,
            asc: 0x29,
            ascq: 0,
        }),
        Response::Error(WireError::Io {
            errno: 1,
            message: "Operation not permitted".into(),
        }),
        Response::Error(WireError::Host {
            scsi_status: 2,
            host_status: 7,
            driver_status: 8,
        }),
        Response::Error(WireError::ShortTransfer {
            expected: 28,
            got: 4,
        }),
        Response::Error(WireError::Other("x".into())),
    ]
}

#[test]
fn messages_round_trip() {
    for r in requests() {
        let b = r.encode();
        assert!(b.len() <= MAX_REQUEST);
        assert_eq!(Request::decode(&b).unwrap(), r);
    }
    for r in responses() {
        let b = r.encode();
        assert!(b.len() <= MAX_RESPONSE);
        assert_eq!(Response::decode(&b).unwrap(), r);
    }
}

#[test]
fn malformed_requests_are_refused() {
    let bad: &[&[u8]] = &[
        &[],
        &[0x00],
        &[0x05, 0],
        &[0x81, 0, 1],
        // Hello without its version, and with a trailing byte.
        &[0x01, 0],
        &[0x01, 0, 1, 0],
        // DriveState: a 5-byte CDB, a CDB longer than the frame, data over 64.
        &[0x02, 0, 1, 5, 0xbb, 0, 0, 0, 0, 0],
        &[0x02, 0, 1, 12, 0xbb],
        // SetRetryCount without the count.
        &[0x03, 0, 1],
        &[0x04],
    ];
    for b in bad {
        assert!(Request::decode(b).is_err(), "{b:02x?}");
    }
    let mut big = vec![0x02, 0, 1, 6, 0x1b, 0, 0, 0, 0, 0, 65];
    big.extend([0u8; 65]);
    assert!(Request::decode(&big).is_err());
    // Over the request limit.
    assert!(Request::decode(&[0x01; MAX_REQUEST + 1]).is_err());
    // Replies: a boolean that is not 0/1, recovered fields without the flag,
    // invalid UTF-8, too many devices.
    for b in [
        &[0x82, 0, 0, 0, 0, 2, 0, 0, 0][..],
        &[0x82, 0, 0, 0, 0, 0, 1, 0, 0],
        &[0xe0, 1, 0, 2, 0xff, 0xfe],
        &[0x81, 0, 1, 9],
        &[0xe0, 99],
    ] {
        assert!(Response::decode(b).is_err(), "{b:02x?}");
    }
}

#[test]
fn frames() {
    let mut buf = Vec::new();
    write_frame(&mut buf, &[0x01, 0, 1]).unwrap();
    assert_eq!(buf, [0, 3, 0x01, 0, 1]);
    assert!(write_frame(&mut buf, &[]).is_err());
    let mut r = Cursor::new(buf.clone());
    assert_eq!(read_frame(&mut r, 16).unwrap(), Some(vec![0x01, 0, 1]));
    assert_eq!(read_frame(&mut r, 16).unwrap(), None);
    // Truncated inside the length, inside the body; zero and oversized lengths.
    for (b, max) in [
        (&[0u8][..], 16),
        (&[0, 3, 1], 16),
        (&[0, 0], 16),
        (&[0, 17, 0], 16),
        (&[0xff, 0xff], MAX_REQUEST),
    ] {
        assert!(read_frame(&mut Cursor::new(b), max).is_err(), "{b:?}");
    }
}

/// Random, truncated and bit-flipped payloads and streams never panic, and
/// whatever decodes encodes back to the same bytes (one meaning per frame).
#[test]
fn fuzz_codecs() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut seeds: Vec<Vec<u8>> = requests().iter().map(Request::encode).collect();
    seeds.extend(responses().iter().map(Response::encode));
    for i in 0..60_000 {
        let mut b = if i % 3 == 0 {
            let n = rng.below(80);
            (0..n).map(|_| rng.byte()).collect()
        } else {
            seeds[rng.below(seeds.len())].clone()
        };
        match rng.below(3) {
            0 if !b.is_empty() => {
                let at = rng.below(b.len());
                b[at] ^= 1 << rng.below(8);
            }
            1 => {
                let n = rng.below(b.len() + 1);
                b.truncate(n);
            }
            _ => {
                let at = rng.below(b.len() + 1);
                b.insert(at, rng.byte());
            }
        }
        if let Ok(r) = Request::decode(&b) {
            assert_eq!(r.encode(), b, "{r:?}");
        }
        if let Ok(r) = Response::decode(&b) {
            assert_eq!(r.encode(), b, "{r:?}");
        }
        // The same bytes as a stream of frames.
        let mut c = Cursor::new(&b);
        for _ in 0..8 {
            match read_frame(&mut c, MAX_REQUEST) {
                Ok(Some(f)) => assert!(!f.is_empty() && f.len() <= MAX_REQUEST),
                Ok(None) | Err(_) => break,
            }
        }
    }
}

#[test]
fn errors_keep_their_meaning() {
    let ua = WireError::from_transport(&TransportError::Sense {
        key: 6,
        asc: 0x29,
        ascq: 0,
    });
    assert!(crate::drivestate::is_unit_attention(&ua.into_transport()));
    let eperm = WireError::from_transport(&TransportError::Io(io::Error::from_raw_os_error(1)));
    match eperm.into_transport() {
        TransportError::Io(e) => assert_eq!(e.raw_os_error(), Some(1)),
        e => panic!("{e:?}"),
    }
    let refused = WireError::Refused("x".into()).into_transport();
    assert!(refused.is_pre_io() && refused.to_string().contains("drivesalvage-helper"));
    assert!(WireError::DeviceChanged("serial".into())
        .into_transport()
        .is_pre_io());
}

#[test]
fn cap_eff_parsing() {
    let s = "Name:\tx\nCapInh:\t0000000000000000\nCapEff:\t0000000000020000\n";
    assert_eq!(cap_eff(s), Some(1 << 17));
    assert_eq!(cap_eff("CapEff:\tzz\n"), None);
    assert_eq!(model_name("DSTEST  ", " VIRTUAL  BD "), "DSTEST VIRTUAL BD");
}

/// A device that answers INQUIRY and accepts SET CD SPEED; counts data-out
/// commands, which must never arrive through a helper transport.
struct LocalDrive(std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl MmcDevice for LocalDrive {
    fn execute(&mut self, cdb: &[u8], buf: &mut [u8]) -> MmcReply {
        if cdb[0] == 0x12 {
            buf.fill(b' ');
            buf[0] = 5;
            buf[4] = 31;
            buf[8..14].copy_from_slice(b"DSTEST");
            buf[16..23].copy_from_slice(b"VIRTUAL");
            return MmcReply::Good { transferred: 36 };
        }
        MmcReply::Good { transferred: 0 }
    }
    fn execute_out(&mut self, _: &[u8], _: &[u8]) -> MmcReply {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        MmcReply::Good { transferred: 0 }
    }
}

/// A scripted helper: answers Hello, records requests, replies with `reply`.
fn scripted(
    reply: impl Fn(&Request) -> Response + Send + 'static,
) -> (HelperClient, mpsc::Receiver<Request>) {
    let (a, b) = UnixStream::pair().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut r = b.try_clone().unwrap();
        let mut w = b;
        while let Ok(Some(f)) = read_frame(&mut r, MAX_REQUEST) {
            let req = Request::decode(&f).unwrap();
            let resp = match &req {
                Request::Hello { .. } => Response::Hello {
                    version: PROTOCOL_VERSION,
                    devices: vec![DeviceInfo::default()],
                },
                other => reply(other),
            };
            let _ = tx.send(req);
            if write_frame(&mut w, &resp.encode()).is_err() {
                break;
            }
        }
    });
    let c = HelperClient::over(Box::new(a.try_clone().unwrap()), Box::new(a)).unwrap();
    assert!(matches!(rx.recv().unwrap(), Request::Hello { version: 1 }));
    (c, rx)
}

#[test]
fn drive_state_goes_to_the_helper_reads_stay_local() {
    let _wd = watchdog("drive_state_goes_to_the_helper_reads_stay_local", 60);
    let local_out = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let inner = MockTransport::new().with_mmc(LocalDrive(local_out.clone()));
    let (client, rx) = scripted(|r| match r {
        Request::DriveState { data, .. } => Response::Done {
            transferred: data.len() as u32,
            recovered: None,
        },
        _ => Response::Error(WireError::Sense {
            key: 6,
            asc: 0x28,
            ascq: 0,
        }),
    });
    let mut t = HelperTransport::with_helper(inner, client, 0);
    assert!(t.uses_helper());
    // A read goes to the local device, not the helper.
    let d = HelperDevice::identify(&mut t, Path::new("/dev/sg9")).unwrap();
    assert_eq!(d.model, "DSTEST VIRTUAL");
    // SET CD SPEED goes to the helper, unchanged.
    let cmd = MmcCommand::set_cd_speed(706);
    t.mmc_drive_state(Policy::ReadOnlyWithDriveState, &cmd, &[])
        .unwrap();
    match rx.recv().unwrap() {
        Request::DriveState {
            device,
            policy,
            cdb,
            data,
        } => {
            assert_eq!((device, policy), (0, WIRE_DRIVE_STATE));
            assert_eq!(cdb, cmd.cdb());
            assert!(data.is_empty());
        }
        r => panic!("{r:?}"),
    }
    // The client checks first: refused under the read-only policy, unsent.
    assert!(t.mmc_drive_state(Policy::ReadOnly, &cmd, &[]).is_err());
    // A helper error keeps its sense data.
    let e = t.mmc_set_read_retry_count(Policy::ReadOnlyWithDriveState, 3);
    // LocalDrive returns no page 01h: the client refuses before the helper.
    assert!(e.is_err());
    assert!(rx.try_recv().is_err(), "nothing else reached the helper");
    assert_eq!(local_out.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[test]
fn the_helper_dying_is_an_error() {
    let _wd = watchdog("the_helper_dying_is_an_error", 60);
    let (a, b) = UnixStream::pair().unwrap();
    let t = thread::spawn(move || {
        let mut r = b.try_clone().unwrap();
        let mut w = b;
        let _ = read_frame(&mut r, MAX_REQUEST);
        let hello = Response::Hello {
            version: PROTOCOL_VERSION,
            devices: vec![],
        };
        write_frame(&mut w, &hello.encode()).unwrap();
        // Then it exits.
    });
    let mut c = HelperClient::over(Box::new(a.try_clone().unwrap()), Box::new(a)).unwrap();
    t.join().unwrap();
    let e = c.restore(0).unwrap_err();
    assert!(e.to_string().contains("drivesalvage-helper"), "{e}");
}

#[test]
fn a_wrong_protocol_version_is_refused() {
    let _wd = watchdog("a_wrong_protocol_version_is_refused", 60);
    let (a, b) = UnixStream::pair().unwrap();
    thread::spawn(move || {
        let mut r = b.try_clone().unwrap();
        let mut w = b;
        let _ = read_frame(&mut r, MAX_REQUEST);
        let hello = Response::Hello {
            version: 99,
            devices: vec![],
        };
        write_frame(&mut w, &hello.encode()).unwrap();
    });
    let e = HelperClient::over(Box::new(a.try_clone().unwrap()), Box::new(a)).unwrap_err();
    assert!(e.to_string().contains("protocol 99"), "{e}");
}

#[test]
fn direct_sends_itself() {
    let local_out = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let inner = MockTransport::new().with_mmc(LocalDrive(local_out.clone()));
    let mut t = HelperTransport::direct(inner);
    assert!(!t.uses_helper());
    t.mmc_drive_state(
        Policy::ReadOnlyWithDriveState,
        &MmcCommand::set_cd_speed(706),
        &[],
    )
    .unwrap();
    assert_eq!(local_out.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(t.restore().unwrap(), (true, String::new()));
}

/// pkexec by absolute path; without the variable (and always in release
/// builds) the launcher is pkexec.
#[test]
fn pkexec_is_not_looked_up_in_path() {
    assert_eq!(
        Launcher::pkexec().argv,
        vec![
            OsString::from("/usr/bin/pkexec"),
            OsString::from(HELPER_PATH)
        ]
    );
    assert!(Launcher::pkexec().is_pkexec());
    if std::env::var_os(LAUNCHER_ENV).is_none() {
        assert_eq!(Launcher::from_env(), Launcher::pkexec());
    }
}

#[test]
fn a_missing_launcher_is_explained() {
    let _wd = watchdog("a_missing_launcher_is_explained", 60);
    let l = Launcher::new(vec!["/nonexistent/drivesalvage-helper-launcher".into()]);
    let e = HelperClient::spawn(
        &l,
        &[HelperDevice {
            path: "/dev/sg9".into(),
            model: "DSTEST VIRTUAL".into(),
        }],
        None,
    )
    .unwrap_err();
    assert!(e.contains("cannot start drivesalvage-helper"), "{e}");
    // A launcher that exits at once (not a helper).
    let l = Launcher::new(vec!["true".into()]);
    let e = HelperClient::spawn(&l, &[], None).unwrap_err();
    assert!(
        e.contains("did not start") && e.contains("nothing was changed"),
        "{e}"
    );
}
