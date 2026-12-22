// SPDX-License-Identifier: GPL-3.0-or-later
//! The batch-1 hook points wired into the engine: alerts (to a local webhook
//! server), MusicBrainz names (from a local server), a robot loader (the
//! simulated one, moving discs between in-process drives) and live control
//! (one drive stopped, intake held, limits changed).
//!
//! Provenance: original test code.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use drivesalvage_archive::preset::Preset;
use drivesalvage_loader::sim::{Faults, SimLoader};
use drivesalvage_loader::Loader;
use drivesalvage_vdrive::audio::AudioCdSpec;
use serde_json::{json, Value};

use super::*;
use crate::archive::BatchControl;

/// The requests a test server got: (path, body).
type Seen = Arc<Mutex<Vec<(String, String)>>>;

/// A local HTTP server: `answer(path, body)` gives the response body (JSON,
/// status 200). Returns the port, the requests (path, body) and a stop.
fn http_server(
    answer: impl Fn(&str, &str) -> String + Send + 'static,
) -> (u16, Seen, Arc<AtomicBool>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let port = l.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let (s2, st2) = (seen.clone(), stop.clone());
    std::thread::spawn(move || {
        while !st2.load(Ordering::SeqCst) {
            let Ok((c, _)) = l.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            c.set_nonblocking(false).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut r = BufReader::new(c.try_clone().unwrap());
            let mut first = String::new();
            r.read_line(&mut first).unwrap();
            let mut len = 0usize;
            loop {
                let mut h = String::new();
                r.read_line(&mut h).unwrap();
                if h.trim().is_empty() {
                    break;
                }
                if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
            }
            let mut body = vec![0u8; len];
            r.read_exact(&mut body).unwrap();
            let path = first.split(' ').nth(1).unwrap_or("").to_owned();
            let body = String::from_utf8_lossy(&body).into_owned();
            let out = answer(&path, &body);
            s2.lock().unwrap().push((path, body));
            let mut c = c;
            let _ = write!(
                c,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}",
                out.len()
            );
        }
    });
    (port, seen, stop)
}

/// MusicBrainz's answer for `id`: one release, or two (`several`).
fn mb_answer(id: &str, several: bool) -> String {
    let release = |rid: &str, title: &str| {
        json!({"id": rid, "title": title, "date": "1999", "country": "NO",
               "artist-credit": [{"name": "Band A"}],
               "media": [{"position": 1, "discs": [{"id": id}],
                          "tracks": [{"title": "One"}, {"title": "Two"}, {"title": "Three"}]}]})
    };
    let mut releases = vec![release(
        "11111111-2222-3333-4444-555555555555",
        "Test Album",
    )];
    if several {
        releases.push(release(
            "99999999-2222-3333-4444-555555555555",
            "Test Album (reissue)",
        ));
    }
    json!({"id": id, "releases": releases}).to_string()
}

/// A feeder with discs from closures (audio CDs are not image files).
fn feeder_of(
    path: &str,
    discs: Vec<Box<dyn Fn() -> Medium + Send>>,
) -> runner::DriveMaker<'static> {
    let path = PathBuf::from(path);
    Box::new(move || {
        let mut it = discs.iter().map(|f| f());
        let first = it.next().unwrap();
        let mut f = Feeder::new(first, it.collect());
        f.path = path;
        Box::new(f) as Box<dyn Drive>
    })
}

/// An audio CD of `tracks` tracks (the TOC tells them apart).
fn audio(tracks: usize) -> Box<dyn Fn() -> Medium + Send> {
    Box::new(move || {
        AudioCdSpec::simple(tracks, 150, tracks as u64)
            .medium()
            .unwrap()
    })
}

fn iso(spec: Spec) -> Box<dyn Fn() -> Medium + Send> {
    Box::new(move || spec.medium())
}

fn hooks_run(
    a: &RunArgs,
    makers: Vec<runner::DriveMaker>,
    control: Option<&BatchControl>,
    loader: Option<Box<dyn Loader>>,
) -> (Summary, Vec<(Option<usize>, Value)>) {
    let mut seen = Vec::new();
    let mut ev = |d: Option<usize>, e: BatchEvent| {
        if !matches!(e, BatchEvent::Read { .. }) {
            seen.push((d, e.to_json()));
        }
    };
    let mut log = |f: &Path, e: &str, v: Value| folder_log(f, e, v);
    let never = || false;
    let mut hooks = BatchHooks::new(&never, &mut ev, &mut log);
    hooks.control = control;
    hooks.loader = loader;
    let s = run_drives(a, makers, &mut hooks).unwrap();
    (s, seen)
}

#[test]
fn alerts_and_names_from_a_batch() {
    let dir = tmp("alerts");
    let lib = dir.join("LIB");
    let (wedding, _) = make_iso(&dir, "wedding", 1, 5, 0);
    let (film, _) = make_iso(&dir, "film", 1, 7, 0);
    let mut css = spec(&film, MediaKind::DvdRom);
    css.cpst = 1;
    // The webhook and MusicBrainz, both local.
    let (hook_port, posts, hook_stop) = http_server(|_, _| "{}".into());
    let lookups = Arc::new(Mutex::new(0u32));
    let l2 = lookups.clone();
    let (mb_port, mb_seen, mb_stop) = http_server(move |path, _| {
        let id = path
            .trim_start_matches("/ws/2/discid/")
            .split('?')
            .next()
            .unwrap()
            .to_owned();
        let mut n = l2.lock().unwrap();
        *n += 1;
        mb_answer(&id, *n > 1)
    });
    let cfg = dir.join("cfg");
    fs::create_dir_all(&cfg).unwrap();
    let mut c = drivesalvage_notify::Config::default();
    for (k, v) in [
        ("desktop", "off".to_owned()),
        ("webhook.url", format!("http://127.0.0.1:{hook_port}/hook")),
        ("webhook.enabled", "on".into()),
        ("events.disc-archived", "on".into()),
        // Every disk is "nearly full" below 100 million GB.
        ("storage-min-gb", "100000000".into()),
    ] {
        c.set(k, &v).unwrap();
    }
    c.save(&cfg.join(drivesalvage_notify::config::CONFIG_FILE))
        .unwrap();
    let broken_ejects = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let be = broken_ejects.clone();
    let makers: Vec<runner::DriveMaker> = vec![
        feeder_of(
            "/dev/sr-a",
            vec![
                audio(3),
                audio(4),
                iso(spec(&wedding, MediaKind::DvdRom)),
                iso(css),
            ],
        ),
        Box::new(move || {
            Box::new(Broken {
                changed: std::rc::Rc::new(Cell::new(false)),
                ejects: be,
            }) as Box<dyn Drive>
        }),
    ];
    let mut a = args(&lib);
    a.drives = vec!["/dev/sr-a".into(), "/dev/sr-broken".into()];
    a.passes = 1;
    a.max_failures = Some(2);
    a.protection = ProtectionPolicy::Skip;
    a.alerts = Some(cfg.clone());
    a.names = true;
    a.names_server = Some(format!("http://127.0.0.1:{mb_port}"));
    let (s, seen) = hooks_run(&a, makers, None, None);
    hook_stop.store(true, Ordering::SeqCst);
    mb_stop.store(true, Ordering::SeqCst);
    assert_eq!(s.archived.len(), 3, "{s:?}");
    assert_eq!(s.refused.len(), 1, "{s:?}");
    // Names: the first audio CD has one release (its title), the second
    // two ("needs a name"); the data disc is not looked up.
    assert_eq!(mb_seen.lock().unwrap().len(), 2);
    let named: Vec<&Value> = seen
        .iter()
        .map(|(_, v)| v)
        .filter(|v| v["type"] == "names")
        .collect();
    assert_eq!(named.len(), 2, "{named:?}");
    assert_eq!(named[0]["status"], "named");
    assert_eq!(named[1]["status"], "needs-a-name");
    assert_eq!(named[1]["matches"], 2);
    let l = Library::open(&lib, false).unwrap();
    let first = named[0]["id"].as_str().unwrap();
    let (folder, r) = l.find(first).unwrap();
    assert!(
        r.title.as_deref().unwrap().contains("Band A - Test Album"),
        "{:?}",
        r.title
    );
    assert!(folder.join(crate::audio_names::NAMES_FILE).exists());
    let cat = Catalogue::load(&l).unwrap();
    let e = cat.entries.iter().find(|e| e.record.id == first).unwrap();
    assert_eq!(e.record.title, r.title, "the catalogue has the title");
    let second = named[1]["id"].as_str().unwrap();
    assert!(l.find(second).unwrap().1.title.is_none());
    let waiting = crate::audio_names::needs_a_name(&l).unwrap();
    assert_eq!(waiting.len(), 1);
    // Alerts: every kind the batch raised reached the webhook.
    let posts = posts.lock().unwrap();
    let events: Vec<String> = posts
        .iter()
        .map(|(_, b)| {
            serde_json::from_str::<Value>(b).unwrap()["event"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    let count = |n: &str| events.iter().filter(|e| *e == n).count();
    assert_eq!(count("disc-archived"), 3, "{events:?}");
    assert_eq!(count("protected-refused"), 1, "{events:?}");
    // Two failed loads in the broken drive, then the drive itself.
    assert_eq!(count("disc-attention"), 3, "{events:?}");
    assert_eq!(count("storage-low"), 1, "{events:?}");
    assert_eq!(count("drives-idle"), 1, "{events:?}");
    assert_eq!(count("batch-completed"), 1, "{events:?}");
    assert_eq!(events.last().unwrap(), "batch-completed");
    assert!(posts.iter().all(|(p, _)| p == "/hook"));
    let done: Value = serde_json::from_str(&posts.last().unwrap().1).unwrap();
    assert!(done["message"].as_str().unwrap().contains("Report:"));
    fs::remove_dir_all(dir).unwrap();
}

/// The simulated robot, telling the in-process drives which disc it put in.
struct TestLoader {
    sim: Arc<Mutex<SimLoader>>,
    trays: Arc<Mutex<Vec<Option<u32>>>>,
}

impl TestLoader {
    fn sync(&self) {
        let s = self.sim.lock().unwrap();
        *self.trays.lock().unwrap() = s.drives.clone();
    }
}

impl Loader for TestLoader {
    fn info(&mut self) -> drivesalvage_loader::Result<drivesalvage_loader::Info> {
        self.sim.lock().unwrap().info()
    }
    fn home(&mut self) -> drivesalvage_loader::Result<()> {
        self.sim.lock().unwrap().home()
    }
    fn load(&mut self, d: u32) -> drivesalvage_loader::Result<()> {
        let r = self.sim.lock().unwrap().load(d);
        self.sync();
        r
    }
    fn unload(&mut self, d: u32) -> drivesalvage_loader::Result<()> {
        let r = self.sim.lock().unwrap().unload(d);
        self.sync();
        r
    }
    fn reject(&mut self, d: u32) -> drivesalvage_loader::Result<()> {
        let r = self.sim.lock().unwrap().reject(d);
        self.sync();
        r
    }
    fn status(&mut self) -> drivesalvage_loader::Result<drivesalvage_loader::Status> {
        self.sim.lock().unwrap().status()
    }
    fn pause(&mut self) -> drivesalvage_loader::Result<()> {
        self.sim.lock().unwrap().pause()
    }
    fn resume(&mut self) -> drivesalvage_loader::Result<()> {
        self.sim.lock().unwrap().resume()
    }
    fn recover(&mut self) -> drivesalvage_loader::Result<()> {
        self.sim.lock().unwrap().recover()
    }
    fn abort(&mut self) -> drivesalvage_loader::Result<()> {
        self.sim.lock().unwrap().abort()
    }
}

/// A drive whose disc is the one the robot put in its slot.
struct RobotDrive {
    path: PathBuf,
    slot: usize,
    discs: Vec<Spec>,
    trays: Arc<Mutex<Vec<Option<u32>>>>,
    current: Option<u32>,
    shared: SharedDrive,
}

impl Drive for RobotDrive {
    fn path(&self) -> &Path {
        &self.path
    }

    fn open(&mut self) -> Result<(Box<dyn Transport>, Option<usize>), String> {
        let want = self.trays.lock().unwrap()[self.slot];
        if want != self.current {
            self.shared.get_mut().take_medium();
            if let Some(n) = want {
                let m = self.discs[n as usize - 1].medium();
                self.shared.get_mut().insert(m);
            }
            self.current = want;
        }
        Ok((Box::new(in_process_shared(&self.shared)), Some(65536)))
    }

    fn eject(&mut self) -> Result<String, String> {
        Err("a robot drive's tray is the robot's".into())
    }
}

fn robot(
    discs: Vec<Spec>,
    faults: Faults,
) -> (
    Arc<Mutex<SimLoader>>,
    Box<dyn Loader>,
    runner::DriveMaker<'static>,
) {
    let mut s = SimLoader::new(1, discs.len() as u32);
    s.faults = faults;
    let sim = Arc::new(Mutex::new(s));
    let trays = Arc::new(Mutex::new(vec![None]));
    let l = TestLoader {
        sim: sim.clone(),
        trays: trays.clone(),
    };
    let maker: runner::DriveMaker = Box::new(move || {
        Box::new(RobotDrive {
            path: PathBuf::from("/dev/sr-robot"),
            slot: 0,
            discs,
            trays,
            current: None,
            shared: SharedDrive::new(VirtualDrive::new(DriveConfig::default())),
        }) as Box<dyn Drive>
    });
    (sim, Box::new(l), maker)
}

#[test]
fn a_loader_feeds_the_drive_and_rejects() {
    let dir = tmp("loader");
    let lib = dir.join("LIB");
    let (wedding, _) = make_iso(&dir, "wedding", 1, 5, 0);
    let (film, _) = make_iso(&dir, "film", 1, 7, 0);
    let (holiday, _) = make_iso(&dir, "holiday", 1, 3, 0);
    let mut css = spec(&film, MediaKind::DvdRom);
    css.cpst = 1;
    let discs = vec![
        spec(&wedding, MediaKind::DvdRom),
        css,
        spec(&holiday, MediaKind::CdR),
    ];
    let (sim, l, maker) = robot(discs.clone(), Faults::default());
    let mut a = args(&lib);
    a.drives = vec!["/dev/sr-robot".into()];
    a.passes = 1;
    a.protection = ProtectionPolicy::Skip;
    a.loader = Some("sim".into());
    let (s, seen) = hooks_run(&a, vec![maker], None, Some(l));
    assert_eq!(s.archived.len(), 2, "{s:?}");
    assert_eq!(s.refused.len(), 1, "{s:?}");
    assert_eq!(s.ended, "the loader has no more discs", "{s:?}");
    {
        let sim = sim.lock().unwrap();
        assert_eq!(sim.output, [1, 3], "done discs to the output bin");
        assert_eq!(sim.rejected, [2], "the protected disc to the reject bin");
        assert!(sim.input.is_empty());
    }
    // The robot moved the discs: the tray was never opened.
    assert!(!seen.iter().any(|(_, v)| v["type"] == "ejected"));
    let empty: Vec<&Value> = seen
        .iter()
        .map(|(_, v)| v)
        .filter(|v| v["type"] == "loader")
        .collect();
    assert_eq!(empty.len(), 1);
    assert_eq!(empty[0]["kind"], "input-empty");
    assert!(s.drives[0].attention.is_none());

    // A jam on the second load: the drive needs attention.
    let lib2 = dir.join("LIB2");
    let (sim, l, maker) = robot(
        discs,
        Faults {
            jam_on_load: Some(2),
            ..Faults::default()
        },
    );
    let mut a = args(&lib2);
    a.drives = vec!["/dev/sr-robot".into()];
    a.passes = 1;
    let (s, seen) = hooks_run(&a, vec![maker], None, Some(l));
    assert_eq!(s.archived.len(), 1, "{s:?}");
    let att = s.drives[0].attention.as_deref().unwrap_or_default();
    assert!(att.contains("could not load"), "{att}");
    let jam = seen.iter().find(|(_, v)| v["type"] == "loader").unwrap();
    assert_eq!(jam.1["kind"], "jam");
    assert_eq!(jam.1["needs_person"], true);
    assert_eq!(sim.lock().unwrap().output, [1]);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn one_drive_stopped_intake_held_and_limits_changed() {
    let dir = tmp("control");
    let lib = dir.join("LIB");
    let (wedding, _) = make_iso(&dir, "wedding", 1, 5, 0);
    let (holiday, _) = make_iso(&dir, "holiday", 1, 3, 0);
    let (film, _) = make_iso(&dir, "film", 1, 7, 0);
    let makers = vec![
        feeder(
            "/dev/sr-a",
            vec![
                spec(&wedding, MediaKind::DvdRom),
                spec(&holiday, MediaKind::CdR),
            ],
        ),
        feeder("/dev/sr-b", vec![spec(&film, MediaKind::DvdRom)]),
    ];
    let mut a = args(&lib);
    a.drives = vec!["/dev/sr-a".into(), "/dev/sr-b".into()];
    a.passes = 1;
    let control = BatchControl::default();
    control.stop_drive(1);
    control.set_hold(true);
    let bad = Preset {
        name: "live".into(),
        passes: Some(0),
        ..Preset::default()
    };
    assert!(control.set_limits(&a, Some(bad)).is_err());
    let limits = Preset {
        name: "live".into(),
        max_discs: Some(1),
        ..Preset::default()
    };
    control.set_limits(&a, Some(limits)).unwrap();
    let (s, seen) = std::thread::scope(|sc| {
        sc.spawn(|| {
            std::thread::sleep(Duration::from_millis(400));
            control.set_hold(false);
        });
        hooks_run(&a, makers, Some(&control), None)
    });
    assert_eq!(s.archived.len(), 1, "{s:?}");
    assert_eq!(s.archived[0].label, "WEDDING");
    assert!(seen
        .iter()
        .any(|(d, v)| *d == Some(0) && v["type"] == "waiting" && v["state"] == "intake paused"));
    let done_b = seen
        .iter()
        .find(|(d, v)| *d == Some(1) && v["type"] == "drive_done")
        .unwrap();
    assert_eq!(done_b.1["reason"], "stopped (this drive only)");
    assert_eq!(s.ended, "1 disc done", "{s:?}");
    fs::remove_dir_all(dir).unwrap();
}
