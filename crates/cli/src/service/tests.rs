// SPDX-License-Identifier: GPL-3.0-or-later
//! The background service in-process: fake drives whose trays the test
//! fills, a socket in a temporary runtime folder, the API's round trips
//! (also malformed, hostile and oversized requests), the event stream, and
//! a restart with a queued job.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use drivesalvage_transport::Transport;
use drivesalvage_vdrive::{
    in_process_shared, DriveConfig, MediaKind, Medium, SharedDrive, VirtualDrive,
};

use super::api::API_VERSION;
use super::client;
use super::config::ServiceConfig;
use super::daemon::{Env, Service, State};
use super::server;
use crate::archive::engine::Drive;
use crate::archive::tests::{make_iso, tmp};
use crate::archive::BatchEvent;

/// What is in each fake drive: an image (and its kind), and a counter
/// that changes with every change of disc.
#[derive(Default)]
struct Trays {
    slots: BTreeMap<PathBuf, (Option<(PathBuf, MediaKind)>, u64)>,
}

type TraysRef = Arc<Mutex<Trays>>;

fn insert(t: &TraysRef, drive: &str, image: &Path, kind: MediaKind) {
    let mut t = t.lock().unwrap();
    let s = t.slots.entry(PathBuf::from(drive)).or_default();
    s.0 = Some((image.to_owned(), kind));
    s.1 += 1;
}

fn take_out(t: &TraysRef, drive: &Path) -> bool {
    let mut t = t.lock().unwrap();
    let Some(s) = t.slots.get_mut(drive) else {
        return false;
    };
    let had = s.0.take().is_some();
    s.1 += 1;
    had
}

/// A drive that shows its tray's disc.
struct TrayDrive {
    path: PathBuf,
    trays: TraysRef,
    seen: u64,
    shared: SharedDrive,
}

impl Drive for TrayDrive {
    fn path(&self) -> &Path {
        &self.path
    }

    fn open(&mut self) -> Result<(Box<dyn Transport>, Option<usize>), String> {
        let (disc, gen) = self
            .trays
            .lock()
            .unwrap()
            .slots
            .get(&self.path)
            .cloned()
            .unwrap_or_default();
        if gen != self.seen {
            self.shared.get_mut().take_medium();
            if let Some((image, kind)) = disc {
                let m = Medium::open(&image, Some(kind)).map_err(|e| e.to_string())?;
                self.shared.get_mut().insert(m);
            }
            self.seen = gen;
        }
        Ok((Box::new(in_process_shared(&self.shared)), Some(65536)))
    }

    fn eject(&mut self) -> Result<String, String> {
        take_out(&self.trays, &self.path);
        Ok("test tray".into())
    }
}

fn env(dir: &Path, trays: &TraysRef, log: Arc<Mutex<Vec<String>>>) -> Env {
    let (t1, t2, t3, t4) = (trays.clone(), trays.clone(), trays.clone(), trays.clone());
    Env {
        drive: Arc::new(move |p: &Path| {
            let (path, trays) = (p.to_path_buf(), t1.clone());
            Box::new(move || {
                Box::new(TrayDrive {
                    path,
                    trays,
                    seen: 0,
                    shared: SharedDrive::new(VirtualDrive::new(DriveConfig::default())),
                }) as Box<dyn Drive>
            })
        }),
        present: Arc::new(move |p: &Path| {
            Ok(t2
                .lock()
                .unwrap()
                .slots
                .get(p)
                .is_some_and(|s| s.0.is_some()))
        }),
        eject: Arc::new(move |p: &Path| {
            take_out(&t3, p);
            Ok("test tray".into())
        }),
        all_drives: Arc::new(move |_| t4.lock().unwrap().slots.keys().cloned().collect()),
        state_file: dir.join("state/service-state.json"),
        alerts_dir: dir.join("no-alerts"),
        tune: Some(Arc::new(|a| {
            a.poll_ms = 10;
            a.passes = 1;
        })),
        log: Arc::new(move |m: &str| log.lock().unwrap().push(m.to_owned())),
    }
}

fn trays(drives: &[&str]) -> TraysRef {
    let t = Arc::new(Mutex::new(Trays::default()));
    for d in drives {
        t.lock().unwrap().slots.insert(PathBuf::from(d), (None, 0));
    }
    t
}

fn config(lib: &Path) -> ServiceConfig {
    ServiceConfig {
        library: Some(lib.to_owned()),
        poll_seconds: 1,
        // A batch ends one second after its last disc.
        idle_minutes: 1.0 / 60.0,
        alerts: false,
        ..ServiceConfig::default()
    }
}

/// A running service on a socket in `dir/run`.
struct Running {
    svc: Service,
    sock: PathBuf,
    stop: Arc<AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

fn start(dir: &Path, svc: Service, max_clients: usize) -> Running {
    let sock = dir.join("run/drivesalvage/service.sock");
    let l = server::bind(&sock).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let mut threads = svc.start_threads();
    let (s2, st2) = (svc.clone(), stop.clone());
    threads.push(std::thread::spawn(move || {
        server::serve(&s2, &l, &st2, max_clients);
    }));
    Running {
        svc,
        sock,
        stop,
        threads,
    }
}

impl Running {
    fn call(&self, cmd: &str, args: Value) -> Result<Value, client::ClientError> {
        client::call(&self.sock, cmd, args, Duration::from_secs(10))
    }

    fn end(self) {
        self.svc.shutdown();
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        for t in self.threads {
            t.join().unwrap();
        }
    }
}

fn wait_for(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(secs), "timed out: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Sends raw bytes and reads one response line.
fn raw(sock: &Path, bytes: &[u8]) -> Value {
    let mut s = UnixStream::connect(sock).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let _ = s.write_all(bytes);
    let _ = s.shutdown(std::net::Shutdown::Write);
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap_or(Value::Null)
}

#[test]
fn lifecycle_socket_and_hostile_requests() {
    let dir = tmp("svc-life");
    let t = trays(&["/dev/sr-a"]);
    let log = Arc::new(Mutex::new(Vec::new()));
    let svc = Service::new(env(&dir, &t, log), None, config(&dir.join("LIB")));
    let r = start(&dir, svc, 3);
    // Owner only: a 0700 folder and a 0600 socket.
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(r.sock.parent().unwrap()), 0o700);
    assert_eq!(mode(&r.sock), 0o600);
    // A second service on the same socket is refused.
    let e = server::bind(&r.sock).unwrap_err();
    assert!(e.contains("already running"), "{e}");
    let h = r.call("hello", json!({})).unwrap();
    assert_eq!(h["api_version"], API_VERSION);
    assert!(h["commands"].as_array().unwrap().len() >= 12);
    let s = r.call("status", json!({})).unwrap();
    assert_eq!(s["intake"], "on");
    assert_eq!(s["drives"][0]["path"], "/dev/sr-a");
    assert_eq!(s["drives"][0]["state"], "idle");
    assert!(s["batch"].is_null());
    // Malformed and hostile lines: an error each, and the service lives on.
    for (bytes, code) in [
        (&b"not json\n"[..], "bad-json"),
        (b"\xff\xfe\x00\x01\n", "bad-json"),
        (b"[]\n", "bad-json"),
        (b"{\"cmd\":\"rm -rf\"}\n", "unknown-command"),
        (b"{\"cmd\":\"eject\",\"drive\":\"/dev/sda\"}\n", "not-found"),
        (
            b"{\"cmd\":\"stop_drive\",\"drive\":\"/dev/sr-zz\"}\n",
            "not-found",
        ),
        (b"{\"cmd\":\"batch\",\"batch\":\"../x\"}\n", "bad-request"),
        (b"{\"cmd\":\"stop\",\"job\":\"job-404\"}\n", "not-found"),
        (
            b"{\"cmd\":\"status\",\"api_version\":2}\n",
            "unsupported-version",
        ),
        (b"{\"cmd\":\"subscribe\",\"x\":", "bad-json"),
    ] {
        let v = raw(&r.sock, bytes);
        assert_eq!(v["ok"], false, "{v}");
        assert_eq!(
            v["error"]["code"],
            code,
            "{}",
            String::from_utf8_lossy(bytes)
        );
    }
    let deep = format!(
        "{{\"cmd\":\"start\",\"limits\":{}{}}}\n",
        "[".repeat(40_000),
        "]".repeat(20_000)
    );
    assert_eq!(raw(&r.sock, deep.as_bytes())["ok"], false);
    // Oversized: refused before it is all read; the connection closes.
    let mut big = b"{\"cmd\":\"status\",\"pad\":\"".to_vec();
    big.extend(std::iter::repeat_n(b'x', 200_000));
    big.extend_from_slice(b"\"}\n");
    let v = raw(&r.sock, &big);
    assert_eq!(v["error"]["code"], "too-large", "{v}");
    // Several requests on one connection, ids echoed.
    let mut s = UnixStream::connect(&r.sock).unwrap();
    s.write_all(b"{\"cmd\":\"hello\",\"id\":1}\n\n{\"cmd\":\"status\",\"id\":\"two\"}\n")
        .unwrap();
    let mut rd = BufReader::new(s.try_clone().unwrap());
    for want in [json!(1), json!("two")] {
        let mut l = String::new();
        rd.read_line(&mut l).unwrap();
        let v: Value = serde_json::from_str(&l).unwrap();
        assert_eq!(v["id"], want);
        assert_eq!(v["ok"], true);
    }
    // Connections are limited (3 here): the 4th is turned away.
    let a = UnixStream::connect(&r.sock).unwrap();
    let b = UnixStream::connect(&r.sock).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let mut c = UnixStream::connect(&r.sock).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut got = String::new();
    let _ = c.read_to_string(&mut got);
    assert!(got.contains("too-many-clients"), "{got}");
    drop((a, b, s, rd));
    std::thread::sleep(Duration::from_millis(300));
    assert!(r.call("hello", json!({})).is_ok(), "alive after all that");
    r.end();
    assert!(!client::running(&dir.join("run/drivesalvage/service.sock")));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn discs_inserted_while_it_runs_with_stream_stop_and_drive_stop() {
    let dir = tmp("svc-run");
    let lib = dir.join("LIB");
    let (wedding, _) = make_iso(&dir, "wedding", 1, 5, 0);
    let (holiday, _) = make_iso(&dir, "holiday", 1, 3, 0);
    let (film, _) = make_iso(&dir, "film", 1, 7, 0);
    let t = trays(&["/dev/sr-a", "/dev/sr-b"]);
    let log = Arc::new(Mutex::new(Vec::new()));
    let svc = Service::new(env(&dir, &t, log.clone()), None, config(&lib));
    let r = start(&dir, svc, 8);
    let mut sub = client::subscribe(&r.sock, Duration::from_secs(30)).unwrap();
    // A disc goes in: the watcher starts a batch on both drives.
    insert(&t, "/dev/sr-a", &wedding, MediaKind::DvdRom);
    let mut types = Vec::new();
    let mut parsed = 0;
    loop {
        let v = sub.next_event().expect("an event");
        let ty = v["type"].as_str().unwrap().to_owned();
        if ty == "service" {
            types.push(format!("service:{}", v["event"].as_str().unwrap()));
        } else {
            assert!(v["job"].is_string(), "{v}");
            if BatchEvent::from_json(&v).is_some() {
                parsed += 1;
            }
            // A second disc in the other drive while the batch runs.
            if ty == "batch_started" {
                insert(&t, "/dev/sr-b", &holiday, MediaKind::CdR);
            }
            types.push(ty.clone());
        }
        if types.last().map(String::as_str) == Some("service:job_ended") {
            break;
        }
    }
    for want in [
        "service:job_queued",
        "service:job_started",
        "batch_started",
        "disc",
        "disc_done",
        "batch_ended",
    ] {
        assert!(types.iter().any(|t| t == want), "{want} in {types:?}");
    }
    assert_eq!(
        types.iter().filter(|t| *t == "disc_done").count(),
        2,
        "{types:?}"
    );
    assert!(parsed > 5);
    let s = r.call("status", json!({})).unwrap();
    assert_eq!(s["last_batch"]["discs"], 2, "{s}");
    assert_eq!(s["recent"][0]["state"], "done");
    assert_eq!(s["recent"][0]["source"], "disc");
    // Batches and search through the API.
    let b = r.call("batches", json!({})).unwrap();
    assert_eq!(b.as_array().unwrap().len(), 1);
    let id = b[0]["id"].as_str().unwrap().to_owned();
    let full = r.call("batch", json!({"batch": id})).unwrap();
    assert_eq!(full["discs"].as_array().unwrap().len(), 2);
    let hits = r.call("search", json!({"words": "holiday"})).unwrap();
    assert_eq!(hits[0]["name"], "HOLIDAY", "{hits}");
    // The discs were ejected (the trays are empty): nothing starts.
    std::thread::sleep(Duration::from_millis(1500));
    assert!(r.call("status", json!({})).unwrap()["batch"].is_null());

    // A batch by request, one drive stopped, then the batch stopped.
    let j = r
        .call(
            "start",
            json!({"job": "web-1", "name": "By request", "limits": {"wait_seconds": 60}}),
        )
        .unwrap();
    assert_eq!(j["created"], true);
    // Asking again with the same id gives the same job.
    let again = r.call("start", json!({"job": "web-1"})).unwrap();
    assert_eq!(again["created"], false);
    assert_eq!(again["job"]["id"], "web-1");
    wait_for("the batch runs", 20, || {
        r.call("status", json!({})).unwrap()["batch"]["job"] == "web-1"
    });
    let d = r.call("stop_drive", json!({"drive": "/dev/sr-b"})).unwrap();
    assert_eq!(d["stopping"], true);
    // Stopping it again is fine.
    assert_eq!(
        r.call("stop_drive", json!({"drive": "/dev/sr-b"})).unwrap()["stopping"],
        true
    );
    wait_for("drive b ends", 20, || {
        let s = r.call("status", json!({})).unwrap();
        s["drives"][1]["state"] == "done"
    });
    // Drive a still works: a disc goes in and is archived.
    insert(&t, "/dev/sr-a", &film, MediaKind::DvdRom);
    wait_for("the film is archived", 30, || {
        let s = r.call("status", json!({})).unwrap();
        s["batch"]["counts"]["done"] == 1
    });
    // Limits for the next disc, checked first.
    let e = r
        .call("limits", json!({"limits": {"passes": 0}}))
        .unwrap_err();
    assert!(
        matches!(e, client::ClientError::Api { ref code, .. } if code == "bad-request"),
        "{e:?}"
    );
    let l = r
        .call("limits", json!({"limits": {"passes": 2, "minutes": 5}}))
        .unwrap();
    assert_eq!(l["limits"]["passes"], 2);
    assert_eq!(
        r.call("status", json!({})).unwrap()["batch"]["limits"]["minutes"],
        5.0
    );
    // Pause and resume are idempotent.
    assert_eq!(r.call("pause", json!({})).unwrap()["changed"], true);
    assert_eq!(r.call("pause", json!({})).unwrap()["changed"], false);
    assert_eq!(r.call("resume", json!({})).unwrap()["changed"], true);
    let st = r.call("stop", json!({"job": "web-1"})).unwrap();
    assert_eq!(st["stopping"], true);
    wait_for("the batch stops", 20, || {
        r.call("status", json!({})).unwrap()["batch"].is_null()
    });
    let s = r.call("status", json!({})).unwrap();
    assert_eq!(s["recent"][0]["id"], "web-1");
    assert_eq!(s["recent"][0]["state"], "stopped");
    // Stopping a finished job again is fine.
    assert_eq!(
        r.call("stop", json!({"job": "web-1"})).unwrap()["stopping"],
        false
    );
    // Eject: a drive of the service only.
    insert(&t, "/dev/sr-b", &film, MediaKind::DvdRom);
    r.call("pause", json!({})).unwrap();
    let e = r.call("eject", json!({"drive": "/dev/sr-b"})).unwrap();
    assert_eq!(e["ejected"], true);
    assert!(t.lock().unwrap().slots[Path::new("/dev/sr-b")].0.is_none());
    r.end();
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_queued_job_survives_a_restart() {
    let dir = tmp("svc-restart");
    let lib = dir.join("LIB");
    let (wedding, _) = make_iso(&dir, "wedding", 1, 5, 0);
    let t = trays(&["/dev/sr-a"]);
    let log = Arc::new(Mutex::new(Vec::new()));
    let svc = Service::new(env(&dir, &t, log.clone()), None, config(&lib));
    let r = start(&dir, svc, 8);
    r.call("pause", json!({})).unwrap();
    let j = r
        .call(
            "start",
            json!({"job": "later", "name": "After the restart"}),
        )
        .unwrap();
    assert_eq!(j["job"]["state"], "queued");
    r.end();
    // Kept on disk.
    let (st, note) = State::load(&dir.join("state/service-state.json"));
    assert!(note.is_none());
    assert_eq!(st.queue.len(), 1);
    assert!(st.intake_paused);

    // A new service finds it; resumed, it runs.
    insert(&t, "/dev/sr-a", &wedding, MediaKind::DvdRom);
    let svc = Service::new(env(&dir, &t, log.clone()), None, config(&lib));
    let r = start(&dir, svc, 8);
    let s = r.call("status", json!({})).unwrap();
    assert_eq!(s["queue"][0]["id"], "later", "{s}");
    assert_eq!(s["intake"], "paused");
    r.call("resume", json!({})).unwrap();
    wait_for("the queued job ran", 30, || {
        let s = r.call("status", json!({})).unwrap();
        s["recent"][0]["id"] == "later"
    });
    let s = r.call("status", json!({})).unwrap();
    assert_eq!(s["recent"][0]["state"], "done", "{s}");
    assert_eq!(s["last_batch"]["discs"], 1);
    assert_eq!(s["last_batch"]["name"], "After the restart");
    r.end();

    // A batch that runs when the service stops (here it waits for a disc)
    // stays in the queue, and the next start runs it again.
    let (holiday, _) = make_iso(&dir, "holiday", 1, 3, 0);
    let svc = Service::new(env(&dir, &t, log.clone()), None, config(&lib));
    let r = start(&dir, svc, 8);
    r.call(
        "start",
        json!({"job": "interrupted", "limits": {"name": "x", "wait_seconds": 60}}),
    )
    .unwrap();
    wait_for("the job runs", 30, || {
        r.call("status", json!({})).unwrap()["batch"]["job"] == "interrupted"
    });
    r.end();
    let (st, _) = State::load(&dir.join("state/service-state.json"));
    assert_eq!(st.queue.len(), 1, "{:?}", st.queue);
    assert_eq!(st.queue[0].id, "interrupted");
    assert_eq!(st.queue[0].restarts, 1);
    let svc = Service::new(env(&dir, &t, log.clone()), None, config(&lib));
    let r = start(&dir, svc, 8);
    insert(&t, "/dev/sr-a", &holiday, MediaKind::DvdRom);
    wait_for("the interrupted job archived its disc", 30, || {
        let s = r.call("status", json!({})).unwrap();
        s["batch"]["job"] == "interrupted" && s["batch"]["counts"]["done"] == 1
    });
    r.call("stop", json!({"job": "interrupted"})).unwrap();
    wait_for("the job ended", 30, || {
        r.call("status", json!({})).unwrap()["recent"][0]["id"] == "interrupted"
    });
    let s = r.call("status", json!({})).unwrap();
    assert_eq!(s["recent"][0]["state"], "stopped", "{s}");
    assert_eq!(s["recent"][0]["restarts"], 1, "{s}");
    r.end();

    // A job that was running when the service died is queued again, and
    // fails after three restarts in a row; a damaged file is set aside.
    let p = dir.join("state/service-state.json");
    let (mut st, _) = State::load(&p);
    let mut j = st.history.last().unwrap().clone();
    j.state = "running".into();
    j.id = "crashed".into();
    j.restarts = 0;
    st.queue.push(j);
    st.save(&p).unwrap();
    let (st2, _) = State::load(&p);
    assert_eq!(st2.queue[0].state, "queued");
    assert_eq!(st2.queue[0].restarts, 1);
    let mut st3 = st2.clone();
    st3.queue[0].state = "running".into();
    st3.queue[0].restarts = 3;
    st3.save(&p).unwrap();
    let (st4, _) = State::load(&p);
    assert!(st4.queue.is_empty());
    assert_eq!(st4.history.last().unwrap().state, "failed");
    std::fs::write(&p, b"{\"queue\": [").unwrap();
    let (st5, note) = State::load(&p);
    assert!(note.unwrap().contains("damaged"));
    assert!(st5.queue.is_empty());
    assert!(p.with_extension("json.bad").exists());
    std::fs::remove_dir_all(dir).unwrap();
}
