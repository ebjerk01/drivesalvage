// SPDX-License-Identifier: GPL-3.0-or-later
//! The pages' backend with made-up data, for screenshots, the gallery and
//! tests: no device is opened and nothing is written. The paths are those
//! of a made-up user.
//!
//! Provenance: original code and made-up data.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use drivesalvage_appcore::devices::Hop;
use drivesalvage_appcore::disks::Level;
use drivesalvage_appcore::worklog::{End, JobEntry, LogLine};

use std::sync::atomic::AtomicBool;

use drivesalvage::archive::BatchEvent;
use drivesalvage_appcore::audio::{Disc, RipOptions, Ripped};
use drivesalvage_appcore::audio_names::Found;
use drivesalvage_appcore::library::{BatchOptions, ReportView};
use drivesalvage_appcore::library_check::Choice;
use drivesalvage_appcore::service_client::Status;
use drivesalvage_appcore::Update;

use super::demo_library::{demo_batch, demo_check, demo_library, demo_report};

use super::demo::DemoBackend;
use super::demo_audio::{demo_audio_disc, demo_rip, DEMO_EMPTY_DRIVE};
use super::pages::Pages;
use crate::drives::{Details, Device, Kind};

/// The made-up user's job folders.
pub const DEMO_JOBS: &str = "/home/user/.local/state/drivesalvage/jobs";

fn job(kind: &str, label: &str, day: u32, time: &str, mins: u32, end: End) -> JobEntry {
    let started = format!("2026-12-{day:02}T{time}:00+01:00");
    let (h, m) = time.split_once(':').unwrap_or(("10", "00"));
    let total = h.parse::<u32>().unwrap_or(10) * 60 + m.parse::<u32>().unwrap_or(0) + mins;
    let ended = (end != End::Open).then(|| {
        format!(
            "2026-12-{day:02}T{:02}:{:02}:41+01:00",
            (total / 60) % 24,
            total % 60
        )
    });
    let folder = match kind {
        "disc-backup" => PathBuf::from(format!(
            "/home/user/Backups/{label}-202612{day:02}-{}00",
            time.replace(':', "")
        )),
        _ => PathBuf::from(format!(
            "{DEMO_JOBS}/{kind}-202612{day:02}-{}00",
            time.replace(':', "")
        )),
    };
    JobEntry {
        started,
        ended,
        kind: kind.into(),
        label: label.into(),
        folder,
        end,
    }
}

/// The made-up job index, newest first.
pub fn demo_jobs() -> Vec<JobEntry> {
    vec![
        job("audio-rip", "Demo Album", 23, "10:42", 0, End::Open),
        job(
            "disc-backup",
            "HOLIDAY_2024",
            22,
            "10:15",
            6,
            End::Damaged("3 files damaged (412 kB missing); 2 318 unreadable sectors".into()),
        ),
        job(
            "library-check",
            "Family archive",
            21,
            "22:00",
            48,
            End::Ok("Library check: 1 changed, 0 missing, 0 unreadable".into()),
        ),
        job(
            "disk-rescue",
            "DEMO HDD 1TB",
            21,
            "14:03",
            95,
            End::Failed("The disk stopped answering (the USB bridge reset 4 times)".into()),
        ),
        job(
            "disc-backup",
            "WEDDING_2019",
            20,
            "19:30",
            2,
            End::Cancelled("Cancelled".into()),
        ),
        job(
            "audio-rip",
            "Live at the Hall",
            19,
            "09:12",
            11,
            End::Ok("All 12 tracks ripped; every sector confirmed".into()),
        ),
        job(
            "disc-backup",
            "PHOTOS_2008",
            18,
            "16:47",
            9,
            End::Ok("All 1 204 files intact".into()),
        ),
        job(
            "image-verify",
            "PHOTOS_2008.iso",
            18,
            "17:01",
            1,
            End::Ok("The image matches its checksum".into()),
        ),
        job(
            "burn",
            "MIXTAPE",
            17,
            "20:20",
            7,
            End::Ok("Burned and verified".into()),
        ),
        job(
            "create-image",
            "Scans",
            16,
            "11:00",
            3,
            End::Ok("Image written".into()),
        ),
    ]
}

fn line(time: &str, event: &str, text: &str, problem: bool) -> LogLine {
    LogLine {
        time: format!("2026-12-22T{time}.000+01:00"),
        event: event.into(),
        text: text.into(),
        problem,
    }
}

/// A made-up work log of the damaged DVD's backup.
pub fn demo_worklog() -> Vec<LogLine> {
    let mut v = vec![
        line(
            "10:15:02",
            "job-start",
            "Disc backup of HOLIDAY_2024 on /dev/sr1 (DSTEST Virtual BD-RE), 3 passes",
            false,
        ),
        line(
            "10:15:02",
            "step-start",
            "Read disc: drivesalvage optical read /dev/sr1 --passes 3 --map disc.dsr",
            false,
        ),
        line(
            "10:15:03",
            "drive",
            "DVD-R, 2 138 880 sectors, finalized, 1 session",
            false,
        ),
    ];
    for (i, lba) in [310_000, 310_016, 333_000, 333_032, 1_004_200, 1_520_000]
        .iter()
        .enumerate()
    {
        v.push(line(
            &format!("10:{:02}:{:02}", 16 + i, 10 + i * 7),
            "read-failed",
            &format!("pass 1: LBA {lba} unreadable (sense 3/11/05, unrecovered read error)"),
            true,
        ));
    }
    v.extend([
        line(
            "10:19:40",
            "step-end",
            "Read disc: pass 1 done, 2 318 sectors failed",
            false,
        ),
        line(
            "10:19:40",
            "step-start",
            "Retry pass 2 of 3 (reverse)",
            false,
        ),
        line("10:20:58", "note", "412 sectors read on retry", false),
        line("10:21:30", "step-start", "Retry pass 3 of 3 (slow)", false),
        line(
            "10:21:35",
            "read-failed",
            "pass 3: 1 906 sectors still unreadable",
            true,
        ),
        line(
            "10:21:36",
            "step-start",
            "Export image: HOLIDAY_2024.iso + HOLIDAY_2024.map",
            false,
        ),
        line(
            "10:21:37",
            "step-start",
            "File report: drivesalvage disc files HOLIDAY_2024.iso --map HOLIDAY_2024.map",
            false,
        ),
        line(
            "10:21:38",
            "warning",
            "3 files damaged: DCIM/IMG_0412.JPG, DCIM/IMG_0413.JPG, VIDEO/CLIP_07.MP4",
            true,
        ),
        line(
            "10:21:39",
            "step-start",
            "Extract intact files into files/",
            false,
        ),
        line(
            "10:21:41",
            "job-end",
            "3 files damaged (412 kB missing); 2 318 unreadable sectors",
            false,
        ),
    ]);
    v
}

/// The made-up devices: the two demo optical drives, an SSD and a
/// failing HDD behind a USB bridge.
pub fn demo_devices() -> Vec<Device> {
    let optical = |n: &str, m: &str| Device {
        kind: Kind::Optical,
        node: n.into(),
        vendor: "DSTEST".into(),
        model: m.into(),
        bus: String::new(),
        size: None,
        rotational: false,
        removable: true,
        system: false,
    };
    vec![
        optical("/dev/sr1", "Virtual BD-RE"),
        optical("/dev/sr2", "Virtual DVD-RW"),
        Device {
            kind: Kind::Disk,
            node: "/dev/nvme0n1".into(),
            vendor: String::new(),
            model: "DEMO NVMe SSD 1TB".into(),
            bus: "NVMe".into(),
            size: Some(1_000_204_886_016),
            rotational: false,
            removable: false,
            system: true,
        },
        Device {
            kind: Kind::Disk,
            node: "/dev/sdx".into(),
            vendor: "DEMO".into(),
            model: "HDD 1TB".into(),
            bus: "USB".into(),
            size: Some(1_000_204_886_016),
            rotational: true,
            removable: false,
            system: false,
        },
    ]
}

fn hop(kind: &'static str, name: &str, detail: &str) -> Hop {
    Hop {
        kind,
        name: name.into(),
        detail: detail.into(),
    }
}

/// Made-up details of a demo device.
pub fn demo_details(d: &Device) -> Result<Details, String> {
    let id = |v: &[(&str, &str)]| {
        v.iter()
            .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
            .collect::<Vec<_>>()
    };
    match (d.kind, d.node.to_str().unwrap_or_default()) {
        (Kind::Optical, "/dev/sr1") => Ok(Details {
            identity: id(&[
                ("Vendor", "DSTEST"),
                ("Model", "Virtual BD-RE"),
                ("Firmware", "1.00"),
                ("Firmware date", "2026-11-30 12:00:00"),
                ("Interface", "USB"),
                ("Medium", "DVD-R"),
            ]),
            capabilities: vec![
                ("C2 error pointers".into(), "yes".into(), true),
                ("Raw CD read (READ CD)".into(), "yes".into(), true),
                ("CD-TEXT".into(), "yes".into(), true),
                ("Accurate audio stream".into(), "yes".into(), true),
                ("ISRC / catalogue number".into(), "yes / yes".into(), true),
                ("Buffer".into(), "4096 KiB".into(), true),
                ("Loading".into(), "tray".into(), true),
            ],
            profiles: ["CD-ROM", "CD-R", "CD-RW", "DVD-ROM", "DVD-R", "DVD+R", "DVD+RW", "DVD-RAM", "BD-ROM", "BD-R", "BD-RE"]
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            writes: vec!["CD-R".into(), "CD-RW".into(), "DVD-R".into()],
            db: vec![
                ("Entry".into(), "DSTEST Virtual BD-RE (made-up demo entry)".into()),
                ("Read offset".into(), "+6 samples".into()),
                ("Write offset".into(), "+0 samples".into()),
                ("Quirks".into(), "none known".into()),
                ("Confidence".into(), "medium, seed data (1 source)".into()),
            ],
            db_note: String::new(),
            health: None,
            transport: vec![
                hop("PCI", "USB controller", "0000:00:14.0 · 8086:a36d"),
                hop("USB", "Demo USB to SATA bridge", "152d:2338 · port 2-1 · 480 Mbit/s"),
                hop("SCSI host", "host6", "driver usb-storage"),
                hop("Device", "SCSI 6:0:0:0", "DSTEST Virtual BD-RE 1.00"),
            ],
            firmware: "Firmware 1.00 (2026-11-30).\nUpdates: the maker's tool only; drivesalvage never writes firmware.".into(),
            errors: Vec::new(),
        }),
        (Kind::Optical, _) => Err("The drive did not answer INQUIRY (timeout after 30 s). Check the cable or USB bridge, then press Check again.".into()),
        (Kind::Disk, "/dev/sdx") => Ok(Details {
            identity: id(&[
                ("Vendor", "DEMO"),
                ("Model", "HDD 1TB"),
                ("Firmware", "DM01"),
                ("Bus", "USB"),
                ("Size", "1.00 TB"),
                ("Kind", "HDD"),
            ]),
            health: Some((
                Level::Failing,
                "24 sectors waiting to be reallocated\n312 reallocated sectors\n16 offline uncorrectable sectors\nThe last extended self-test ended with a read failure at LBA 123456".into(),
            )),
            db_note: "The drive database lists optical drives; disks are judged by their SMART data.".into(),
            transport: vec![
                hop("PCI", "USB controller", "0000:00:14.0 · 8086:a36d"),
                hop("USB", "Demo USB 3.0 dock", "174c:55aa · port 4-2 · 5000 Mbit/s"),
                hop("SCSI host", "host8", "driver uas"),
                hop("Device", "SCSI 8:0:0:0", "DEMO HDD 1TB DM01"),
            ],
            firmware: "Firmware DM01. No update is known to fix pending sectors: copy the data first (Disk rescue).".into(),
            ..Details::default()
        }),
        (Kind::Disk, _) => Ok(Details {
            identity: id(&[
                ("Model", "DEMO NVMe SSD 1TB"),
                ("Firmware", "DN01"),
                ("Bus", "NVMe"),
                ("Size", "1.00 TB"),
                ("Kind", "NVMe, the running system"),
            ]),
            health: Some((Level::Good, "No warnings; 0 media errors; 3% of rated endurance used".into())),
            db_note: "The drive database lists optical drives; disks are judged by their SMART data.".into(),
            transport: vec![
                hop("PCI", "NVMe controller", "0000:01:00.0 · 144d:a80a"),
                hop("NVMe", "nvme0", "DEMO NVMe SSD 1TB · pcie · DN01"),
            ],
            firmware: "Firmware DN01.".into(),
            ..Details::default()
        }),
    }
}

impl Pages for DemoBackend {
    fn devices(&self) -> Vec<Device> {
        demo_devices()
    }

    fn device_details(&self, d: &Device) -> Result<Details, String> {
        if !self.delay.is_zero() {
            std::thread::sleep(self.delay * 10);
        }
        demo_details(d)
    }

    fn job_index(&self) -> Result<Vec<JobEntry>, String> {
        Ok(demo_jobs())
    }

    fn job_log(&self, folder: &Path) -> Result<Vec<LogLine>, String> {
        let name = folder
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name.starts_with("disk-rescue") {
            return Ok(vec![
                line("14:03:00", "job-start", "Disk rescue of DEMO HDD 1TB (/dev/sdX) into rescue.img", false),
                line("14:03:01", "step-start", "Copy the good areas first: drivesalvage rescue /dev/sdX rescue.img --map rescue.map", false),
                line("14:40:12", "read-failed", "LBA 123 456: unrecovered read error", true),
                line("15:20:07", "error", "USB bridge reset; waiting for the disk to come back", true),
                line("15:38:41", "job-end", "The disk stopped answering (the USB bridge reset 4 times)", true),
            ]);
        }
        Ok(demo_worklog())
    }

    fn audio_info(&self, device: &Path) -> Result<Disc, String> {
        if !self.delay.is_zero() {
            std::thread::sleep(self.delay * 10);
        }
        if device == Path::new(DEMO_EMPTY_DRIVE) {
            return Err(
                "The disc could not be read: the drive reports no medium (the tray is empty)"
                    .into(),
            );
        }
        Ok(demo_audio_disc())
    }

    fn audio_names(&self, _device: &Path, release: Option<&str>) -> Result<Found, String> {
        if !self.delay.is_zero() {
            std::thread::sleep(self.delay * 20);
        }
        // Two editions match the demo disc: the page offers the choice.
        match release {
            None => Ok(super::demo_audio::demo_found_many()),
            Some(r) => super::demo_audio::demo_found_release(r),
        }
    }

    fn audio_rip(
        &self,
        o: &RipOptions,
        disc: &Disc,
        stop: &AtomicBool,
        update: &mut dyn FnMut(Update),
    ) -> Result<Ripped, String> {
        demo_rip(o, disc, stop, update, self.delay)
    }

    fn audio_verify(&self, _report: &Path, _accuraterip: bool) -> Result<(bool, String), String> {
        Ok((
            false,
            "7 of 8 tracks match their checksums; track 4 has 1 position that could not be confirmed".into(),
        ))
    }

    fn library_open(&self, _root: &Path) -> Result<crate::library::LibraryData, String> {
        Ok(demo_library())
    }

    fn library_report(&self, _root: &Path, id: &str) -> Result<ReportView, String> {
        Ok(demo_report(id))
    }

    fn library_batch(
        &self,
        o: &BatchOptions,
        stop: &AtomicBool,
        map: &mut dyn FnMut(super::pages_b::JobEvent),
        events: &mut dyn FnMut(Option<usize>, &BatchEvent),
    ) -> Result<String, String> {
        if o.drives.len() == 1 {
            for e in super::demo_library::demo_batch_map() {
                map(e);
            }
        }
        demo_batch(&o.drives, stop, self.delay * 5, events)
    }

    fn library_save_preset(
        &self,
        _o: &BatchOptions,
        name: &str,
        _replace: bool,
    ) -> Result<String, String> {
        // Made up: nothing is written.
        std::thread::sleep(self.delay);
        Ok(name.trim().to_owned())
    }

    fn library_delete_preset(&self, _root: &Path, name: &str) -> Result<String, String> {
        std::thread::sleep(self.delay);
        Ok(name.to_owned())
    }

    fn library_save_note(
        &self,
        _root: &Path,
        id: &str,
        title: &str,
        notes: &str,
    ) -> Result<drivesalvage_archive::Entry, String> {
        std::thread::sleep(self.delay);
        let mut e = demo_library()
            .entries
            .into_iter()
            .find(|e| e.record.id == id)
            .ok_or_else(|| format!("no disc {id} in the library"))?;
        e.record.title = (!title.trim().is_empty()).then(|| title.trim().to_owned());
        e.record.notes = (!notes.trim().is_empty()).then(|| notes.trim_end().to_owned());
        Ok(e)
    }

    fn library_export(&self, _root: &Path, dir: &Path) -> Result<String, String> {
        std::thread::sleep(self.delay);
        // Made up: nothing is written; a folder with files in it is refused
        // as the real export refuses it.
        if std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_some()) {
            return Err(format!(
                "{} is not empty: the catalogue page goes into a new or empty folder",
                dir.display()
            ));
        }
        Ok(format!(
            "Catalogue page written: {} discs in {}",
            demo_library().entries.len(),
            dir.display()
        ))
    }

    fn library_rebuild(&self, _root: &Path, stop: &AtomicBool) -> Result<String, String> {
        for _ in 0..4 {
            if stop.load(std::sync::atomic::Ordering::Relaxed) {
                return Err("The rebuild stopped; the catalogue is as it was".into());
            }
            std::thread::sleep(self.delay * 3);
        }
        let d = demo_library();
        Ok(super::appcore_pages::rebuilt_line(
            d.entries.len(),
            d.entries.iter().map(|e| e.file_count).sum(),
            0,
        ))
    }

    fn service_start(&self, _o: &BatchOptions) -> Result<String, String> {
        std::thread::sleep(self.delay);
        Ok("Batch started in the background service: it goes on when the app is closed".into())
    }

    fn service_control(&self, c: &crate::library::ServiceCtl) -> Result<String, String> {
        use crate::library::ServiceCtl;
        std::thread::sleep(self.delay);
        // Made up: no drive is touched.
        Ok(match c {
            ServiceCtl::Intake(true) => "Intake paused: the service takes no new disc".into(),
            ServiceCtl::Intake(false) => "Intake resumed".into(),
            ServiceCtl::StopBatch(_) => "The service's batch stops after its current step".into(),
            ServiceCtl::StopDrive(d) => format!("{} stops after its current step", d.display()),
            ServiceCtl::Eject(d) => format!("{} ejected", d.display()),
        })
    }

    fn library_check(
        &self,
        _root: &Path,
        _choice: Choice,
        stop: &AtomicBool,
        update: &mut dyn FnMut(Update),
    ) -> Result<(bool, String, String), String> {
        for i in 0..=10 {
            if stop.load(std::sync::atomic::Ordering::Relaxed) {
                return Ok((
                    false,
                    format!("Library check stopped after {} of 5 discs", i / 2),
                    String::new(),
                ));
            }
            update(Update::Fraction(
                Some(f64::from(i) / 10.0),
                format!("Disc {} of 5", (i / 2 + 1).min(5)),
            ));
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay * 3);
            }
        }
        Ok(demo_check())
    }

    fn service_status(&self) -> Option<Result<Status, String>> {
        None
    }

    fn library_thumb(&self, _root: &Path, image: &str) -> Result<Vec<u8>, String> {
        Ok(super::demo_library::demo_thumb(image))
    }

    fn library_check_timer(&self, _root: &Path) -> bool {
        DEMO_CHECK_TIMER.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The demo never installs a timer: it only remembers the switch.
    fn set_library_check_timer(&self, _root: &Path, on: bool) -> Result<(), String> {
        DEMO_CHECK_TIMER.store(on, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    /// A made-up preview: the lower rows did not decode and are grey.
    fn salvage_preview(&self, path: &Path) -> Result<Vec<u8>, String> {
        let name = path.to_string_lossy();
        Ok(super::demo_library::demo_picture(
            &name,
            240,
            180,
            Some(0.6),
        ))
    }
}

/// The demo's weekly library check switch (no timer is installed).
static DEMO_CHECK_TIMER: AtomicBool = AtomicBool::new(false);
