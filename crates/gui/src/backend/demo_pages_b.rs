// SPDX-License-Identifier: GPL-3.0-or-later
//! The wave-B pages' backend with made-up data (Disk rescue, Files, Images,
//! Salvage, Diagnose), for screenshots, the gallery and tests: no device is
//! opened and nothing is written. The paths are those of a made-up user.
//!
//! Provenance: original code and made-up data.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use drivesalvage_appcore::diagnose::{Next, View as Diagnosis};
use drivesalvage_appcore::diskfiles::{self, Copied, Pick, Scanned, State};
use drivesalvage_appcore::disks::{Bus, Disk, Level};
use drivesalvage_appcore::images::{Kind, Opened};
use drivesalvage_appcore::rescue::{self, CheckRow, Outcome, Preflight};
use drivesalvage_appcore::salvage::{self, Row, Salvaged};
use drivesalvage_appcore::sectormap as amap;
use drivesalvage_appcore::sources::{tree_of, DatasetRow, Detected, Item, PoolView, Source, Txg};
use drivesalvage_diag::db::Severity;
use drivesalvage_diag::engine::State as DiagState;

use super::demo::{demo_damage, demo_report, DemoBackend, DEMO_BLOCKS};
use super::pages_b::{JobEvent, PagesB};
use crate::images::{ImageDone, ImageJob};
use crate::map::{Cell, SectorMap};

/// The made-up user's rescue folder.
pub const DEMO_RESCUE: &str = "/home/user/Rescue";
/// The made-up user's images.
pub const DEMO_IMAGES: &str = "/home/user/Images";
/// Sectors of the made-up failing disk (512 bytes each: 2 GB).
pub const DEMO_SECTORS: u64 = 4_000_000;

fn disk(name: &str, model: &str, size: u64, bus: Bus, rot: bool, system: bool) -> Disk {
    Disk {
        name: name.into(),
        node: PathBuf::from(format!("/dev/{name}")),
        model: model.into(),
        vendor: "DSTEST".into(),
        serial: Some(format!("DS{}", name.to_uppercase())),
        size,
        logical_block: 512,
        rotational: rot,
        removable: bus == Bus::Usb,
        bus,
        mounts: if system { vec!["/".into()] } else { Vec::new() },
        system,
        transport: None,
    }
}

/// The made-up disks: a failing USB disk, a spare SSD and the system disk.
pub fn demo_disks() -> Vec<Disk> {
    vec![
        disk(
            "sdx",
            "Failing HDD",
            DEMO_SECTORS * 512,
            Bus::Usb,
            true,
            false,
        ),
        disk("sdy", "Spare SSD", 480_103_981_056, Bus::Sata, false, false),
        disk(
            "nvme9n1",
            "System NVMe",
            1_000_204_886_016,
            Bus::Nvme,
            false,
            true,
        ),
    ]
}

/// Made-up SMART of a demo disk.
pub fn demo_health(node: &Path) -> Result<(Level, String), String> {
    match node.to_str() {
        Some("/dev/sdx") => Ok((
            Level::Failing,
            "24 sectors pending reallocation\n3 reallocated sectors\nThe last self-test failed at 41 %".into(),
        )),
        Some("/dev/sdy") => Ok((Level::Good, "No reallocated or pending sectors".into())),
        Some("/dev/nvme9n1") => Ok((Level::Good, "No critical warnings; 2 % used".into())),
        _ => Err("SMART needs root (Permission denied)".into()),
    }
}

fn row(name: &str, outcome: &str, detail: &str) -> CheckRow {
    CheckRow {
        name: name.into(),
        outcome: outcome.into(),
        detail: detail.into(),
    }
}

/// The made-up safety checks: a destination on the source disk is refused.
pub fn demo_preflight(o: &rescue::Options) -> Preflight {
    let same = o.folder.starts_with("/media/failing");
    let system = o.source == Path::new("/dev/nvme9n1");
    Preflight {
        checks: vec![
            row(
                "source",
                "pass",
                &format!("{} is readable (opened read-only)", o.source.display()),
            ),
            if same {
                row("same-disk", "refuse", "The rescue folder is on the disk being rescued: writing there destroys what is being saved")
            } else {
                row("same-disk", "pass", "The rescue folder is on another disk")
            },
            if system {
                row(
                    "system-disk",
                    "warn",
                    "The running system uses this disk: it changes while it is read",
                )
            } else {
                row("system-disk", "pass", "Not used by the running system")
            },
            row("zfs-member", "pass", "Not a member of an imported ZFS pool"),
            row("free-space", "pass", "1.8 TB free for a 2.0 GB image"),
        ],
        refused: same,
        resume: o.folder.ends_with("resume"),
        source_size: Some(DEMO_SECTORS * 512),
        device_gate: false,
        notes: Vec::new(),
    }
}

/// The bad areas of the made-up disk (sectors).
fn bad_areas() -> Vec<std::ops::Range<u64>> {
    vec![
        1_200_000..1_200_480,
        1_830_000..1_836_000,
        2_600_100..2_600_164,
        3_410_000..3_412_400,
    ]
}

/// The made-up rescue's events up to `until` (0..1 of the copy; above 1
/// the retry passes): a map, its changes, progress and engine events.
pub fn demo_rescue_events(until: f64, emit: &mut dyn FnMut(JobEvent) -> bool) -> bool {
    if !emit(JobEvent::MapReset(SectorMap::new(0..DEMO_SECTORS, 512))) {
        return false;
    }
    emit(JobEvent::Step(
        "Copying the readable areas first (pass 1)".into(),
    ));
    let steps = 40u64;
    let chunk = DEMO_SECTORS / steps;
    let mut reported = Vec::new();
    for i in 0..steps {
        let f = (i + 1) as f64 / steps as f64;
        if f > until.min(1.0) + 1e-9 {
            break;
        }
        let r = i * chunk..(i + 1) * chunk;
        let mut d = vec![(r.clone(), Cell::Good)];
        for b in bad_areas() {
            if b.start < r.end && b.end > r.start {
                d.push((b.clone(), Cell::Pending));
                if !reported.contains(&b.start) {
                    reported.push(b.start);
                }
            }
        }
        let n = reported.len();
        if !emit(JobEvent::Map(d)) {
            return false;
        }
        if n > 0 && i % 10 == 0 {
            emit(JobEvent::Step(format!(
                "Read errors at sector {}: skipped ahead",
                reported[n - 1]
            )));
        }
        emit(JobEvent::Fraction(
            Some(f),
            format!(
                "copying (pass 1) · {} of 2.0 GB rescued · {} unreadable in {n} areas · 38.2 MB/s",
                crate::human::bytes((f * DEMO_SECTORS as f64 * 512.0) as u64),
                if n > 0 { "pending" } else { "0 B" },
            ),
        ));
    }
    if until > 1.0 {
        emit(JobEvent::Step(
            "Trimming and scraping the bad areas (pass 2)".into(),
        ));
        for b in bad_areas() {
            let mid = b.start + (b.end - b.start) / 3;
            emit(JobEvent::Map(vec![
                (b.start..mid, Cell::Recovered),
                (mid..b.end, Cell::Bad),
            ]));
        }
        emit(JobEvent::Fraction(
            Some(0.9987),
            "finished · 2.0 GB of 2.0 GB rescued · 2.9 MB unreadable in 4 areas".into(),
        ));
    }
    true
}

/// The made-up rescue's outcome.
pub fn demo_rescue_outcome(o: &rescue::Options, stopped: bool) -> Outcome {
    let bad: u64 = bad_areas()
        .iter()
        .map(|b| (b.end - b.start) * 2 / 3 * 512)
        .sum();
    let domain = DEMO_SECTORS * 512;
    Outcome {
        end: if stopped { "interrupted" } else { "finished" }.into(),
        verdict: if stopped {
            "Stopped: 1.1 GB of 2.0 GB rescued so far. Start again to resume.".into()
        } else {
            format!(
                "{} of {} rescued; {} unreadable in 4 areas",
                crate::human::bytes(domain - bad),
                crate::human::bytes(domain),
                crate::human::bytes(bad)
            )
        },
        rescued: if stopped { domain / 2 } else { domain - bad },
        domain,
        bad: if stopped { 0 } else { bad },
        notes: Vec::new(),
        image: o.image(),
        mapfile: o.mapfile(),
    }
}

fn item(p: &str, size: u64, state: State, deleted: bool) -> Item {
    let dir = size == 0 && state == State::Intact && !p.contains('.');
    Item {
        components: p
            .trim_start_matches('/')
            .split('/')
            .map(str::to_owned)
            .collect(),
        dir,
        size: (!dir).then_some(size),
        state,
        deleted,
        mtime: Some("2025-08-14T18:22:05Z".into()),
        detail: String::new(),
    }
}

/// The made-up files of a source.
/// A made-up photo (sky, sea and sand) as a PNG, 240 × 160.
pub fn demo_photo_png(seed: u32) -> Vec<u8> {
    let (w, h) = (240u32, 160u32);
    let mut px = Vec::with_capacity((w * h * 3) as usize);
    for y in 0..h {
        for x in 0..w {
            let t = y as f32 / h as f32;
            let wave = ((x as f32 / 9.0 + seed as f32).sin() * 3.0) as i32;
            let (r, g, b) = if (y as i32) < 78 + wave / 2 {
                (90.0 + 120.0 * t, 150.0 + 80.0 * t, 235.0 - 20.0 * t)
            } else if (y as i32) < 112 + wave {
                (30.0, 110.0 + 60.0 * t, 170.0)
            } else {
                (225.0 - 30.0 * t, 200.0 - 30.0 * t, 150.0 - 20.0 * t)
            };
            let sun = {
                let (dx, dy) = (x as f32 - 180.0, y as f32 - 34.0);
                dx * dx + dy * dy < 280.0
            };
            if sun {
                px.extend_from_slice(&[255, 236, 150]);
            } else {
                px.extend_from_slice(&[r as u8, g as u8, b as u8]);
            }
        }
    }
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let mut wr = enc.write_header().expect("png header");
        wr.write_image_data(&px).expect("png data");
    }
    out
}

pub fn demo_scan(src: &Source) -> Scanned {
    let (table, vols, summary, notes) = match src {
        Source::Zfs(t) => (
            "zfs",
            vec![(
                t.dataset.clone().unwrap_or_else(|| "tank".into()),
                format!("ZFS · txg {} · 6 files", demo_read_txg(t.txg)),
                vec![
                    item("/projects", 0, State::Intact, false),
                    item("/projects/thesis.odt", 1_204_224, State::Intact, false),
                    item("/projects/figures.tar", 88_416_256, State::Damaged, false),
                    item("/photos/2025/beach.jpg", 4_102_334, State::Intact, false),
                    item("/photos/2025/dinner.jpg", 3_877_012, State::Intact, false),
                    item("/notes.txt", 2_048, State::Intact, false),
                    item("/draft-old.txt", 6_144, State::Good, true),
                ],
            )],
            "6 files: 5 intact, 1 damaged",
            vec![format!("Pool tank read at txg {}", demo_read_txg(t.txg))],
        ),
        Source::Android { .. } => (
            "android",
            vec![
                (
                    "system_a".into(),
                    "EROFS · 1.2 GB · 3 files".into(),
                    vec![
                        item("/system/build.prop", 4_812, State::Intact, false),
                        item(
                            "/system/framework/framework.jar",
                            31_002_112,
                            State::Intact,
                            false,
                        ),
                        item(
                            "/system/app/Camera/Camera.apk",
                            12_400_640,
                            State::Intact,
                            false,
                        ),
                    ],
                ),
                (
                    "userdata".into(),
                    "F2FS · 52.1 GB · 3 files".into(),
                    vec![
                        item(
                            "/media/0/DCIM/Camera/IMG_0042.jpg",
                            3_211_264,
                            State::Intact,
                            false,
                        ),
                        item(
                            "/media/0/DCIM/Camera/VID_0007.mp4",
                            412_090_368,
                            State::Damaged,
                            false,
                        ),
                        item(
                            "/media/0/Download/ticket.pdf",
                            182_272,
                            State::Unknown,
                            false,
                        ),
                    ],
                ),
            ],
            "5 files intact, 1 damaged, 1 lost",
            vec![
                "No map: every byte counts as read".to_string(),
                "userdata: file-based encryption (FBE) on /data/user: listed, not decrypted"
                    .to_string(),
            ],
        ),
        Source::Image { .. } => (
            "gpt",
            vec![
                (
                    "Partition 1 “EFI”".into(),
                    "FAT32 · 512 MB · 2 files".into(),
                    vec![
                        item("/EFI/BOOT/BOOTX64.EFI", 1_335_296, State::Intact, false),
                        item("/EFI/BOOT/grub.cfg", 1_024, State::Intact, false),
                    ],
                ),
                (
                    "Partition 2 “Photos”".into(),
                    "ext4 · 1.4 GB · 9 files".into(),
                    vec![
                        item("/DCIM", 0, State::Intact, false),
                        item(
                            "/DCIM/2024-summer/IMG_1001.JPG",
                            4_212_002,
                            State::Intact,
                            false,
                        ),
                        item(
                            "/DCIM/2024-summer/IMG_1002.JPG",
                            4_007_118,
                            State::Damaged,
                            false,
                        ),
                        item(
                            "/DCIM/2024-summer/IMG_1003.JPG",
                            3_980_400,
                            State::Intact,
                            false,
                        ),
                        item(
                            "/DCIM/2024-summer/MOV_1004.MP4",
                            288_100_352,
                            State::Damaged,
                            false,
                        ),
                        item(
                            "/DCIM/2025-winter/IMG_2001.JPG",
                            3_870_112,
                            State::Intact,
                            false,
                        ),
                        item(
                            "/DCIM/2025-winter/IMG_2002.JPG",
                            4_120_576,
                            State::Unknown,
                            false,
                        ),
                        item("/Documents/taxes-2024.pdf", 812_544, State::Intact, false),
                        item("/Documents/letter.odt", 40_960, State::Intact, false),
                        item("/Documents/old-cv.odt", 38_912, State::Good, true),
                        item("/Documents/scan.pdf", 2_211_840, State::Partial, true),
                        item("/lost+found", 0, State::Intact, false),
                    ],
                ),
            ],
            "11 files: 7 intact, 2 damaged, 1 lost; 2 deleted, recoverable",
            vec![
                "Map Failing_HDD_DSSDX.map: 2.0 GB of 2.0 GB were read".to_string(),
                "Partition table: GPT".to_string(),
            ],
        ),
    };
    Scanned {
        image: src.path().to_owned(),
        map: match src {
            Source::Image { map, .. } => map.clone(),
            _ => None,
        },
        table: table.into(),
        volumes: Vec::new(),
        tree: tree_of(vols),
        summary: summary.into(),
        notes,
        empty: false,
        searched: false,
    }
}

/// The txg the made-up pool is read at: the one asked for, else the
/// newest whose MOS reads (48212: the newest, 48213, does not).
pub fn demo_read_txg(txg: Option<u64>) -> u64 {
    txg.unwrap_or(48_212)
}

/// The made-up ZFS pool.
pub fn demo_pool(txg: Option<u64>) -> PoolView {
    PoolView {
        name: "tank".into(),
        txgs: vec![
            Txg {
                txg: 48_213,
                time: "2025-11-02 21:14 UTC".into(),
                valid: false,
            },
            Txg {
                txg: 48_212,
                time: "2025-11-02 21:13 UTC".into(),
                valid: true,
            },
            Txg {
                txg: 48_190,
                time: "2025-11-02 20:55 UTC".into(),
                valid: true,
            },
        ],
        active: Some(demo_read_txg(txg)),
        datasets: vec![
            DatasetRow {
                name: "tank".into(),
                kind: "filesystem".into(),
                referenced: 98_304,
                created: "2024-01-05 10:00 UTC".into(),
                encrypted: false,
            },
            DatasetRow {
                name: "tank/home".into(),
                kind: "filesystem".into(),
                referenced: 101_334_016,
                created: "2024-01-05 10:01 UTC".into(),
                encrypted: false,
            },
            DatasetRow {
                name: "tank/home@monday".into(),
                kind: "snapshot".into(),
                referenced: 99_012_608,
                created: "2025-10-27 06:00 UTC".into(),
                encrypted: false,
            },
            DatasetRow {
                name: "tank/vault".into(),
                kind: "filesystem".into(),
                referenced: 8_388_608,
                created: "2024-03-01 12:00 UTC".into(),
                encrypted: true,
            },
            DatasetRow {
                name: "tank/vm-disk".into(),
                kind: "volume".into(),
                referenced: 8_589_934_592,
                created: "2024-06-11 09:30 UTC".into(),
                encrypted: false,
            },
        ],
        notes: if txg.is_none() {
            vec![format!(
                "The newest uberblock (txg 48213) does not lead to a readable MOS: read at {}",
                demo_read_txg(None)
            )]
        } else {
            Vec::new()
        },
    }
}

/// A made-up disc image with damaged files and a map.
pub fn demo_opened(p: &Path) -> Opened {
    let mut m = amap::SectorMap::new(0..DEMO_BLOCKS, 2048, "sector");
    m.set(0..DEMO_BLOCKS, amap::Cell::Good);
    for r in demo_damage() {
        m.set(r, amap::Cell::Bad);
    }
    Opened {
        path: p.to_owned(),
        kind: Kind::Iso,
        layout: "ISO 9660 + Joliet + UDF 1.02, one session\nVolume HOLIDAY_2024, 4.4 GB (2,138,880 sectors of 2048 bytes)\nMap: 2,138,416 sectors read, 464 unreadable in 7 areas".into(),
        map: Some(p.with_extension("iso.map")),
        files: Some(demo_report(true)),
        files_note: None,
        sector_map: Some(m),
        session_start: None,
    }
}

fn wait(delay: Duration, stop: &AtomicBool) -> bool {
    if !delay.is_zero() {
        std::thread::sleep(delay);
    }
    !stop.load(Ordering::Relaxed)
}

/// The made-up salvage result.
pub fn demo_salvaged(out: &Path, cancelled: bool) -> Salvaged {
    let r =
        |p: &str, damaged: bool, summary: &str, pct: Option<f64>, preview: bool, partial: bool| {
            Row {
                path: p.into(),
                damaged,
                summary: summary.into(),
                percent: pct,
                preview: preview.then(|| out.join(format!("previews{p}.png"))),
                partial: partial.then(|| out.join(format!("partial{p}"))),
                error: None,
            }
        };
    let rows = vec![
        r(
            "/DCIM/IMG_0412.JPG",
            true,
            "JPEG: the top 38 % decodes",
            Some(38.0),
            true,
            true,
        ),
        r(
            "/DCIM/IMG_0415.JPG",
            true,
            "JPEG: the top 71 % decodes",
            Some(71.0),
            true,
            true,
        ),
        r(
            "/VIDEO/MOV_0007.MP4",
            true,
            "MP4: 2 of 5 minutes play",
            Some(40.0),
            false,
            true,
        ),
        r(
            "/DOCS/report.pdf",
            true,
            "PDF: pages 1-12 of 18 open",
            Some(66.0),
            false,
            true,
        ),
        Row {
            error: Some("the file's start is unreadable: nothing usable".into()),
            ..r("/DOCS/notes.odt", true, "ODT", None, false, false)
        },
    ];
    Salvaged {
        ok: false,
        cancelled,
        verdict: if cancelled {
            "Stopped after 3 files; what was saved so far is in the folder".into()
        } else {
            "5 damaged files: 4 shortened usable copies and 2 previews saved · 1 problem".into()
        },
        out: out.to_owned(),
        rows,
        photorec: "PhotoRec carved 214 files from the whole image into recup_dir.1 … recup_dir.3"
            .into(),
        carved: Some(out.join("photorec")),
        errors: Vec::new(),
    }
}

/// A made-up diagnosis of a demo device.
pub fn demo_diagnosis(device: &Path) -> Result<Diagnosis, String> {
    let optical = device.to_string_lossy().contains("/sr");
    if device == Path::new("/dev/sr2") {
        return Err("The drive did not answer INQUIRY (timeout after 30 s)".into());
    }
    let failing = device == Path::new("/dev/sdz") || device == Path::new("/dev/sdx");
    Ok(Diagnosis {
        source: device.display().to_string(),
        optical,
        state: if failing {
            DiagState::Failing
        } else {
            DiagState::NoProblemFound
        },
        headline: if failing {
            "Failing: copy what you can now".into()
        } else {
            "No problem found".into()
        },
        summary: if failing {
            "24 sectors wait for reallocation and the last self-test failed: every hour of use can lose more. Image the disk first, then work on the copy.".into()
        } else {
            "The drive answers normally and reports no error counters.".into()
        },
        findings: if failing {
            vec![
                (
                    Severity::Critical,
                    "Pending sectors".into(),
                    "24 sectors could not be read and wait for reallocation (attribute 197)".into(),
                ),
                (
                    Severity::Critical,
                    "Self-test failed".into(),
                    "The last extended self-test stopped at 41 % with a read failure".into(),
                ),
                (
                    Severity::Warning,
                    "Reallocated sectors".into(),
                    "3 sectors were replaced by spares (attribute 5)".into(),
                ),
                (
                    Severity::Info,
                    "Power-on time".into(),
                    "21,408 hours".into(),
                ),
            ]
        } else {
            vec![(
                Severity::Info,
                "Identity".into(),
                "Answers INQUIRY and GET CONFIGURATION normally".into(),
            )]
        },
        recoverable: if failing {
            vec!["Almost everything: the bad areas cover about 3 MB of 2 GB".into()]
        } else {
            Vec::new()
        },
        steps: if failing {
            vec![
                "Image the disk to another disk, easy areas first\n    drivesalvage image /dev/sdx rescue.img rescue.map --allow-device-source".into(),
                "Browse and copy the files from the image, not from the disk\n    drivesalvage disk files rescue.img --map rescue.map".into(),
            ]
        } else {
            vec!["Nothing to do".into()]
        },
        do_not: if failing {
            vec![
                "Do not run fsck or chkdsk on the failing disk: repairs write to it".into(),
                "Do not run long self-tests again: they wear the weak heads".into(),
            ]
        } else {
            Vec::new()
        },
        firmware: vec![
            "Revision CC43 · no known problem for this revision in the drive database".into(),
        ],
        next: if failing {
            Some(Next {
                page: "rescue",
                device: Some(device.to_owned()),
                label: "Rescue This Disk…".into(),
            })
        } else if optical {
            Some(Next {
                page: "backup",
                device: Some(device.to_owned()),
                label: "Back Up the Disc…".into(),
            })
        } else {
            None
        },
        seed_data: true,
    })
}

impl PagesB for DemoBackend {
    fn rescue_disks(&self) -> Vec<Disk> {
        demo_disks()
    }

    fn disk_health(&self, node: &Path) -> Result<(Level, String), String> {
        std::thread::sleep(self.delay);
        demo_health(node)
    }

    fn rescue_map_in(&self, folder: &Path) -> Result<String, String> {
        if folder.starts_with(DEMO_RESCUE) {
            Ok("Failing_HDD_DSSDX".into())
        } else {
            Err("No rescue map (.map) in that folder".into())
        }
    }

    fn rescue_preflight(&self, o: &rescue::Options) -> Result<Preflight, String> {
        Ok(demo_preflight(o))
    }

    fn rescue_run(
        &self,
        o: &rescue::Options,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<Outcome, String> {
        let delay = self.delay;
        let done = demo_rescue_events(2.0, &mut |e| {
            ev(e);
            wait(delay, stop)
        });
        Ok(demo_rescue_outcome(
            o,
            !done || stop.load(Ordering::Relaxed),
        ))
    }

    fn files_detect(&self, p: &Path) -> (Detected, Option<PathBuf>) {
        let s = p.to_string_lossy();
        if s.ends_with(".dsvol") {
            (Detected::Volume, None)
        } else if s.ends_with(".qcow2") || s.ends_with(".E01") || s.ends_with(".vmdk") {
            (
                Detected::Container(
                    p.extension()
                        .map(|e| e.to_string_lossy().to_lowercase())
                        .unwrap_or_default(),
                ),
                None,
            )
        } else if s.contains("zfs") {
            (
                Detected::ZfsMember("pool tank, mirror-0, txg 48213, 4 of 4 labels".into()),
                None,
            )
        } else if s.contains("super") || s.ends_with(".simg") {
            (Detected::Android("dynamic partitions (super)".into()), None)
        } else {
            (Detected::Raw, Some(p.with_extension("map")))
        }
    }

    fn files_pool(&self, members: &[PathBuf], txg: Option<u64>) -> Result<PoolView, String> {
        std::thread::sleep(self.delay);
        if members.is_empty() {
            return Err("Choose the member images of the pool".into());
        }
        Ok(demo_pool(txg))
    }

    fn files_scan(
        &self,
        src: &Source,
        _search: bool,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<Scanned, String> {
        for i in 0..4 {
            ev(JobEvent::Fraction(
                Some(i as f64 / 4.0),
                format!("Reading volume {} of 2…", i / 2 + 1),
            ));
            if !wait(self.delay, stop) {
                return Err("cancelled".into());
            }
        }
        Ok(demo_scan(src))
    }

    fn files_copy(
        &self,
        _src: &Source,
        scanned: &Scanned,
        picks: &[Pick],
        deleted: bool,
        out: &Path,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<Copied, String> {
        let t = &scanned.tree;
        let chosen: Vec<&diskfiles::Node> = t
            .nodes
            .iter()
            .filter(|n| !n.dir && (deleted || !n.deleted))
            .filter(|n| {
                drivesalvage_appcore::sources::chosen(picks, n.volume, &n.path, n.deleted, deleted)
            })
            .collect();
        let total = chosen.len();
        let mut r = Copied {
            out: out.to_owned(),
            ..Copied::default()
        };
        for (i, n) in chosen.iter().enumerate() {
            ev(JobEvent::Fraction(
                Some(i as f64 / total.max(1) as f64),
                format!("{} of {total}: {}", i + 1, n.path),
            ));
            if !wait(self.delay, stop) {
                r.cancelled = true;
                break;
            }
            match n.state {
                State::Poor => r.skipped += 1,
                State::Unknown => r.errors.push(format!(
                    "{}: the file system no longer records where its data is",
                    n.path
                )),
                s => {
                    r.files += 1;
                    r.damaged += u64::from(matches!(s, State::Damaged | State::Partial));
                    r.deleted += u64::from(n.deleted);
                }
            }
        }
        r.verdict = diskfiles::copied_verdict(&r);
        Ok(r)
    }

    /// The demo writes nothing: it names the image it would have written.
    fn files_copy_volume(
        &self,
        t: &drivesalvage_appcore::sources::ZfsTarget,
        out: &Path,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<drivesalvage_appcore::sources::VolumeCopied, String> {
        let name = t.dataset.clone().unwrap_or_default();
        for i in 0..4 {
            ev(JobEvent::Fraction(
                Some(i as f64 / 4.0),
                format!("Copying volume {name}…"),
            ));
            if !wait(self.delay, stop) {
                return Err("cancelled".into());
            }
        }
        let image = out.join(format!("{}.img", name.replace(['/', '@'], "_")));
        Ok(drivesalvage_appcore::sources::VolumeCopied {
            verdict: format!("Volume {name} copied: {} (8.0 GB)", image.display()),
            image: Some(image),
            bytes: 8_589_934_592,
            damaged: false,
        })
    }

    fn files_preview(
        &self,
        src: &Source,
        scanned: &Scanned,
        node: usize,
    ) -> Result<Vec<u8>, String> {
        std::thread::sleep(self.delay);
        if !matches!(src, Source::Image { .. }) {
            return Err("Previews show photos of disk images only".into());
        }
        let n = scanned.tree.nodes.get(node).ok_or("No such file")?;
        if !n.is_photo() || !matches!(n.state, State::Intact | State::Good) {
            return Err(format!("{} has no preview: only intact photos do", n.name));
        }
        Ok(demo_photo_png(n.name.len() as u32))
    }

    fn image_open(&self, p: &Path) -> Result<Opened, String> {
        std::thread::sleep(self.delay);
        if p.to_string_lossy().contains("missing") {
            return Err(format!("{}: No such file or directory", p.display()));
        }
        Ok(demo_opened(p))
    }

    fn image_job(
        &self,
        job: &ImageJob,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<ImageDone, String> {
        for i in 0..5 {
            ev(JobEvent::Fraction(
                Some(i as f64 / 5.0),
                format!("{}…", job.title()),
            ));
            if !wait(self.delay, stop) {
                return Err("Stopped".into());
            }
        }
        Ok(demo_image_done(job))
    }

    fn photorec(&self) -> bool {
        true
    }

    fn salvage_run(
        &self,
        o: &salvage::Options,
        stop: &AtomicBool,
        ev: &mut dyn FnMut(JobEvent),
    ) -> Result<Salvaged, String> {
        for i in 0..5 {
            ev(JobEvent::Fraction(
                Some(i as f64 / 5.0),
                format!("{} of 5: /DCIM/IMG_04{}.JPG", i + 1, 12 + i),
            ));
            if !wait(self.delay, stop) {
                return Ok(demo_salvaged(&o.out, true));
            }
        }
        Ok(demo_salvaged(&o.out, false))
    }

    fn diagnose(&self, device: &Path) -> Result<Diagnosis, String> {
        std::thread::sleep(self.delay);
        demo_diagnosis(device)
    }

    fn diagnose_files(&self, paths: &[PathBuf]) -> Result<Diagnosis, String> {
        let mut v = demo_diagnosis(Path::new("/dev/sdz"))?;
        v.source = paths
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        v.next = None;
        Ok(v)
    }
}

/// How a made-up image job ends.
pub fn demo_image_done(job: &ImageJob) -> ImageDone {
    match job {
        ImageJob::Extract { out, include_damaged, .. } => ImageDone {
            ok: !include_damaged,
            verdict: if *include_damaged {
                "Extracted 214 files (4.1 GB); 3 damaged files saved with zero-filled holes (each with a .damage.json)".into()
            } else {
                "Extracted 211 files (4.0 GB)".into()
            },
            text: String::new(),
            extracted: Some(out.clone()),
            output: None,
        },
        ImageJob::Convert { output, .. } => ImageDone {
            ok: true,
            verdict: format!("Converted to {}", output.display()),
            text: "Wrote 2,138,880 sectors; the map was carried over (464 unreadable sectors stay marked)".into(),
            extracted: None,
            output: Some(output.clone()),
        },
        ImageJob::Verify(_) => ImageDone {
            ok: false,
            verdict: "464 sectors are unreadable in the map; every other sector's EDC is correct".into(),
            text: "Sectors checked: 2,138,416\nEDC/ECC errors: 0\nUnreadable (map): 464 in 7 areas".into(),
            ..ImageDone::default()
        },
        ImageJob::Hashes(_) => ImageDone {
            ok: true,
            verdict: "Hashes of the whole image".into(),
            text: "CRC32  5e1f20aa\nMD5    6f1ed002ab5595859014ebf0951522d9\nSHA-1  a9993e364706816aba3e25717850c26c9cd0d89d\nSHA-256 e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
            ..ImageDone::default()
        },
        ImageJob::Dat { .. } => ImageDone {
            ok: false,
            verdict: "No match in the DAT: the image differs from every known dump".into(),
            text: "Closest entry: Holiday Disc (Europe) — size matches, SHA-1 differs".into(),
            ..ImageDone::default()
        },
        ImageJob::Redumper { out, .. } => ImageDone {
            ok: true,
            verdict: format!("Imported into {}", out.display()),
            text: String::new(),
            extracted: None,
            output: Some(out.clone()),
        },
    }
}

/// The demo salvage's default results folder.
pub fn demo_salvage_out() -> PathBuf {
    PathBuf::from(DEMO_IMAGES).join("holiday-salvage")
}

/// Where the demo images are.
pub fn demo_image() -> PathBuf {
    PathBuf::from(DEMO_IMAGES).join("holiday.iso")
}
