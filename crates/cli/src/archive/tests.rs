// SPDX-License-Identifier: GPL-3.0-or-later
//! Batch archiving against the in-process virtual drive: a sequence of
//! generated discs, a duplicate, a damaged disc and its retry, a stop in the
//! middle of a read and its resume.

use std::cell::Cell;
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};

use drivesalvage_archive::catalogue::Catalogue;
use drivesalvage_archive::model::State;
use drivesalvage_archive::Library;
use drivesalvage_master::{plan, Options, ScanOptions, Time, Tree};
use drivesalvage_salvage::testkit::{jpeg_encode, JpegSpec};
use drivesalvage_transport::Transport;
use drivesalvage_vdrive::{
    in_process_shared, DriveConfig, MediaKind, Medium, Replay, SharedDrive, VirtualDrive,
};

mod hooks;

use super::engine::{folder_log, BatchEvent, BatchHooks, Drive, RunArgs};
use super::runner::{self, run_drives};
use super::*;

pub(crate) fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ds-archive-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

/// A disc image with photos and a text file; returns (image, source files).
pub(crate) fn make_iso(
    dir: &Path,
    name: &str,
    photos: usize,
    seed: u8,
    big: usize,
) -> (PathBuf, Vec<(String, Vec<u8>)>) {
    let src = dir.join(format!("src-{name}"));
    fs::create_dir_all(src.join("DCIM")).unwrap();
    let mut files = Vec::new();
    for i in 0..photos {
        let (w, h) = (48usize, 32usize);
        let rgb: Vec<u8> = (0..w * h * 3)
            .map(|p| (p as u8).wrapping_mul(seed.wrapping_add(i as u8 * 7)))
            .collect();
        let jpg = jpeg_encode(w, h, &rgb, &JpegSpec::grey());
        let p = format!("DCIM/IMG_{i:04}.JPG");
        fs::write(src.join(&p), &jpg).unwrap();
        files.push((p, jpg));
    }
    let text = format!("notes of {name}\n").repeat(10).into_bytes();
    fs::write(src.join("notes.txt"), &text).unwrap();
    files.push(("notes.txt".into(), text));
    if big > 0 {
        let data: Vec<u8> = (0..big).map(|i| (i % 251) as u8 ^ seed).collect();
        fs::write(src.join("video.mpg"), &data).unwrap();
        files.push(("video.mpg".into(), data));
    }
    let mut tree = Tree::from_dir(&src, &ScanOptions::default()).unwrap().tree;
    let time = Time::parse("2004-07-15T12:00:00Z").unwrap();
    tree.set_times(time);
    let mut o = Options::new(time);
    o.joliet = true;
    o.rock_ridge = true;
    o.ids.volume = name.to_uppercase();
    let image = dir.join(format!("{name}.iso"));
    plan(&tree, &o)
        .unwrap()
        .write_iso(&image, false, &mut |_| {})
        .unwrap();
    (image, files)
}

/// The LBA range holding `needle` in an ISO.
fn sectors_of(image: &Path, needle: &[u8]) -> std::ops::Range<i64> {
    let data = fs::read(image).unwrap();
    let at = data
        .windows(needle.len())
        .position(|w| w == needle)
        .unwrap();
    let first = (at / 2048) as i64;
    first..first + 4
}

/// A drive whose eject puts the next disc in (an operator feeding discs).
struct Feeder {
    path: PathBuf,
    shared: SharedDrive,
    queue: VecDeque<Medium>,
    ejects: u32,
}

impl Feeder {
    fn new(first: Medium, rest: Vec<Medium>) -> Feeder {
        Feeder {
            path: PathBuf::from("/dev/sr-test"),
            shared: SharedDrive::new(VirtualDrive::with_medium(DriveConfig::default(), first)),
            queue: rest.into(),
            ejects: 0,
        }
    }
}

impl Drive for Feeder {
    fn path(&self) -> &Path {
        &self.path
    }

    fn open(&mut self) -> Result<(Box<dyn Transport>, Option<usize>), String> {
        Ok((Box::new(in_process_shared(&self.shared)), Some(65536)))
    }

    fn eject(&mut self) -> Result<String, String> {
        self.ejects += 1;
        self.shared.get_mut().take_medium();
        if let Some(m) = self.queue.pop_front() {
            self.shared.get_mut().insert(m);
        }
        Ok("test feeder".into())
    }
}

fn args(lib: &Path) -> RunArgs {
    let mut a = RunArgs::new(PathBuf::from("/dev/sr-test"), lib.to_owned());
    a.wait_seconds = Some(1);
    a.poll_ms = 10;
    a
}

fn batch(
    a: &RunArgs,
    d: &mut Feeder,
    stop: &dyn Fn() -> bool,
    events: &mut dyn FnMut(BatchEvent),
) -> Summary {
    let mut log = |f: &Path, e: &str, v: serde_json::Value| folder_log(f, e, v);
    let mut ev = |_: Option<usize>, e: BatchEvent| events(e);
    let mut hooks = BatchHooks {
        stop,
        events: &mut ev,
        log: &mut log,
        namer: None,
        control: None,
        loader: None,
    };
    run_batch(a, d, &mut hooks).unwrap()
}

fn medium(image: &Path, kind: MediaKind, bad: Option<std::ops::Range<i64>>) -> Medium {
    let mut m = Medium::open(image, Some(kind)).unwrap();
    if let Some(b) = bad {
        m.set_replay(Replay::from_bad_ranges(vec![b], "damage"))
            .unwrap();
    }
    m
}

#[test]
fn a_box_of_discs() {
    let dir = tmp("box");
    let lib = dir.join("LIB");
    let (holiday, holiday_files) = make_iso(&dir, "holiday_2004", 3, 3, 0);
    let (wedding, _) = make_iso(&dir, "wedding", 2, 5, 300_000);
    let (scratched, scratched_files) = make_iso(&dir, "scratched", 1, 9, 200_000);
    let video = &scratched_files
        .iter()
        .find(|f| f.0 == "video.mpg")
        .unwrap()
        .1;
    let bad = sectors_of(&scratched, &video[50_000..50_064]);
    let mut d = Feeder::new(
        medium(&holiday, MediaKind::CdR, None),
        vec![
            medium(&wedding, MediaKind::DvdRom, None),
            medium(&holiday, MediaKind::CdR, None),
            medium(&scratched, MediaKind::DvdRom, Some(bad.clone())),
        ],
    );
    let mut a = args(&lib);
    a.passes = 2;
    let mut seen = Vec::new();
    let s = batch(&a, &mut d, &|| false, &mut |e| {
        if !matches!(e, BatchEvent::Read { .. }) {
            seen.push(e.to_json()["type"].as_str().unwrap().to_owned());
        }
    });
    assert_eq!(s.archived.len(), 3, "{s:?}");
    assert_eq!(s.skipped.len(), 1, "{s:?}");
    assert!(s.skipped[0].reason.contains("already archived"), "{s:?}");
    assert!(s.failed.is_empty(), "{s:?}");
    assert_eq!(s.ended, "no new disc arrived");
    assert_eq!(d.ejects, 4);
    assert!(seen.contains(&"waiting".to_owned()) && seen.contains(&"disc_done".to_owned()));
    let l = Library::open(&lib, false).unwrap();
    let cat = Catalogue::load(&l).unwrap();
    assert_eq!(cat.entries.len(), 3);
    let h = cat
        .entries
        .iter()
        .find(|e| e.record.label == "HOLIDAY_2004")
        .unwrap();
    assert_eq!(h.record.state, State::Complete, "{}", h.record.verdict);
    assert_eq!(h.record.medium, "cd");
    assert_eq!(h.record.profile.as_deref(), Some("CD-R"));
    assert!(h.record.fingerprint.data_complete);
    assert_eq!(h.file_count, 4);
    assert_eq!(h.thumbnails.len(), 3);
    // The extracted copies equal the sources.
    for (path, data) in &holiday_files {
        let row = h
            .files
            .iter()
            .find(|f| f.path.trim_start_matches('/') == path)
            .unwrap_or_else(|| panic!("{path} not in {:?}", h.files));
        assert_eq!(
            row.sha256.as_deref(),
            Some(drivesalvage_archive::fsutil::sha256(data).as_str())
        );
        assert_eq!(
            fs::read(l.root().join(&h.folder).join(row.copy.as_ref().unwrap())).unwrap(),
            *data
        );
    }
    assert_eq!(h.first_date.as_deref(), Some("2004-07-15"));
    // The damaged disc is on the retry list with its damaged file.
    let sc = cat
        .entries
        .iter()
        .find(|e| e.record.label == "SCRATCHED")
        .unwrap();
    assert_eq!(sc.record.state, State::Damaged, "{}", sc.record.verdict);
    assert_eq!(
        sc.record.damage.unreadable_sectors,
        (bad.end - bad.start) as u64
    );
    let v = sc
        .files
        .iter()
        .find(|f| f.path.ends_with("video.mpg"))
        .unwrap();
    assert_eq!(v.status, "damaged");
    assert_eq!(cat.retry_list().len(), 1);
    assert!(
        fs::read_to_string(l.root().join(&sc.folder).join("worklog.jsonl"))
            .unwrap()
            .contains("\"disc-archive\"")
    );

    // retry: only the damaged disc is accepted; a good drive finishes it.
    let mut d = Feeder::new(
        medium(&wedding, MediaKind::DvdRom, None),
        vec![medium(&scratched, MediaKind::DvdRom, None)],
    );
    let mut r = args(&lib);
    r.retry_only = true;
    let s = batch(&r, &mut d, &|| false, &mut |_| {});
    assert_eq!(s.skipped.len(), 1, "{s:?}");
    assert!(s.skipped[0].reason.contains("complete"), "{s:?}");
    assert_eq!(s.archived.len(), 1, "{s:?}");
    assert_eq!(s.archived[0].state, State::Complete, "{s:?}");
    assert!(s.needs_another_pass.is_empty());
    let cat = Catalogue::load(&l).unwrap();
    let sc = cat.get(&sc.record.id).unwrap();
    assert_eq!(sc.record.runs, 2);
    assert!(sc.record.export.as_deref().unwrap().starts_with("export-"));
    let v = sc
        .files
        .iter()
        .find(|f| f.path.ends_with("video.mpg"))
        .unwrap();
    assert_eq!(
        v.sha256.as_deref(),
        Some(drivesalvage_archive::fsutil::sha256(video).as_str())
    );
    // Nothing left to retry.
    let mut d = Feeder::new(medium(&scratched, MediaKind::DvdRom, None), vec![]);
    let s = batch(&r, &mut d, &|| false, &mut |_| {});
    assert!(s.ended.contains("no disc needs another pass"), "{s:?}");

    // The catalogue commands over the result.
    let lib_s = lib.to_string_lossy().into_owned();
    let cmd = |w: &[&str]| {
        let mut v: Vec<String> = w.iter().map(|s| s.to_string()).collect();
        v.insert(1, lib_s.clone());
        crate::api::run(&[vec!["archive".to_owned()], v].concat())
    };
    let d = cmd(&["search", "img_0001", "--type", "photo", "--json"]);
    assert_eq!(d.code, 0, "{}", d.err);
    let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
    assert_eq!(v["result"].as_array().unwrap().len(), 2, "{v}");
    let d = cmd(&["list"]);
    assert!(d.out.contains("3 disc(s)"), "{}", d.out);
    let d = cmd(&[
        "note",
        &h.record.id,
        "Summer in Norway",
        "--title",
        "Holiday 2004",
    ]);
    assert_eq!(d.code, 0, "{}", d.err);
    let d = cmd(&["show", &h.record.id]);
    assert!(
        d.out.contains("Summer in Norway") && d.out.contains("Holiday 2004"),
        "{}",
        d.out
    );
    let d = cmd(&["search", "norway"]);
    assert!(d.out.contains("1 disc(s) match"), "{}", d.out);
    let index = fs::read_to_string(l.index_path()).unwrap();
    let d = cmd(&["rebuild"]);
    assert_eq!(d.code, 0, "{}", d.err);
    assert_eq!(fs::read_to_string(l.index_path()).unwrap(), index);
    let d = cmd(&["export", "--html", &lib.join("html").to_string_lossy()]);
    assert_eq!(d.code, 0, "{}", d.err);
    assert!(lib.join("html/index.html").is_file());
    let d = cmd(&["duplicates", "--json"]);
    assert_eq!(d.code, 0, "{}", d.err);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn stop_mid_read_then_resume() {
    let dir = tmp("stop");
    let lib = dir.join("LIB");
    let (img, files) = make_iso(&dir, "family", 2, 11, 400_000);
    let mut d = Feeder::new(medium(&img, MediaKind::DvdRom, None), vec![]);
    let a = args(&lib);
    let stop = Cell::new(false);
    let s = batch(&a, &mut d, &|| stop.get(), &mut |e| {
        if let BatchEvent::Read {
            event: crate::optical::Event::Progress { done, .. },
            ..
        } = e
        {
            if done > 0 {
                stop.set(true);
            }
        }
    });
    assert_eq!(s.ended, "stopped");
    assert!(
        s.archived.is_empty(),
        "a stopped disc is not archived: {s:?}"
    );
    assert_eq!(d.ejects, 0, "a stopped disc stays in the drive");
    let l = Library::open(&lib, false).unwrap();
    let cat = Catalogue::load(&l).unwrap();
    assert_eq!(cat.entries.len(), 1);
    assert_eq!(cat.entries[0].record.state, State::Interrupted);
    // Run again: the same disc resumes into its project.
    let s = batch(&a, &mut d, &|| false, &mut |_| {});
    assert_eq!(s.archived.len(), 1, "{s:?}");
    assert_eq!(s.archived[0].state, State::Complete, "{s:?}");
    let cat = Catalogue::load(&l).unwrap();
    assert_eq!(cat.entries.len(), 1, "resumed, not a new disc");
    let e = &cat.entries[0];
    let big = e
        .files
        .iter()
        .find(|f| f.path.ends_with("video.mpg"))
        .unwrap();
    let src = &files.iter().find(|f| f.0 == "video.mpg").unwrap().1;
    assert_eq!(
        big.sha256.as_deref(),
        Some(drivesalvage_archive::fsutil::sha256(src).as_str())
    );
    // `--duplicates copy` archives the same disc again, separately.
    let mut d = Feeder::new(medium(&img, MediaKind::DvdRom, None), vec![]);
    let mut c = args(&lib);
    c.on_duplicate = OnDuplicate::Copy;
    c.extract = false;
    let s = batch(&c, &mut d, &|| false, &mut |_| {});
    assert_eq!(s.archived.len(), 1, "{s:?}");
    assert_eq!(s.archived[0].id, format!("{}-2", e.record.id));
    let cat = Catalogue::load(&l).unwrap();
    assert_eq!(
        cat.get(&s.archived[0].id)
            .unwrap()
            .record
            .copy_of
            .as_deref(),
        Some(e.record.id.as_str())
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn parses_and_refuses() {
    let p = |w: &[&str]| parse(&w.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    let Ok(Some(ArchiveCmd::Run(a, o))) = p(&[
        "run",
        "--drive",
        "/dev/sr1",
        "--library",
        "L",
        "--passes",
        "5",
        "--minutes",
        "0.5",
        "--fua-retries",
        "--retry-budget",
        "8",
        "--progress",
        "jsonl",
        "--no-eject",
    ]) else {
        panic!()
    };
    assert_eq!((a.passes, a.disc_seconds, a.eject), (5, 30, false));
    assert_eq!(a.read_options, ["--fua-retries", "--retry-budget", "8"]);
    assert_eq!(o.progress, ProgressMode::Jsonl);
    let Ok(Some(ArchiveCmd::Run(a, _))) =
        p(&["retry", "L", "--drive", "/dev/sr1", "--disc", "abc"])
    else {
        panic!()
    };
    assert!(a.retry_only && a.only_disc.as_deref() == Some("abc"));
    assert!(matches!(
        p(&["search", "L", "2004", "--type", "photos"]),
        Ok(Some(ArchiveCmd::Search { .. }))
    ));
    assert!(p(&[]).unwrap().is_none());
    for bad in [
        &["run", "--library", "L"][..],
        &["run", "--drive", "d", "L", "--passes", "0"],
        &["run", "--drive", "d", "L", "--retry-budget", "0"],
        &["run", "--drive", "d", "L", "--duplicates", "maybe"],
        &["search", "L"],
        &["search", "L", "x", "--type", "spreadsheet"],
        &["export", "L"],
        &["export", "L", "--html", "a", "--csv", "b"],
        &["note", "L", "id"],
        &["show", "L"],
        &["list", "L", "--bogus"],
        &["frobnicate"],
    ] {
        assert!(p(bad).is_err(), "{bad:?}");
    }
    // A folder that is not a library is refused by the read commands.
    let dir = tmp("notlib");
    let d = execute(&ArchiveCmd::List {
        lib: dir.clone(),
        retry: false,
        json: false,
    });
    assert_eq!(d.code, 1);
    assert!(d.err.contains("not a disc library"), "{}", d.err);
    fs::remove_dir_all(dir).unwrap();
}

/// A disc for a drive built on its worker's thread.
#[derive(Clone)]
struct Spec {
    image: PathBuf,
    kind: MediaKind,
    bad: Option<std::ops::Range<i64>>,
    cpst: u8,
}

fn spec(image: &Path, kind: MediaKind) -> Spec {
    Spec {
        image: image.to_owned(),
        kind,
        bad: None,
        cpst: 0,
    }
}

impl Spec {
    fn medium(&self) -> Medium {
        let mut m = medium(&self.image, self.kind, self.bad.clone());
        if self.cpst != 0 {
            m.set_dvd_copyright(self.cpst, 0).unwrap();
        }
        m
    }
}

/// A feeder made on the worker's thread (the virtual drive is not `Send`).
fn feeder(path: &str, discs: Vec<Spec>) -> runner::DriveMaker<'static> {
    let path = PathBuf::from(path);
    Box::new(move || {
        let mut it = discs.iter().map(Spec::medium);
        let first = it.next().unwrap();
        let mut f = Feeder::new(first, it.collect());
        f.path = path;
        Box::new(f) as Box<dyn Drive>
    })
}

/// A drive that answers TEST UNIT READY and nothing else (a drive that
/// cannot read any disc): every disc is a failed load.
struct Broken {
    changed: std::rc::Rc<Cell<bool>>,
    ejects: std::sync::Arc<std::sync::atomic::AtomicU32>,
}

struct BrokenDevice(std::rc::Rc<Cell<bool>>);

impl drivesalvage_transport::mock::MmcDevice for BrokenDevice {
    fn execute(&mut self, cdb: &[u8], _buf: &mut [u8]) -> drivesalvage_transport::mock::MmcReply {
        use drivesalvage_transport::mock::MmcReply;
        match cdb[0] {
            0x00 if self.0.replace(false) => MmcReply::sense(6, 0x28, 0),
            0x00 => MmcReply::Good { transferred: 0 },
            _ => MmcReply::sense(3, 0x11, 0),
        }
    }
}

impl Drive for Broken {
    fn path(&self) -> &Path {
        Path::new("/dev/sr-broken")
    }

    fn open(&mut self) -> Result<(Box<dyn Transport>, Option<usize>), String> {
        let t = drivesalvage_transport::mock::MockTransport::new()
            .with_mmc(BrokenDevice(self.changed.clone()));
        Ok((Box::new(t), Some(65536)))
    }

    fn eject(&mut self) -> Result<String, String> {
        self.ejects
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.changed.set(true);
        Ok("broken drive".into())
    }
}

#[test]
fn several_drives_at_once() {
    use drivesalvage_archive::batch::{self, Outcome};
    let dir = tmp("multi");
    let lib = dir.join("LIB");
    let (holiday, _) = make_iso(&dir, "holiday_2004", 2, 3, 0);
    let (wedding, wedding_files) = make_iso(&dir, "wedding", 2, 5, 600_000);
    let (film, _) = make_iso(&dir, "film", 1, 7, 100_000);
    let (scratched, scratched_files) = make_iso(&dir, "scratched", 1, 9, 200_000);
    let video = &scratched_files
        .iter()
        .find(|f| f.0 == "video.mpg")
        .unwrap()
        .1;
    let bad = sectors_of(&scratched, &video[50_000..50_064]);
    let mut damaged = spec(&scratched, MediaKind::DvdRom);
    damaged.bad = Some(bad);
    let mut css = spec(&film, MediaKind::DvdRom);
    css.cpst = 1;
    let broken_ejects = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let be = broken_ejects.clone();
    let makers: Vec<runner::DriveMaker> = vec![
        feeder(
            "/dev/sr-a",
            vec![
                spec(&wedding, MediaKind::DvdRom),
                spec(&holiday, MediaKind::CdR),
                damaged,
            ],
        ),
        // The same disc as drive a's first, at the same moment.
        feeder("/dev/sr-b", vec![spec(&wedding, MediaKind::DvdRom), css]),
        Box::new(move || {
            Box::new(Broken {
                changed: std::rc::Rc::new(Cell::new(false)),
                ejects: be,
            }) as Box<dyn Drive>
        }),
    ];
    let mut a = args(&lib);
    a.drives = ["/dev/sr-a", "/dev/sr-b", "/dev/sr-broken"]
        .iter()
        .map(PathBuf::from)
        .collect();
    a.passes = 2;
    a.max_failures = Some(2);
    a.protection = ProtectionPolicy::Skip;
    a.name = Some("Box 1".into());
    let mut seen: Vec<(Option<usize>, String)> = Vec::new();
    let mut ended = None;
    let mut ev = |d: Option<usize>, e: BatchEvent| {
        let v = event_line(&a, d, &e);
        if let BatchEvent::BatchEnded { .. } = e {
            ended = Some(v.clone());
        }
        if !matches!(e, BatchEvent::Read { .. }) {
            seen.push((d, v["type"].as_str().unwrap().to_owned()));
        }
    };
    let mut log = |f: &Path, e: &str, v: serde_json::Value| folder_log(f, e, v);
    let mut hooks = BatchHooks {
        stop: &|| false,
        events: &mut ev,
        log: &mut log,
        namer: None,
        control: None,
        loader: None,
    };
    let s = run_drives(&a, makers, &mut hooks).unwrap();
    // Read once: the wedding DVD, the photo CD and the damaged DVD.
    let mut labels: Vec<&str> = s.archived.iter().map(|d| d.label.as_str()).collect();
    labels.sort();
    assert_eq!(labels, ["HOLIDAY_2004", "SCRATCHED", "WEDDING"], "{s:?}");
    assert_eq!(s.skipped.len(), 1, "{s:?}");
    let r = &s.skipped[0].reason;
    assert!(
        r.contains("being read in") || r.contains("already archived"),
        "{r}"
    );
    assert_eq!(s.refused.len(), 1, "{s:?}");
    assert!(s.refused[0].reason.contains("CSS/CPPM"), "{s:?}");
    assert_eq!(s.refused[0].label, "FILM");
    // The broken drive stopped after 2 failed loads; the others went on.
    assert_eq!(s.failed.len(), 2, "{s:?}");
    assert_eq!(broken_ejects.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert!(s.drives[2].attention.is_some(), "{:?}", s.drives);
    assert!(s.drives[0].attention.is_none() && s.drives[1].attention.is_none());
    assert_eq!(s.ended, "no new disc arrived");
    // Every drive line carries its drive; the batch lines none.
    for (d, t) in &seen {
        let batch_line = matches!(t.as_str(), "batch_started" | "batch_ended");
        assert_eq!(d.is_none(), batch_line, "{t}");
    }
    assert_eq!(seen.iter().filter(|x| x.1 == "drive_found").count(), 3);
    assert!(seen.contains(&(Some(2), "attention".into())));
    let e = ended.unwrap();
    assert_eq!(e["event_version"], 1);
    assert_eq!(e["batch"], s.batch.as_str());
    assert_eq!(e["counts"]["done"], 2, "{e}");
    assert_eq!(e["counts"]["done_with_errors"], 1, "{e}");
    assert_eq!(e["counts"]["refused"], 1, "{e}");
    assert_eq!(e["counts"]["duplicates"], 1, "{e}");
    assert_eq!(e["counts"]["failed"], 2, "{e}");
    assert_eq!(e["attention"][0]["drive"], "/dev/sr-broken", "{e}");
    assert!(e["drive"].is_null());
    // The batch report on disk.
    let l = Library::open(&lib, false).unwrap();
    let rep = batch::load(&l, &s.batch).unwrap();
    assert_eq!(rep.name.as_deref(), Some("Box 1"));
    assert!(rep.ended.is_some());
    assert_eq!(rep.drives.len(), 3);
    assert!(!rep.drives[0].vendor.is_empty(), "{:?}", rep.drives);
    assert_eq!(rep.drives[2].discs, 2);
    assert_eq!(rep.counts.total(), 7);
    let done: Vec<_> = rep
        .discs
        .iter()
        .filter(|d| d.outcome == Outcome::Done)
        .collect();
    assert!(done
        .iter()
        .all(|d| d.image_sha256.as_ref().is_some_and(|h| h.len() == 64)));
    assert!(rep.software.starts_with("drivesalvage "));
    assert!(batch::dir(&l).join(format!("{}.html", s.batch)).is_file());
    assert!(fs::read_to_string(l.batch_log())
        .unwrap()
        .contains(&s.batch));
    // The catalogue: three discs, no index row lost, the refused disc absent.
    let cat = Catalogue::load(&l).unwrap();
    assert_eq!(cat.entries.len(), 3);
    let index: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(l.index_path()).unwrap()).unwrap();
    assert_eq!(index["discs"].as_array().unwrap().len(), 3);
    let w = cat
        .entries
        .iter()
        .find(|e| e.record.label == "WEDDING")
        .unwrap();
    assert_eq!(
        w.record.protection.as_ref().unwrap().status,
        drivesalvage_archive::ProtectionStatus::NotProtected
    );
    let big = w
        .files
        .iter()
        .find(|f| f.path.ends_with("video.mpg"))
        .unwrap();
    let src = &wedding_files.iter().find(|f| f.0 == "video.mpg").unwrap().1;
    assert_eq!(
        big.sha256.as_deref(),
        Some(drivesalvage_archive::fsutil::sha256(src).as_str())
    );
    // `archive batches` and `batch show` over the result.
    let lib_s = lib.to_string_lossy().into_owned();
    let d = crate::api::run(&["archive".into(), "batches".into(), lib_s.clone()]);
    assert!(
        d.out.contains(&s.batch) && d.out.contains("1 batch(es)"),
        "{}",
        d.out
    );
    let d = crate::api::run(&[
        "archive".into(),
        "batch".into(),
        "show".into(),
        lib_s,
        s.batch.clone(),
    ]);
    assert!(
        d.out.contains("NEEDS ATTENTION") && d.out.contains("FILM"),
        "{}",
        d.out
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn disc_limit_and_copy_as_is() {
    let dir = tmp("limit");
    let lib = dir.join("LIB");
    let (a1, _) = make_iso(&dir, "one", 1, 1, 0);
    let (a2, _) = make_iso(&dir, "two", 1, 2, 0);
    let (b1, _) = make_iso(&dir, "three", 1, 3, 0);
    let (b2, _) = make_iso(&dir, "four", 1, 4, 0);
    let mut css = spec(&b1, MediaKind::DvdRom);
    css.cpst = 1;
    let makers: Vec<runner::DriveMaker> = vec![
        feeder(
            "/dev/sr-a",
            vec![spec(&a1, MediaKind::CdR), spec(&a2, MediaKind::CdR)],
        ),
        feeder("/dev/sr-b", vec![css, spec(&b2, MediaKind::DvdRom)]),
    ];
    let mut a = args(&lib);
    a.drives = vec!["/dev/sr-a".into(), "/dev/sr-b".into()];
    a.max_discs = Some(3);
    a.extract = false;
    let mut ev = |_: Option<usize>, _: BatchEvent| {};
    let mut log = |f: &Path, e: &str, v: serde_json::Value| folder_log(f, e, v);
    let mut hooks = BatchHooks {
        stop: &|| false,
        events: &mut ev,
        log: &mut log,
        namer: None,
        control: None,
        loader: None,
    };
    let s = run_drives(&a, makers, &mut hooks).unwrap();
    assert_eq!(s.archived.len(), 3, "{s:?}");
    assert_eq!(s.ended, "3 discs done");
    // Copied as is (the default): the record says protected.
    let l = Library::open(&lib, false).unwrap();
    let cat = Catalogue::load(&l).unwrap();
    if let Some(e) = cat.entries.iter().find(|e| e.record.label == "THREE") {
        let p = e.record.protection.as_ref().unwrap();
        assert_eq!(p.status, drivesalvage_archive::ProtectionStatus::Protected);
        assert_eq!(e.record.state, State::Complete);
    }
    let one = cat
        .entries
        .iter()
        .find(|e| e.record.label == "ONE")
        .unwrap();
    assert_eq!(
        one.record.protection.as_ref().unwrap().status,
        drivesalvage_archive::ProtectionStatus::NotProtected,
        "a CD"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn presets_from_the_command_line() {
    let dir = tmp("presets");
    let lib = dir.join("LIB");
    Library::open(&lib, true).unwrap();
    let l = lib.to_string_lossy().into_owned();
    let run = |w: &[&str]| {
        let mut v = vec!["archive".to_owned()];
        v.extend(w.iter().map(|s| s.to_string()));
        crate::api::run(&v)
    };
    let d = run(&[
        "preset",
        "save",
        &l,
        "Scratched",
        "CDs",
        "--passes",
        "7",
        "--protection",
        "skip",
        "--max-failures",
        "5",
        "--reverse-retries",
        "--description",
        "slow and careful",
    ]);
    assert_eq!(d.code, 0, "{}", d.err);
    let d = run(&["preset", "save", &l, "Scratched CDs", "--passes", "2"]);
    assert_ne!(d.code, 0, "exists without --force");
    assert!(run(&["preset", "save", &l, "Empty"])
        .err
        .contains("give the settings"));
    assert!(run(&["preset", "save", &l, "Bad", "--protection", "crack"]).code != 0);
    let d = run(&["preset", "list", &l]);
    assert!(
        d.out.contains("Scratched CDs") && d.out.contains("--passes 7"),
        "{}",
        d.out
    );
    let d = run(&["preset", "show", &l, "scratched cds", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&d.out).unwrap();
    assert_eq!(v["result"]["protection"], "skip");
    let p = |w: &[&str]| parse(&w.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    // The preset, with the command line on top.
    let Ok(Some(ArchiveCmd::Run(a, _))) = p(&[
        "run",
        "--drive",
        "/dev/sr7",
        "--drive",
        "/dev/sr8",
        "--library",
        &l,
        "--preset",
        "Scratched CDs",
        "--passes",
        "3",
        "--name",
        "Attic",
    ]) else {
        panic!()
    };
    assert_eq!(a.drives.len(), 2);
    assert_eq!((a.passes, a.max_failures), (3, Some(5)));
    assert_eq!(a.protection, ProtectionPolicy::Skip);
    assert_eq!(a.read_options, ["--reverse-retries"]);
    assert_eq!(a.preset.as_deref(), Some("Scratched CDs"));
    assert_eq!(a.name.as_deref(), Some("Attic"));
    assert!(p(&["run", "--drive", "/dev/sr7", &l, "--preset", "nope"]).is_err());
    assert!(p(&["run", "--drive", "/dev/sr7", "--drive", "/dev/sr7", &l]).is_err());
    assert!(p(&["run", "--drives", "some", &l]).is_err());
    assert!(p(&[
        "run",
        "--drives",
        "all",
        "--drive-vendor",
        "NO-SUCH-VENDOR",
        &l
    ])
    .is_err());
    // The preset round-trips through RunArgs.
    let mut b = RunArgs::new("/dev/sr0".into(), lib.clone());
    b.apply_preset(&a.to_preset("x")).unwrap();
    assert_eq!(b.to_preset("x"), a.to_preset("x"));
    let d = run(&["preset", "delete", &l, "Scratched CDs"]);
    assert_eq!(d.code, 0, "{}", d.err);
    assert!(run(&["preset", "list", &l]).out.contains("0 preset(s)"));
    fs::remove_dir_all(dir).unwrap();
}
